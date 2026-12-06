use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use bip39::{Language, Mnemonic};
use hkdf::Hkdf;
#[cfg(test)]
use mockall::automock;
use opaque_ke::ciphersuite::CipherSuite;
use opaque_ke::rand::rngs::OsRng;
use opaque_ke::{
    ClientLogin, ClientLoginFinishParameters, ClientRegistration,
    ClientRegistrationFinishParameters, CredentialResponse, RegistrationResponse,
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2_opaque::Digest as _;
use zeroize::{Zeroize, Zeroizing};

use crate::{ErrorContext as _, ErrorKind, Result};

/// Length in bytes of an AES-256 key: the master key, and the key derived
/// from the OPAQUE export key to wrap it.
const KEY_LEN: usize = 32;
/// Length in bytes of a recovery key's entropy: 256 bits, as strong as the
/// master key it protects, which BIP39 encodes as 24 words.
const RECOVERY_KEY_ENTROPY_LEN: usize = 32;
/// Length in bytes of an AES-GCM nonce (96 bits, as recommended by NIST
/// SP 800-38D / OWASP for AES-GCM).
const NONCE_LEN: usize = 12;

/// The OPAQUE ciphersuite used across the fyde protocol: the ristretto255
/// group for both the OPRF and the key exchange, SHA-512 as the
/// key-exchange hash (3DH), and Argon2id — configured via
/// [`high_effort_ksf`] — as the key-stretching function (KSF). Must match
/// what the server declares (`../../../../server/CLAUDE.md`'s `tools::opaque`
/// section) for registration and login to compute the same record on both
/// sides, though the `Ksf` type specifically only ever matters here: key
/// stretching in OPAQUE is a client-only operation.
struct FydeCipherSuite;

impl CipherSuite for FydeCipherSuite {
    type OprfCs = opaque_ke::Ristretto255;
    type KeyExchange = opaque_ke::TripleDh<opaque_ke::Ristretto255, sha2_opaque::Sha512>;
    type Ksf = Argon2<'static>;
}

/// RFC 9106 §4's "low-memory" recommended Argon2id parameters (64 MiB, 3
/// iterations, 4 lanes) — safe on the mobile clients this SDK is meant to
/// eventually back (see the top-level `CLAUDE.md`'s `application/` entry),
/// unlike the RFC's other "high-memory" option (2 GiB), which risks getting
/// OOM-killed there. Applied as OPAQUE's key-stretching function on every
/// registration and login, on top of (not instead of) the security its
/// oblivious PRF already provides: the KSF is what protects against a
/// compromised server using a stolen OPRF key to brute-force weak
/// passwords offline.
const KSF_M_COST_KIB: u32 = 64 * 1024;
const KSF_T_COST: u32 = 3;
const KSF_P_COST: u32 = 4;

fn high_effort_ksf() -> Result<Argon2<'static>> {
    let params = Params::new(KSF_M_COST_KIB, KSF_T_COST, KSF_P_COST, None)
        .map_err(|err| ErrorKind::Encryption(format!("invalid Argon2 parameters: {err}")))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

/// Client-side state produced by `start_registration`, to be round-tripped
/// into `finish_registration` once the server's response arrives. Opaque
/// outside this module: wraps `opaque-ke`'s generic ciphersuite machinery
/// so callers never need to name [`FydeCipherSuite`] themselves.
pub(super) struct RegistrationState(ClientRegistration<FydeCipherSuite>);

/// Client-side state produced by `start_login`, to be round-tripped into
/// `finish_login` once the server's response arrives.
pub(super) struct LoginState(ClientLogin<FydeCipherSuite>);

/// Drives the client side of the OPAQUE registration/login exchange.
/// Abstracted as a trait — even though, unlike [`super::grpc_client::FydeClient`],
/// there's only ever one real implementation — so [`super::service`]'s tests
/// can substitute [`MockOpaqueClient`] instead of paying the cost of the
/// real (deliberately expensive, see [`high_effort_ksf`]) key-stretching
/// function on every test, and without needing to hand-construct
/// protocol-valid response bytes for every scenario.
#[cfg_attr(test, automock)]
pub(super) trait OpaqueClient: Send + Sync {
    /// First step of OPAQUE registration: derives an oblivious request
    /// from `password`, to send to the server's `StartRegistration` RPC.
    fn start_registration(&self, password: &str) -> Result<(RegistrationState, Vec<u8>)>;

    /// Second and final step of OPAQUE registration: turns the server's
    /// `StartRegistration` response into the registration record to send
    /// to `FinishRegistration`, alongside the export key the server never
    /// sees — used by [`generate_and_wrap_master_key`] to protect the
    /// account's master key.
    fn finish_registration(
        &self,
        state: RegistrationState,
        password: &str,
        response: &[u8],
    ) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>)>;

    /// First step of OPAQUE login: derives an oblivious request from
    /// `password`, to send to the server's `StartLogin` RPC.
    fn start_login(&self, password: &str) -> Result<(LoginState, Vec<u8>)>;

    /// Second and final step of OPAQUE login: turns the server's
    /// `StartLogin` response into the finalization message to send to
    /// `FinishLogin`, alongside the export key — deterministic across every
    /// successful login for the same account/password, so it's the same
    /// value [`generate_and_wrap_master_key`] used at registration time —
    /// used by [`unwrap_master_key`] to recover the account's master key
    /// from what `FinishLogin` returns. A wrong password is detected right
    /// here, without a round trip to the server: OPAQUE's envelope can't be
    /// opened with the wrong password-derived key, so there's no
    /// finalization message to produce. Fails with
    /// [`crate::ErrorCode::InvalidCredentials`] in that case — the same error a
    /// wrong password produces if it isn't caught until the server rejects
    /// `FinishLogin`.
    fn finish_login(
        &self,
        state: LoginState,
        password: &str,
        response: &[u8],
    ) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>)>;
}

