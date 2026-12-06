//! A sources file's encryption. The layout, all integers little-endian:
//!
//! ```text
//! magic    7 bytes  "FYDESRC"
//! version  1 byte   1
//! m_cost   4 bytes  Argon2id memory, in KiB
//! t_cost   4 bytes  Argon2id iterations
//! p_cost   4 bytes  Argon2id lanes
//! salt    16 bytes
//! nonce   12 bytes
//! ciphertext        AES-256-GCM of the payload, with every byte above as
//!                   associated data
//! ```
//!
//! The key is Argon2id of the file's password, with the parameters the file
//! carries (bounded, so a crafted file can't exhaust the device's memory).
//! A wrong password and a tampered file both fail authentication, so both
//! read as [`ErrorKind::SourcesFileWrongPassword`].

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use rand::Rng;
use zeroize::Zeroizing;

use crate::{Error, ErrorContext as _, ErrorKind, Result};

const MAGIC: &[u8; 7] = b"FYDESRC";
/// The only layout this SDK writes and reads. A reader meeting a higher one
/// fails with [`ErrorKind::SourcesFileTooNew`].
const VERSION: u8 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const HEADER_LEN: usize = MAGIC.len() + 1 + 3 * 4 + SALT_LEN + NONCE_LEN;

/// The Argon2id cost a file is written with: RFC 9106 §4's low-memory
/// option, as for the account password (`users::crypto`).
pub(super) const DEFAULT_COST: KdfCost = KdfCost {
    m_cost_kib: 64 * 1024,
    t_cost: 3,
    p_cost: 4,
};

/// The most a file may ask for: past these it's refused as invalid rather
/// than risk running a phone out of memory or time.
const MAX_M_COST_KIB: u32 = 256 * 1024;
const MAX_T_COST: u32 = 16;
const MAX_P_COST: u32 = 16;

/// Argon2id's cost parameters, as a file carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KdfCost {
    pub(super) m_cost_kib: u32,
    pub(super) t_cost: u32,
    pub(super) p_cost: u32,
}

/// Locks and unlocks sources files. Async (the key derivation runs on the
/// blocking pool: it's slow on purpose) and behind a trait, so the service
/// is tested without deriving keys.
#[cfg_attr(test, automock)]
#[async_trait]
pub(super) trait Cipher: Send + Sync {
    /// Encrypts `payload` under `password` into a whole sources file.
    async fn seal(
        &self,
        payload: Zeroizing<Vec<u8>>,
        password: Zeroizing<String>,
    ) -> Result<Vec<u8>>;

    /// Decrypts a sources file back to its payload.
    async fn open(&self, file: Vec<u8>, password: Zeroizing<String>) -> Result<Zeroizing<Vec<u8>>>;
}

/// The [`Cipher`] sources files are written with, at `cost`.
pub(super) struct FileCipher {
    cost: KdfCost,
}

impl FileCipher {
    pub(super) fn new(cost: KdfCost) -> Self {
        Self { cost }
    }
}

#[async_trait]
impl Cipher for FileCipher {
    async fn seal(
        &self,
        payload: Zeroizing<Vec<u8>>,
        password: Zeroizing<String>,
    ) -> Result<Vec<u8>> {
        let cost = self.cost;
        tokio::task::spawn_blocking(move || seal(&payload, &password, cost))
            .await
            .context("sources file encryption task panicked")?
    }

    async fn open(&self, file: Vec<u8>, password: Zeroizing<String>) -> Result<Zeroizing<Vec<u8>>> {
        tokio::task::spawn_blocking(move || open(&file, &password))
            .await
            .context("sources file decryption task panicked")?
    }
}

fn seal(payload: &[u8], password: &str, cost: KdfCost) -> Result<Vec<u8>> {
    let mut salt = [0u8; SALT_LEN];
    rand::rng().fill_bytes(&mut salt);
    let mut nonce = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce);

    let mut file = Vec::with_capacity(HEADER_LEN + payload.len() + 16);
    file.extend_from_slice(MAGIC);
    file.push(VERSION);
    file.extend_from_slice(&cost.m_cost_kib.to_le_bytes());
    file.extend_from_slice(&cost.t_cost.to_le_bytes());
    file.extend_from_slice(&cost.p_cost.to_le_bytes());
    file.extend_from_slice(&salt);
    file.extend_from_slice(&nonce);

    let key = derive_key(password, &salt, cost).context("failed to derive the file's key")?;
    let ciphertext = Aes256Gcm::new(&(*key).into())
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: payload,
                aad: &file,
            },
        )
        .map_err(|_| ErrorKind::Encryption("failed to encrypt the sources file".into()))?;
    file.extend_from_slice(&ciphertext);
    Ok(file)
}