/// The default [`OpaqueClient`] implementation, backed by real `opaque-ke`
/// cryptographic operations.
pub(super) struct DefaultOpaqueClient;

impl OpaqueClient for DefaultOpaqueClient {
    fn start_registration(&self, password: &str) -> Result<(RegistrationState, Vec<u8>)> {
        let mut rng = OsRng;
        let result = ClientRegistration::<FydeCipherSuite>::start(&mut rng, password.as_bytes())
            .map_err(|err| {
                ErrorKind::Encryption(format!("failed to start OPAQUE registration: {err}"))
            })?;

        Ok((
            RegistrationState(result.state),
            result.message.serialize().to_vec(),
        ))
    }

    fn finish_registration(
        &self,
        state: RegistrationState,
        password: &str,
        response: &[u8],
    ) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>)> {
        let response = RegistrationResponse::deserialize(response).map_err(|err| {
            ErrorKind::Encryption(format!(
                "failed to parse OPAQUE registration response: {err}"
            ))
        })?;

        let mut rng = OsRng;
        let ksf = high_effort_ksf().context("failed to set up OPAQUE's key stretching")?;
        let result = state
            .0
            .finish(
                &mut rng,
                password.as_bytes(),
                response,
                ClientRegistrationFinishParameters::new(Default::default(), Some(&ksf)),
            )
            .map_err(|err| {
                ErrorKind::Encryption(format!("failed to finish OPAQUE registration: {err}"))
            })?;

        Ok((
            result.message.serialize().to_vec(),
            Zeroizing::new(result.export_key.to_vec()),
        ))
    }

    fn start_login(&self, password: &str) -> Result<(LoginState, Vec<u8>)> {
        let mut rng = OsRng;
        let result = ClientLogin::<FydeCipherSuite>::start(&mut rng, password.as_bytes())
            .map_err(|err| ErrorKind::Encryption(format!("failed to start OPAQUE login: {err}")))?;

        Ok((
            LoginState(result.state),
            result.message.serialize().to_vec(),
        ))
    }

    fn finish_login(
        &self,
        state: LoginState,
        password: &str,
        response: &[u8],
    ) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>)> {
        let response = CredentialResponse::deserialize(response).map_err(|err| {
            ErrorKind::Encryption(format!("failed to parse OPAQUE login response: {err}"))
        })?;

        let mut rng = OsRng;
        let ksf = high_effort_ksf().context("failed to set up OPAQUE's key stretching")?;
        let result = state
            .0
            .finish(
                &mut rng,
                password.as_bytes(),
                response,
                ClientLoginFinishParameters::new(None, Default::default(), Some(&ksf)),
            )
            .map_err(|_| ErrorKind::InvalidCredentials)?;

        Ok((
            result.message.serialize().to_vec(),
            Zeroizing::new(result.export_key.to_vec()),
        ))
    }
}

/// A well-formed OPAQUE `CredentialFinalization` (a random key-confirmation
/// MAC of the key-exchange hash's length) that can never verify, for the
/// SDK to close a login exchange it won't finish for real — because the
/// password failed locally ([`OpaqueClient::finish_login`]), or because
/// only the password check was wanted (`change_password`). `FinishLogin`
/// consumes its `login_id` whatever the outcome, so sending this rejects it
/// with UNAUTHENTICATED and frees the server's pending exchange instead of
/// leaving it behind. Random rather than all zeros so it can't be told apart
/// from a real wrong-password attempt on the wire.
pub(super) fn abandoned_login_finalization() -> Vec<u8> {
    let mut mac = vec![0u8; sha2_opaque::Sha512::output_size()];
    rand::rng().fill_bytes(&mut mac);
    mac
}

/// Produces a placeholder [`RegistrationState`]/[`LoginState`] for tests
/// outside this module (`super::service`'s, mocking [`OpaqueClient`]) that
/// need *a* value satisfying `finish_registration`/`finish_login`'s
/// signature but don't care about its content — [`FydeCipherSuite`] is
/// private to this module, so nothing outside it can construct one
/// directly. Cheap: only exercises OPAQUE's first message (blinding), never
/// the key-stretching function.
#[cfg(test)]
pub(super) fn fake_registration_state() -> RegistrationState {
    RegistrationState(
        ClientRegistration::<FydeCipherSuite>::start(&mut OsRng, b"placeholder")
            .unwrap()
            .state,
    )
}

#[cfg(test)]
pub(super) fn fake_login_state() -> LoginState {
    LoginState(
        ClientLogin::<FydeCipherSuite>::start(&mut OsRng, b"placeholder")
            .unwrap()
            .state,
    )
}

/// A random master key wrapped under a key derived from the OPAQUE export
/// key (see [`finish_registration`]), JSON-serialized into the single
/// `encrypted_master_key` value the server stores. `nonce` isn't secret —
/// it's required to decrypt, so it travels alongside the ciphertext.
#[derive(Serialize, Deserialize)]
struct WrappedMasterKey {
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
}

/// Generates a fresh random 256-bit master key using the OS CSPRNG, as
/// recommended by OWASP for symmetric key generation.
fn generate_master_key() -> Zeroizing<[u8; KEY_LEN]> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    rand::rng().fill_bytes(key.as_mut_slice());
    key
}

/// Derives a 256-bit key-wrapping key from an OPAQUE export key via
/// HKDF-SHA256. No further stretching happens here: the export key is
/// already the output of OPAQUE's own key-stretched, oblivious-PRF-hardened
/// exchange (see [`high_effort_ksf`]) — running another slow hash over it
/// would add cost without adding security.
fn derive_wrapping_key(export_key: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    Hkdf::<sha2_opaque::Sha256>::new(None, export_key)
        .expand(b"fyde/master-key-wrap-key-v1", key.as_mut_slice())
        .map_err(|err| {
            ErrorKind::Encryption(format!("failed to derive key from export key: {err}"))
        })?;
    Ok(key)
}

/// Encrypts `master_key` under a key derived from `export_key`
/// (AES-256-GCM, random nonce), returning the result JSON-serialized and
/// ready to send to the server as `encrypted_master_key`. The server is the
/// only place this wrapped form is ever persisted — see
/// [`crate::domains::secrets::MASTER_KEY_SECRET`] for why the SDK itself
/// caches only the raw key locally, never this wrapped form. Used both by
/// [`generate_and_wrap_master_key`] and directly by `change_password`,
/// which already has the raw key on hand (read back from the credential
/// store) and only needs to wrap it fresh under the new password's export
/// key.
pub(super) fn wrap_master_key(master_key: &[u8], export_key: &[u8]) -> Result<String> {
    let master_key: &[u8; KEY_LEN] = master_key
        .try_into()
        .map_err(|_| ErrorKind::Encryption("master key has an invalid length".into()))?;

    let wrapping_key =
        derive_wrapping_key(export_key).context("failed to derive master key wrapping key")?;

    encrypt_master_key(master_key, &wrapping_key)
}