fn open(file: &[u8], password: &str) -> Result<Zeroizing<Vec<u8>>> {
    if file.len() < MAGIC.len() + 1 || &file[..MAGIC.len()] != MAGIC {
        return Err(ErrorKind::InvalidSourcesFile("no sources file header".into()).into());
    }
    let version = file[MAGIC.len()];
    if version > VERSION {
        return Err(ErrorKind::SourcesFileTooNew(version).into());
    }
    if version != VERSION || file.len() < HEADER_LEN {
        return Err(ErrorKind::InvalidSourcesFile(format!(
            "truncated or unknown version {version} header"
        ))
        .into());
    }
    let (header, ciphertext) = file.split_at(HEADER_LEN);
    let truncated = || -> Error { ErrorKind::InvalidSourcesFile("truncated header".into()).into() };
    let u32_at = |at: usize| -> Result<u32> {
        header
            .get(at..at + 4)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
            .map(u32::from_le_bytes)
            .ok_or_else(truncated)
    };
    let costs_at = MAGIC.len() + 1;
    let cost = KdfCost {
        m_cost_kib: u32_at(costs_at).context("failed to read the memory cost")?,
        t_cost: u32_at(costs_at + 4).context("failed to read the time cost")?,
        p_cost: u32_at(costs_at + 8).context("failed to read the parallelism cost")?,
    };
    if cost.m_cost_kib > MAX_M_COST_KIB || cost.t_cost > MAX_T_COST || cost.p_cost > MAX_P_COST {
        return Err(ErrorKind::InvalidSourcesFile(format!(
            "key derivation cost {cost:?} over the limits"
        ))
        .into());
    }
    let salt_at = MAGIC.len() + 1 + 3 * 4;
    let salt = &header[salt_at..salt_at + SALT_LEN];
    let nonce: [u8; NONCE_LEN] = header
        .get(salt_at + SALT_LEN..)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(truncated)
        .context("failed to read the nonce")?;

    let key = derive_key(password, salt, cost).context("failed to derive the file's key")?;
    Aes256Gcm::new(&(*key).into())
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: ciphertext,
                aad: header,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| ErrorKind::SourcesFileWrongPassword.into())
}

fn derive_key(password: &str, salt: &[u8], cost: KdfCost) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let params = Params::new(cost.m_cost_kib, cost.t_cost, cost.p_cost, Some(KEY_LEN))
        .map_err(|err| ErrorKind::InvalidSourcesFile(format!("invalid key derivation: {err}")))?;
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, key.as_mut_slice())
        .map_err(|err| ErrorKind::Encryption(format!("failed to derive the key: {err}")))?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    /// Argon2's smallest cost, so tests don't spend seconds deriving keys.
    const CHEAP: KdfCost = KdfCost {
        m_cost_kib: 8,
        t_cost: 1,
        p_cost: 1,
    };

    fn password(text: &str) -> Zeroizing<String> {
        Zeroizing::new(text.to_string())
    }

    #[tokio::test]
    async fn a_sealed_file_opens_with_its_password() {
        let cipher = FileCipher::new(CHEAP);

        let file = cipher
            .seal(
                Zeroizing::new(b"payload".to_vec()),
                password("correct horse"),
            )
            .await
            .unwrap();
        let payload = cipher.open(file, password("correct horse")).await.unwrap();

        assert_eq!(payload.as_slice(), b"payload");
    }

    #[tokio::test]
    async fn a_file_starts_with_its_magic_and_version_and_hides_its_payload() {
        let file = FileCipher::new(CHEAP)
            .seal(Zeroizing::new(b"hunter2-secret".to_vec()), password("pw"))
            .await
            .unwrap();

        assert_eq!(&file[..8], b"FYDESRC\x01");
        assert!(!file.windows(14).any(|window| window == b"hunter2-secret"));
    }

    #[tokio::test]
    async fn a_wrong_password_is_refused() {
        let cipher = FileCipher::new(CHEAP);
        let file = cipher
            .seal(Zeroizing::new(b"payload".to_vec()), password("right"))
            .await
            .unwrap();

        let err = cipher.open(file, password("wrong")).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::SourcesFileWrongPassword);
    }

    #[tokio::test]
    async fn a_tampered_header_is_refused() {
        let cipher = FileCipher::new(CHEAP);
        let mut file = cipher
            .seal(Zeroizing::new(b"payload".to_vec()), password("pw"))
            .await
            .unwrap();
        // The last byte of the salt.
        file[HEADER_LEN - NONCE_LEN - 1] ^= 1;

        let err = cipher.open(file, password("pw")).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::SourcesFileWrongPassword);
    }

    #[tokio::test]
    async fn a_file_without_the_magic_is_not_a_sources_file() {
        let err = FileCipher::new(CHEAP)
            .open(b"%PDF-1.7 not a sources file".to_vec(), password("pw"))
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidSourcesFile);
    }

    #[tokio::test]
    async fn a_truncated_file_is_not_a_sources_file() {
        let err = FileCipher::new(CHEAP)
            .open(b"FYDESRC\x01\x00\x01".to_vec(), password("pw"))
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidSourcesFile);
    }

    #[tokio::test]
    async fn a_newer_version_asks_for_an_update() {
        let cipher = FileCipher::new(CHEAP);
        let mut file = cipher
            .seal(Zeroizing::new(b"payload".to_vec()), password("pw"))
            .await
            .unwrap();
        file[MAGIC.len()] = VERSION + 1;

        let err = cipher.open(file, password("pw")).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::SourcesFileTooNew);
    }

    #[tokio::test]
    async fn a_file_asking_for_too_much_memory_is_refused_before_deriving() {
        let file = FileCipher::new(KdfCost {
            m_cost_kib: MAX_M_COST_KIB + 1,
            ..CHEAP
        });
        // Sealing at that cost would take the memory the limit is there to
        // spare: write the header by hand instead.
        let mut bytes = MAGIC.to_vec();
        bytes.push(VERSION);
        bytes.extend_from_slice(&(MAX_M_COST_KIB + 1).to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; SALT_LEN + NONCE_LEN + 32]);

        let err = file.open(bytes, password("pw")).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidSourcesFile);
    }
}