/// Encrypts `master_key` under `wrapping_key` (AES-256-GCM, random nonce),
/// returning the JSON-serialized [`WrappedMasterKey`].
fn encrypt_master_key(master_key: &[u8; KEY_LEN], wrapping_key: &[u8; KEY_LEN]) -> Result<String> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from(nonce_bytes);

    let cipher = Aes256Gcm::new(&(*wrapping_key).into());
    let ciphertext = cipher
        .encrypt(&nonce, master_key.as_slice())
        .map_err(|_| ErrorKind::Encryption("failed to encrypt master key".into()))?;

    let wrapped = WrappedMasterKey {
        nonce: nonce_bytes.to_vec(),
        ciphertext,
    };

    serde_json::to_string(&wrapped).context("failed to serialize wrapped master key")
}

/// Generates a fresh random master key and wraps it under a key derived
/// from `export_key` (see [`wrap_master_key`]), returning both the raw key
/// — the only form the SDK persists locally, under
/// [`crate::domains::secrets::MASTER_KEY_SECRET`] — and the wrapped form
/// sent to the server, which is the only place it's ever stored.
pub(super) fn generate_and_wrap_master_key(
    export_key: &[u8],
) -> Result<(Zeroizing<Vec<u8>>, String)> {
    let master_key = generate_master_key();
    let wrapped = wrap_master_key(master_key.as_slice(), export_key)
        .context("failed to wrap the new master key")?;
    Ok((Zeroizing::new(master_key.to_vec()), wrapped))
}

/// Decrypts a [`generate_and_wrap_master_key`]-produced wrapped master key
/// back to the raw master key, using a wrapping key derived from
/// `export_key` the same way registration derived the one that wrapped it.
/// Used by `login` to recover the account's master key from what
/// `FinishLogin` returns, on a device that doesn't already have it cached
/// locally.
pub(super) fn unwrap_master_key(
    export_key: &[u8],
    wrapped_json: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    let wrapping_key =
        derive_wrapping_key(export_key).context("failed to derive master key wrapping key")?;

    decrypt_master_key(wrapped_json, &wrapping_key)
}

/// Decrypts a JSON-serialized [`WrappedMasterKey`] under `wrapping_key`.
fn decrypt_master_key(
    wrapped_json: &str,
    wrapping_key: &[u8; KEY_LEN],
) -> Result<Zeroizing<Vec<u8>>> {
    let wrapped: WrappedMasterKey =
        serde_json::from_str(wrapped_json).context("failed to parse wrapped master key")?;

    let nonce_bytes: [u8; NONCE_LEN] = wrapped.nonce.try_into().map_err(|_| {
        ErrorKind::Encryption("wrapped master key nonce has the wrong length".into())
    })?;

    let cipher = Aes256Gcm::new(&(*wrapping_key).into());
    cipher
        .decrypt(&Nonce::from(nonce_bytes), wrapped.ciphertext.as_slice())
        .map(Zeroizing::new)
        .map_err(|_| ErrorKind::Encryption("failed to decrypt master key".into()).into())
}

/// The two independent keys derived from a recovery key (see
/// [`derive_recovery_keys`]).
pub(super) struct RecoveryKeys {
    /// Sent to the server, which keeps only a digest of it, to prove
    /// knowledge of the recovery key at recovery.
    pub(super) auth_key: [u8; KEY_LEN],
    /// Wraps the master key; never leaves this SDK.
    wrapping_key: [u8; KEY_LEN],
}

impl Drop for RecoveryKeys {
    fn drop(&mut self) {
        self.auth_key.zeroize();
        self.wrapping_key.zeroize();
    }
}

/// Generates a fresh recovery key: 256 bits from the OS CSPRNG, encoded as a
/// 24-word English BIP39 mnemonic, words separated by single spaces.
pub(super) fn generate_recovery_key() -> Result<Zeroizing<String>> {
    let mut entropy = Zeroizing::new([0u8; RECOVERY_KEY_ENTROPY_LEN]);
    rand::rng().fill_bytes(entropy.as_mut_slice());
    let mnemonic = Mnemonic::from_entropy_in(Language::English, entropy.as_slice())
        .map_err(|err| ErrorKind::Encryption(format!("failed to encode recovery key: {err}")))?;
    Ok(Zeroizing::new(mnemonic.to_string()))
}

/// Parses `recovery_key` — as the user typed it back: case, surrounding and
/// repeated whitespace don't matter — as a 24-word English BIP39 mnemonic,
/// checksum included, and derives its [`RecoveryKeys`] from its entropy via
/// HKDF-SHA256, under distinct labels so neither key reveals the other. No
/// stretching: the entropy is 256 random bits, not a password. Fails with
/// [`crate::ErrorCode::InvalidRecoveryKey`] if it isn't a valid mnemonic, which
/// catches most typos locally.
pub(super) fn derive_recovery_keys(recovery_key: &str) -> Result<RecoveryKeys> {
    let lowercase = Zeroizing::new(recovery_key.to_lowercase());
    let mnemonic = Mnemonic::parse_in(Language::English, lowercase.as_str())
        .map_err(|err| ErrorKind::InvalidRecoveryKey(err.to_string()))?;
    if mnemonic.word_count() != RECOVERY_KEY_ENTROPY_LEN * 3 / 4 {
        return Err(ErrorKind::InvalidRecoveryKey(format!(
            "expected 24 words, got {}",
            mnemonic.word_count()
        ))
        .into());
    }

    let entropy = Zeroizing::new(mnemonic.to_entropy());
    let hkdf = Hkdf::<sha2_opaque::Sha256>::new(None, &entropy);
    let mut keys = RecoveryKeys {
        auth_key: [0u8; KEY_LEN],
        wrapping_key: [0u8; KEY_LEN],
    };
    hkdf.expand(b"fyde/recovery-auth-key-v1", &mut keys.auth_key)
        .and_then(|()| hkdf.expand(b"fyde/recovery-wrap-key-v1", &mut keys.wrapping_key))
        .map_err(|err| {
            ErrorKind::Encryption(format!("failed to derive keys from recovery key: {err}"))
        })?;
    Ok(keys)
}

/// Encrypts `master_key` under `recovery_keys`' wrapping key, returning it
/// ready to send to the server as `recovery_encrypted_master_key`.
pub(super) fn wrap_master_key_for_recovery(
    master_key: &[u8],
    recovery_keys: &RecoveryKeys,
) -> Result<String> {
    let master_key: &[u8; KEY_LEN] = master_key
        .try_into()
        .map_err(|_| ErrorKind::Encryption("master key has an invalid length".into()))?;
    encrypt_master_key(master_key, &recovery_keys.wrapping_key)
}

/// Decrypts a [`wrap_master_key_for_recovery`]-produced master key.
pub(super) fn unwrap_master_key_for_recovery(
    recovery_keys: &RecoveryKeys,
    wrapped_json: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    decrypt_master_key(wrapped_json, &recovery_keys.wrapping_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_login_finalization_is_a_well_formed_fresh_finalization() {
        let first = abandoned_login_finalization();
        let second = abandoned_login_finalization();

        opaque_ke::CredentialFinalization::<FydeCipherSuite>::deserialize(&first).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn generate_recovery_key_produces_24_fresh_valid_words() {
        let first = generate_recovery_key().unwrap();
        let second = generate_recovery_key().unwrap();

        assert_eq!(first.split(' ').count(), 24);
        assert_ne!(first, second);
        derive_recovery_keys(&first).unwrap();
    }

    #[test]
    fn derive_recovery_keys_is_deterministic_and_ignores_case_and_spacing() {
        let recovery_key = generate_recovery_key().unwrap();
        let retyped = format!("  {}  ", recovery_key.to_uppercase().replace(' ', " \n "));

        let keys = derive_recovery_keys(&recovery_key).unwrap();
        let retyped_keys = derive_recovery_keys(&retyped).unwrap();

        assert_eq!(keys.auth_key, retyped_keys.auth_key);
        assert_eq!(keys.wrapping_key, retyped_keys.wrapping_key);
        assert_ne!(keys.auth_key, keys.wrapping_key);
    }

    #[test]
    fn derive_recovery_keys_rejects_a_mnemonic_whose_checksum_doesnt_match() {
        // All-zero entropy encodes as 23 times "abandon" then "art": "art"
        // carries the checksum, so a 24th "abandon" breaks it.
        let valid = format!("{} art", ["abandon"; 23].join(" "));
        let typo = ["abandon"; 24].join(" ");
        derive_recovery_keys(&valid).unwrap();

        let err = derive_recovery_keys(&typo).err().unwrap();

        assert!(matches!(err.kind(), ErrorKind::InvalidRecoveryKey(_)));
    }

    #[test]
    fn derive_recovery_keys_rejects_unknown_words_and_short_mnemonics() {
        let twelve_words = Mnemonic::from_entropy(&[1u8; 16]).unwrap().to_string();

        for invalid in ["not a recovery key", "", twelve_words.as_str()] {
            let err = derive_recovery_keys(invalid).err().unwrap();
            assert!(matches!(err.kind(), ErrorKind::InvalidRecoveryKey(_)));
        }
    }

    #[test]
    fn a_master_key_wrapped_for_recovery_unwraps_with_the_same_recovery_key_only() {
        let master_key = generate_master_key();
        let keys = derive_recovery_keys(&generate_recovery_key().unwrap()).unwrap();
        let other_keys = derive_recovery_keys(&generate_recovery_key().unwrap()).unwrap();

        let wrapped = wrap_master_key_for_recovery(master_key.as_slice(), &keys).unwrap();

        assert_eq!(
            *unwrap_master_key_for_recovery(&keys, &wrapped).unwrap(),
            master_key.to_vec()
        );
        let err = unwrap_master_key_for_recovery(&other_keys, &wrapped).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::Encryption(_)));
    }

    /// Runs a full OPAQUE registration for `password` against an in-process
    /// server (real `opaque-ke`, no mocks, since this module's whole job is
    /// to drive that crate correctly) sharing `server_setup` — the same
    /// setup a subsequent login must use, since the client's envelope
    /// embeds and cross-checks the server's static public key from
    /// registration time — returning `(registration record, export key)`.
    /// Exercises the real (expensive) high-effort KSF, so tests share this
    /// helper rather than each registering from scratch.
    fn register(
        server_setup: &opaque_ke::ServerSetup<FydeCipherSuite>,
        password: &str,
    ) -> (Vec<u8>, Zeroizing<Vec<u8>>) {
        use opaque_ke::{RegistrationRequest, RegistrationUpload, ServerRegistration};

        let client = DefaultOpaqueClient;

        let (state, request_bytes) = client.start_registration(password).unwrap();
        let server_response = ServerRegistration::<FydeCipherSuite>::start(
            server_setup,
            RegistrationRequest::deserialize(&request_bytes).unwrap(),
            b"alice",
        )
        .unwrap();

        let (upload_bytes, export_key) = client
            .finish_registration(state, password, &server_response.message.serialize())
            .unwrap();

        let record = ServerRegistration::<FydeCipherSuite>::finish(
            RegistrationUpload::deserialize(&upload_bytes).unwrap(),
        )
        .serialize()
        .to_vec();

        (record, export_key)
    }

    #[test]
    fn finish_login_succeeds_with_the_correct_password_and_the_server_accepts_it() {
        use opaque_ke::rand::rngs::OsRng as ServerOsRng;
        use opaque_ke::{
            CredentialRequest, ServerLogin, ServerLoginParameters, ServerRegistration, ServerSetup,
        };

        let mut server_rng = ServerOsRng;
        let server_setup = ServerSetup::<FydeCipherSuite>::new(&mut server_rng);
        let client = DefaultOpaqueClient;
        let password = "correct horse battery staple";
        let (record, export_key) = register(&server_setup, password);
        assert!(!export_key.is_empty());

        let (login_state, login_request_bytes) = client.start_login(password).unwrap();
        let server_login = ServerLogin::start(
            &mut server_rng,
            &server_setup,
            Some(ServerRegistration::<FydeCipherSuite>::deserialize(&record).unwrap()),
            CredentialRequest::deserialize(&login_request_bytes).unwrap(),
            b"alice",
            ServerLoginParameters::default(),
        )
        .unwrap();

        let (finalization_bytes, login_export_key) = client
            .finish_login(login_state, password, &server_login.message.serialize())
            .unwrap();
        // The export key `finish_login` returns must match the one
        // `finish_registration` produced for the same account/password,
        // since `login()` uses it to unwrap the master key
        // `finish_registration`'s caller wrapped.
        assert_eq!(login_export_key, export_key);

        // Proves the finalization this module produced is one the server
        // actually accepts, not just that `finish_login` returned `Ok`.
        server_login
            .state
            .finish(
                opaque_ke::CredentialFinalization::deserialize(&finalization_bytes).unwrap(),
                ServerLoginParameters::default(),
            )
            .unwrap();
    }

    #[test]
    fn finish_login_rejects_the_wrong_password() {
        use opaque_ke::rand::rngs::OsRng as ServerOsRng;
        use opaque_ke::{
            CredentialRequest, ServerLogin, ServerLoginParameters, ServerRegistration, ServerSetup,
        };

        let mut server_rng = ServerOsRng;
        let server_setup = ServerSetup::<FydeCipherSuite>::new(&mut server_rng);
        let client = DefaultOpaqueClient;
        let (record, _export_key) = register(&server_setup, "correct horse battery staple");

        let (login_state, login_request_bytes) = client.start_login("wrong password").unwrap();
        let server_login = ServerLogin::start(
            &mut server_rng,
            &server_setup,
            Some(ServerRegistration::<FydeCipherSuite>::deserialize(&record).unwrap()),
            CredentialRequest::deserialize(&login_request_bytes).unwrap(),
            b"alice",
            ServerLoginParameters::default(),
        )
        .unwrap();

        let err = client
            .finish_login(
                login_state,
                "wrong password",
                &server_login.message.serialize(),
            )
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::InvalidCredentials));
    }

    #[test]
    fn generate_and_wrap_master_key_roundtrips_under_the_same_export_key() {
        let export_key = b"a-fake-64-byte-export-key-------------------------------------";

        let (raw_master_key, wrapped) = generate_and_wrap_master_key(export_key).unwrap();

        let master_key = unwrap_master_key(export_key, &wrapped).unwrap();

        assert_eq!(master_key.len(), KEY_LEN);
        assert_eq!(master_key, raw_master_key);
    }

    #[test]
    fn generate_and_wrap_master_key_produces_a_fresh_key_and_nonce_each_call() {
        let export_key = b"a-fake-64-byte-export-key-------------------------------------";

        let (first_raw, first) = generate_and_wrap_master_key(export_key).unwrap();
        let (second_raw, second) = generate_and_wrap_master_key(export_key).unwrap();

        assert_ne!(first, second);
        assert_ne!(first_raw, second_raw);
        let first_key = unwrap_master_key(export_key, &first).unwrap();
        let second_key = unwrap_master_key(export_key, &second).unwrap();
        assert_ne!(first_key, second_key);
    }

    #[test]
    fn wrapped_master_key_cannot_be_unwrapped_with_the_wrong_export_key() {
        let export_key = b"a-fake-64-byte-export-key-------------------------------------";
        let (_, wrapped) = generate_and_wrap_master_key(export_key).unwrap();

        let err = unwrap_master_key(b"a-different-export-key", &wrapped).unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::Encryption(_)));
    }

    #[test]
    fn wrap_master_key_lets_a_raw_key_be_rewrapped_under_a_different_export_key() {
        let old_export_key = b"a-fake-64-byte-export-key-------------------------------------";
        let new_export_key = b"a-different-64-byte-export-key--------------------------------";
        let (raw_master_key, wrapped) = generate_and_wrap_master_key(old_export_key).unwrap();

        let rewrapped = wrap_master_key(&raw_master_key, new_export_key).unwrap();

        assert_ne!(rewrapped, wrapped);
        let unwrapped_under_new_key = unwrap_master_key(new_export_key, &rewrapped).unwrap();
        assert_eq!(unwrapped_under_new_key, raw_master_key);
    }

    #[test]
    fn wrap_master_key_rejects_a_key_of_the_wrong_length() {
        let export_key = b"a-fake-64-byte-export-key-------------------------------------";

        let err = wrap_master_key(b"too-short", export_key).unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::Encryption(_)));
    }
}
