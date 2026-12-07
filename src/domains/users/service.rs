use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tonic::transport::Channel;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::domains::documents::{EmbeddingCache, Service as DocumentsService};
use crate::domains::mcp::Lifecycle as McpLifecycle;
use crate::domains::secrets::{MASTER_KEY_SECRET, SecretLocation, Service as SecretsService};
use crate::domains::sessions::{ExpiredSessionHandler, Service as SessionsService, SessionsClient};
use crate::domains::settings::Service as SettingsService;
use crate::tools::client_dir::LocalFiles;
use crate::tools::sql::LocalDatabase;
use crate::{Error, ErrorCode, ErrorContext as _, ErrorKind, Result};

use super::crypto::{
    DefaultOpaqueClient, LoginState, OpaqueClient, RegistrationState, abandoned_login_finalization,
    derive_recovery_keys, generate_and_wrap_master_key, generate_recovery_key, unwrap_master_key,
    unwrap_master_key_for_recovery, wrap_master_key, wrap_master_key_for_recovery,
};
use super::grpc_client::{FinishedLogin, FydeClient, GrpcClient};
use super::{
    LANGUAGE_SETTING, LoginOutcome, OpenSession, PasswordAnalysis, PasswordStrength, ROLE_SETTING,
    Role, SESSION_ID_SETTING, Service, USERNAME_SETTING, decode_master_key, encode_master_key,
};

/// The session the server just opened, as [`UsersClient::open_session`]
/// persists it. No `Debug`: it carries the session token.
#[derive(Clone, Copy)]
struct OpenedSession<'a> {
    token: &'a str,
    id: Uuid,
}

/// Rates `password` with `passwd-strength`. Only its score and label are
/// kept: the crate's patterns and suggestions are English-only prose, unfit
/// for a UI in another language. Its `length` counts bytes, so the
/// character count is taken here instead.
fn analyze_password(password: &str) -> PasswordAnalysis {
    let analysis = passwd_strength::analyze(password);
    PasswordAnalysis {
        score: analysis.score,
        strength: match analysis.strength {
            passwd_strength::Strength::Weak => PasswordStrength::Weak,
            passwd_strength::Strength::Fair => PasswordStrength::Fair,
            passwd_strength::Strength::Strong => PasswordStrength::Strong,
            passwd_strength::Strength::VeryStrong => PasswordStrength::VeryStrong,
        },
        length: u32::try_from(password.chars().count()).unwrap_or(u32::MAX),
    }
}

/// Refuses a new password [`analyze_password`] rates
/// [`PasswordStrength::Weak`].
pub(crate) fn ensure_strong_enough(password: &str) -> Result<()> {
    let analysis = analyze_password(password);
    if analysis.is_accepted() {
        Ok(())
    } else {
        Err(ErrorKind::WeakPassword(analysis.score).into())
    }
}

/// Reports the server rejecting a recovery step as
/// [`ErrorKind::InvalidRecoveryKey`]: it answers `UNAUTHENTICATED` whether the
/// recovery key is wrong, the account has none, or the username is unknown.
fn recovery_key_rejected(err: Error) -> Error {
    if err.code() == ErrorCode::Unauthenticated {
        ErrorKind::InvalidRecoveryKey(format!("rejected by the server: {err}")).into()
    } else {
        err
    }
}

/// How long `logout` waits for the server to acknowledge closing the
/// session before giving up on it and clearing local state anyway — an
/// unreachable server must not leave `logout` (and the account's keys on
/// this device) hanging on a TCP connect timeout.
const SERVER_LOGOUT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long closing an abandoned login exchange (see
/// [`UsersClient::abandon_login`]) may hold up the call that abandoned it.
const ABANDON_LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

/// The device name sent with the decoy `FinishLogin` that closes
/// `change_password`'s verification exchange: it never opens a session, but
/// the field is required.
const PASSWORD_CHECK_DEVICE_NAME: &str = "password check";

/// The device's preferred interface language as a short code (e.g. "en",
/// "fr"): the platform's own locale where it isn't in the environment
/// (Android, see [`crate::tools::locale`]), otherwise the
/// `LC_ALL`/`LC_MESSAGES`/`LANG` environment variables (see
/// [`env_language`]), falling back to `"en"` if none is set or the one that
/// wins parses to something unexpected (e.g. the POSIX default
/// `"C"`/`"POSIX"`). Sent to the server by `create` so it doesn't need to
/// be asked for, and used as the fallback language for
/// [`crate::Client::user_message`] when the user hasn't picked one.
pub fn system_language() -> String {
    crate::tools::locale::device_language()
        .and_then(|value| language_code(&value))
        .or_else(|| env_language(|var| std::env::var(var).ok()))
        .unwrap_or_else(|| "en".to_string())
}

/// The language of the first of `LC_ALL`, `LC_MESSAGES` and `LANG` that
/// `var` reports set and non-empty, as POSIX picks a locale: a variable set
/// to an empty string counts as unset (so `LC_ALL=` doesn't hide `LANG`).
fn env_language(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|name| var(name).filter(|value| !value.is_empty()))
        .and_then(|value| language_code(&value))
}

/// The two-letter language code a locale string starts with
/// (`"fr_FR.UTF-8"`, `"fr-FR"` and `"fr"` all give `"fr"`), or `None` for
/// anything else (`"C"`, `"POSIX"`, an empty string).
fn language_code(locale: &str) -> Option<String> {
    let code = locale
        .split(['_', '-', '.'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    (code.len() == 2 && code.chars().all(|c| c.is_ascii_alphabetic())).then_some(code)
}

/// A client for the fyde server's users service. Persists the session
/// token opened by the most recent `create`/`login` call via
/// [`SessionsClient::save_new_session`] (under
/// [`crate::domains::secrets::SESSION_TOKEN_SECRET`]), read back from there
/// by every other service's gRPC transport (via
/// [`crate::domains::sessions::Service::authenticated_request`]) to
/// authenticate its own calls, so [`Service::logout`] doesn't need a token
/// passed in.
pub struct UsersClient {
    grpc: Box<dyn FydeClient>,
    opaque: Arc<dyn OpaqueClient>,
    settings: Arc<dyn SettingsService>,
    secrets: Arc<dyn SecretsService>,
    sessions: Arc<SessionsClient>,
    local_db: Arc<dyn LocalDatabase>,
    local_files: Arc<dyn LocalFiles>,
    documents: Arc<dyn DocumentsService>,
    embedding_cache: Arc<dyn EmbeddingCache>,
    mcp: Arc<dyn McpLifecycle>,
    /// Whether `create`/`login` start changelog consumption themselves
    /// (see [`crate::BackgroundJobs::sync`]).
    auto_sync: bool,
}

impl UsersClient {
    /// Creates a client for the users service using the shared `channel`
    /// connection to the fyde server. The account's master key is persisted
    /// in `secrets` and its role in `settings`; the session token is
    /// persisted, and outgoing calls authenticated, via `sessions`;
    /// `secrets` and `embedding_cache` are cleared, `local_db` wiped and
    /// `local_files` deleted on `logout`, once the local MCP server `mcp`
    /// is stopped; and changelog
    /// consumption on `documents` is started by `create`/`login` (unless
    /// `auto_sync` is off) and stopped by `logout`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn new(
        channel: Channel,
        settings: Arc<dyn SettingsService>,
        secrets: Arc<dyn SecretsService>,
        sessions: Arc<SessionsClient>,
        local_db: Arc<dyn LocalDatabase>,
        local_files: Arc<dyn LocalFiles>,
        documents: Arc<dyn DocumentsService>,
        embedding_cache: Arc<dyn EmbeddingCache>,
        mcp: Arc<dyn McpLifecycle>,
        auto_sync: bool,
    ) -> Result<Self> {
        Ok(Self {
            grpc: Box::new(GrpcClient::new(channel, sessions.clone())),
            opaque: Arc::new(DefaultOpaqueClient),
            settings,
            secrets,
            sessions,
            local_db,
            local_files,
            documents,
            embedding_cache,
            mcp,
            auto_sync,
        })
    }

    /// Creates a client from already-constructed [`FydeClient`] and
    /// [`OpaqueClient`] implementations, for testing against
    /// [`super::grpc_client::MockFydeClient`]/[`super::crypto::MockOpaqueClient`]
    /// instead of a live server and real cryptography. Its embedding cache
    /// and local MCP server panic on any call (see
    /// [`Self::with_embedding_cache`], [`Self::with_mcp`]).
    #[cfg(test)]
    fn with_deps(
        grpc: impl FydeClient + 'static,
        opaque: impl OpaqueClient + 'static,
        settings: Arc<dyn SettingsService>,
        secrets: Arc<dyn SecretsService>,
        local_db: Arc<dyn LocalDatabase>,
        local_files: Arc<dyn LocalFiles>,
        documents: Arc<dyn DocumentsService>,
    ) -> Self {
        Self {
            grpc: Box::new(grpc),
            opaque: Arc::new(opaque),
            settings,
            sessions: Arc::new(SessionsClient::new(secrets.clone())),
            secrets,
            local_db,
            local_files,
            documents,
            embedding_cache: Arc::new(crate::domains::documents::MockEmbeddingCache::new()),
            mcp: Arc::new(crate::domains::mcp::MockLifecycle::new()),
            auto_sync: true,
        }
    }

    #[cfg(test)]
    fn without_auto_sync(mut self) -> Self {
        self.auto_sync = false;
        self
    }

    #[cfg(test)]
    fn with_embedding_cache(mut self, embedding_cache: impl EmbeddingCache + 'static) -> Self {
        self.embedding_cache = Arc::new(embedding_cache);
        self
    }

    #[cfg(test)]
    fn with_mcp(mut self, mcp: impl McpLifecycle + 'static) -> Self {
        self.mcp = Arc::new(mcp);
        self
    }

    /// Runs OPAQUE's `finish_registration` on the blocking pool: it runs the
    /// Argon2id key-stretching function (64 MiB, ~200 ms in release, seconds
    /// in debug), which would otherwise stall the async worker thread it
    /// runs on, and every task scheduled there (changelog sync included).
    async fn finish_registration(
        &self,
        state: RegistrationState,
        password: &str,
        response: Vec<u8>,
    ) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>)> {
        let opaque = self.opaque.clone();
        let password = Zeroizing::new(password.to_string());
        tokio::task::spawn_blocking(move || opaque.finish_registration(state, &password, &response))
            .await
            .context("OPAQUE registration task panicked")?
    }

    /// Runs OPAQUE's `finish_login` on the blocking pool, for the same
    /// reason as [`Self::finish_registration`].
    async fn finish_login(
        &self,
        state: LoginState,
        password: &str,
        response: Vec<u8>,
    ) -> Result<(Vec<u8>, Zeroizing<Vec<u8>>)> {
        let opaque = self.opaque.clone();
        let password = Zeroizing::new(password.to_string());
        tokio::task::spawn_blocking(move || opaque.finish_login(state, &password, &response))
            .await
            .context("OPAQUE login task panicked")?
    }

    /// Clears every trace of the account from this device: its secrets from
    /// the credential store, the embeddings uploads left in memory, every
    /// row of the local database and every other file in the client's
    /// directory. All always run, so a failure in one never leaves the
    /// others' data behind. Changelog consumption must already be stopped,
    /// so it can't write back what's being wiped.
    async fn clear_local_state(&self) -> Result<()> {
        // First, so no assistant reads or writes the vault meanwhile. The
        // wipe below disables it (its port and token go with it).
        self.mcp.shutdown().await;
        let cleared = self
            .secrets
            .clear()
            .await
            .context("failed to clear secrets");
        // Only once the master key is gone: an upload under way caches its
        // embeddings before publishing them, so one that does so after this
        // can't publish, and drops them.
        self.embedding_cache.clear();
        let wiped = self
            .local_db
            .wipe()
            .await
            .context("failed to wipe local database");
        let deleted = self
            .local_files
            .clear()
            .await
            .context("failed to delete local files");
        cleared.and(wiped).and(deleted)
    }

    /// Closes the server's pending exchange for `login_id`, which this
    /// client won't finish for real, by sending it a finalization that can
    /// never verify ([`abandoned_login_finalization`]): `login_id` is
    /// single-use, so the server rejects it and forgets the exchange rather
    /// than keep it in its pending logins. Best effort, bounded by
    /// [`ABANDON_LOGIN_TIMEOUT`], and never fails: the caller's own outcome
    /// (usually `InvalidCredentials`) is what matters.
    async fn abandon_login(&self, login_id: &str, device_name: &str) {
        let upload = abandoned_login_finalization();
        let finish = self.grpc.finish_login(login_id, &upload, device_name, None);
        match tokio::time::timeout(ABANDON_LOGIN_TIMEOUT, finish).await {
            // The expected outcome: UNAUTHENTICATED.
            Ok(Err(_)) => {}
            Ok(Ok(_)) => {
                tracing::warn!("the server accepted an abandoned login's decoy finalization")
            }
            Err(_) => tracing::warn!(
                "closing an abandoned login timed out after {ABANDON_LOGIN_TIMEOUT:?}"
            ),
        }
    }

    /// Fails with [`crate::ErrorCode::AlreadyLoggedIn`] if a session is
    /// already open on this device. Checked by `create`, `login` and
    /// `recover_account` before contacting the server: the local cache isn't
    /// partitioned per account, so opening a second account's session on top
    /// of the first would hand it the first account's cached documents,
    /// changelog cursor and scraper cookies.
    async fn ensure_no_open_session(&self) -> Result<()> {
        if self
            .sessions
            .is_connected()
            .await
            .context("failed to read the session token")?
        {
            return Err(ErrorKind::AlreadyLoggedIn.into());
        }
        Ok(())
    }

    /// Picks where `create`/`login` persist the new session's secrets: the
    /// OS credential store whenever it's usable, otherwise the local
    /// database only if `allow_insecure_storage` — i.e. the user explicitly
    /// accepted it — and [`crate::ErrorCode::SecureStorageUnavailable`]
    /// otherwise. Checked before contacting the server, so a refusal never
    /// leaves an account or session behind on it.
    async fn secret_location(&self, allow_insecure_storage: bool) -> Result<SecretLocation> {
        if self.secrets.is_secure_storage_available().await {
            return Ok(SecretLocation::SecureStorage);
        }
        if !allow_insecure_storage {
            return Err(ErrorKind::SecureStorageUnavailable.into());
        }
        tracing::warn!(
            "no OS credential store available, keeping the account's secrets in the local database"
        );
        Ok(SecretLocation::Database)
    }

    /// Reads back the raw master key `create`/`login` cached in the
    /// credential store.
    async fn read_master_key(&self) -> Result<Zeroizing<Vec<u8>>> {
        self.secrets
            .get(MASTER_KEY_SECRET)
            .await
            .context("failed to read current master key")?
            .map(Zeroizing::new)
            .ok_or_else(|| {
                ErrorKind::Encryption(
                    "no master key found in the credential store; log in or create an account first"
                        .into(),
                )
                .into()
            })
            .and_then(|encoded| decode_master_key(&encoded))
    }

    /// Persists everything a freshly opened session needs locally, at
    /// `location`, then starts changelog consumption (unless `auto_sync` is
    /// off). The session token goes
    /// last: it's what `is_connected` (and so `Client::init` on the next
    /// start) keys off, so a failure partway through never leaves a session
    /// that looks open but has no master key to decrypt anything with.
    /// Neither does it leave the master key behind: `logout` does nothing
    /// without a session token, so on a failure before the token is
    /// persisted, the secrets already written are cleared again.
    async fn open_session(
        &self,
        username: &str,
        session: OpenedSession<'_>,
        raw_master_key: &[u8],
        role: Role,
        location: SecretLocation,
    ) -> Result<()> {
        if let Err(err) = self
            .persist_session(username, session, raw_master_key, role, location)
            .await
        {
            if let Err(clear_err) = self.secrets.clear().await {
                tracing::error!(
                    error = %clear_err,
                    "failed to clear the secrets of a session that couldn't be opened"
                );
            }
            return Err(err);
        }

        if !self.auto_sync {
            return Ok(());
        }
        self.documents
            .start_sync()
            .await
            .context("failed to start changelog sync")
    }

    /// The writes [`Self::open_session`] makes, session token last.
    async fn persist_session(
        &self,
        username: &str,
        session: OpenedSession<'_>,
        raw_master_key: &[u8],
        role: Role,
        location: SecretLocation,
    ) -> Result<()> {
        let encoded_master_key =
            encode_master_key(raw_master_key).context("failed to encode master key")?;
        self.secrets
            .set(MASTER_KEY_SECRET, &encoded_master_key, location)
            .await
            .context("failed to persist master key")?;

        self.settings
            .set(ROLE_SETTING, &role.to_string())
            .await
            .context("failed to persist role")?;

        self.settings
            .set(USERNAME_SETTING, username)
            .await
            .context("failed to persist username")?;

        self.settings
            .set(SESSION_ID_SETTING, &session.id.to_string())
            .await
            .context("failed to persist session id")?;

        self.sessions
            .save_new_session(session.token, location)
            .await
            .context("failed to persist session token")
    }
}

/// Reads what the server's refusal to delete an account means: a wrong
/// password (`PERMISSION_DENIED`) or an administrator account
/// (`FAILED_PRECONDITION`). Anything else passes through.
fn deletion_refusal(err: Error) -> Error {
    match err.code() {
        ErrorCode::PermissionDenied => ErrorKind::InvalidCredentials.into(),
        ErrorCode::FailedPrecondition => ErrorKind::AccountDeletionRefused.into(),
        _ => err,
    }
}

#[async_trait]
impl Service for UsersClient {
    async fn create(
        &self,
        username: &str,
        password: &str,
        device_name: &str,
        allow_insecure_storage: bool,
    ) -> Result<String> {
        ensure_strong_enough(password).context("refused the new account's password")?;
        self.ensure_no_open_session()
            .await
            .context("failed to check that no session is open")?;
        let location = self
            .secret_location(allow_insecure_storage)
            .await
            .context("failed to choose where to keep the session's secrets")?;

        let (state, opaque_request) = self
            .opaque
            .start_registration(password)
            .context("failed to start OPAQUE registration")?;

        let opaque_response = self
            .grpc
            .start_registration(username, &opaque_request)
            .await
            .context("failed to start registration")?;

        let (opaque_upload, export_key) = self
            .finish_registration(state, password, opaque_response)
            .await
            .context("failed to finish OPAQUE registration")?;

        let (raw_master_key, wrapped_master_key) =
            generate_and_wrap_master_key(&export_key).context("failed to generate master key")?;

        let (token, session_id, role) = self
            .grpc
            .finish_registration(
                username,
                &opaque_upload,
                device_name,
                wrapped_master_key.as_bytes(),
                &system_language(),
            )
            .await
            .context("failed to finish registration")?;

        let session = OpenedSession {
            token: &token,
            id: session_id,
        };
        self.open_session(username, session, &raw_master_key, role, location)
            .await
            .context("failed to open the new session locally")?;

        Ok(token)
    }

    async fn login(
        &self,
        username: &str,
        password: &str,
        device_name: &str,
        allow_insecure_storage: bool,
        replace_session_id: Option<&str>,
    ) -> Result<LoginOutcome> {
        self.ensure_no_open_session()
            .await
            .context("failed to check that no session is open")?;
        let location = self
            .secret_location(allow_insecure_storage)
            .await
            .context("failed to choose where to keep the session's secrets")?;

        let (state, opaque_request) = self
            .opaque
            .start_login(password)
            .context("failed to start OPAQUE login")?;

        let (login_id, opaque_response) = self
            .grpc
            .start_login(username, &opaque_request)
            .await
            .context("failed to start login")?;

        // A wrong password usually fails right here, before `FinishLogin`:
        // close the server's side of the exchange before reporting it.
        let (opaque_upload, export_key) =
            match self.finish_login(state, password, opaque_response).await {
                Ok(finished) => finished,
                Err(err) => {
                    self.abandon_login(&login_id, device_name).await;
                    return Err(err).context("failed to finish OPAQUE login");
                }
            };

        let (token, session_id, encrypted_master_key, role) = match self
            .grpc
            .finish_login(&login_id, &opaque_upload, device_name, replace_session_id)
            .await
            .context("failed to log in")?
        {
            FinishedLogin::Succeeded {
                session_token,
                session_id,
                encrypted_master_key,
                role,
            } => (session_token, session_id, encrypted_master_key, role),
            // Nothing to persist: no session was opened.
            FinishedLogin::SessionLimitReached {
                max_sessions,
                sessions,
            } => {
                return Ok(LoginOutcome::SessionLimitReached {
                    max_sessions,
                    sessions,
                });
            }
        };

        let wrapped_master_key = String::from_utf8(encrypted_master_key)
            .map_err(|_| ErrorKind::Encryption("server returned a non-UTF-8 master key".into()))
            .context("failed to decode master key returned by the server")?;
        let raw_master_key = unwrap_master_key(&export_key, &wrapped_master_key)
            .context("failed to unwrap master key returned by the server")?;

        let session = OpenedSession {
            token: &token,
            id: session_id,
        };
        self.open_session(username, session, &raw_master_key, role, location)
            .await
            .context("failed to open the new session locally")?;

        Ok(LoginOutcome::LoggedIn {
            session_token: token,
        })
    }

    async fn logout(&self) -> Result<()> {
        // A token that can't be read says nothing of whether a session is
        // open: local state is cleared all the same, only the server isn't
        // told (the call couldn't carry the token).
        let connected = match self.sessions.is_connected().await {
            Ok(false) => return Ok(()),
            Ok(true) => true,
            Err(err) => {
                tracing::warn!(
                    "failed to read the session token, clearing local state anyway: {err}"
                );
                false
            }
        };

        self.documents.stop_sync();

        // Needs the session token, so it goes before local state is
        // cleared — but its outcome must not decide whether local state is
        // cleared at all.
        if connected {
            match tokio::time::timeout(SERVER_LOGOUT_TIMEOUT, self.grpc.logout()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!("server-side logout failed, clearing local state anyway: {err}")
                }
                Err(_) => tracing::warn!(
                    "server-side logout timed out after {SERVER_LOGOUT_TIMEOUT:?}, clearing local state anyway"
                ),
            }
        }

        self.clear_local_state().await
    }

    async fn delete_account(&self, password: &str) -> Result<()> {
        if !self
            .sessions
            .is_connected()
            .await
            .context("failed to check for an open session")?
        {
            return Err(ErrorKind::NotSignedIn.into());
        }

        let (login_state, opaque_request) = self
            .opaque
            .start_login(password)
            .context("failed to start OPAQUE login")?;
        let (deletion_id, opaque_response) = self
            .grpc
            .start_delete_account(&opaque_request)
            .await
            .map_err(deletion_refusal)
            .context("failed to start deleting the account")?;

        let opaque_upload = match self
            .finish_login(login_state, password, opaque_response)
            .await
        {
            Ok((upload, export_key)) => {
                drop(export_key);
                upload
            }
            Err(err) => {
                // A wrong password fails here, before the server is told:
                // close its pending exchange with a decoy (refused) rather
                // than leave it until it expires.
                let decoy = abandoned_login_finalization();
                let finish = self.grpc.finish_delete_account(&deletion_id, &decoy);
                if tokio::time::timeout(ABANDON_LOGIN_TIMEOUT, finish)
                    .await
                    .is_ok_and(|outcome| outcome.is_ok())
                {
                    tracing::warn!(
                        "the server accepted an abandoned deletion's decoy finalization"
                    );
                }
                return Err(err).context("failed to verify the password");
            }
        };

        self.grpc
            .finish_delete_account(&deletion_id, &opaque_upload)
            .await
            .map_err(deletion_refusal)
            .context("failed to delete the account")?;

        // Deleted on the server: this device's copy goes the way logout's
        // does.
        self.documents.stop_sync();
        self.clear_local_state()
            .await
            .context("failed to clear the deleted account's local state")
    }

    async fn change_password(&self, old_password: &str, new_password: &str) -> Result<()> {
        ensure_strong_enough(new_password).context("refused the new password")?;
        let username = self
            .settings
            .get(USERNAME_SETTING)
            .await
            .context("failed to read cached username")?
            .ok_or_else(|| Error::from(ErrorKind::UsernameUnknown))?;
        // Verifying `old_password` only needs the local half of an OPAQUE
        // login exchange: `finish_login` fails with
        // `ErrorKind::InvalidCredentials` if it can't open the account's
        // envelope, so the real finalization never goes to the server's
        // `FinishLogin` and this never opens a session, unlike a real
        // `login()` call (only a decoy closing the exchange does). The
        // resulting export key isn't needed for anything else: the master
        // key is read back raw from the credential store below, not
        // decrypted from a wrapped form that would need it.
        let (login_state, login_request) = self
            .opaque
            .start_login(old_password)
            .context("failed to start OPAQUE login")?;
        let (login_id, login_response) = self
            .grpc
            .start_login(&username, &login_request)
            .await
            .context("failed to start login")?;
        let verified = self
            .finish_login(login_state, old_password, login_response)
            .await;
        // Never finished for real (that would open a session), whether or
        // not `old_password` checked out.
        self.abandon_login(&login_id, PASSWORD_CHECK_DEVICE_NAME)
            .await;
        let (_, old_export_key) = verified.context("failed to verify current password")?;
        drop(old_export_key);

        let (state, opaque_request) = self
            .opaque
            .start_registration(new_password)
            .context("failed to start OPAQUE registration")?;

        let opaque_response = self
            .grpc
            .start_change_password(&opaque_request)
            .await
            .context("failed to start change password")?;

        let (opaque_upload, new_export_key) = self
            .finish_registration(state, new_password, opaque_response)
            .await
            .context("failed to finish OPAQUE registration")?;

        let raw_master_key = self
            .read_master_key()
            .await
            .context("failed to read the master key to wrap under the new password")?;

        let new_wrapped_master_key = wrap_master_key(&raw_master_key, &new_export_key)
            .context("failed to wrap master key under the new export key")?;

        self.grpc
            .finish_change_password(&opaque_upload, new_wrapped_master_key.as_bytes())
            .await
            .context("failed to finish change password")?;

        Ok(())
    }

    async fn generate_recovery_key(&self) -> Result<String> {
        let raw_master_key = self
            .read_master_key()
            .await
            .context("failed to read the master key to wrap under the recovery key")?;

        let recovery_key = generate_recovery_key().context("failed to generate recovery key")?;
        let recovery_keys =
            derive_recovery_keys(&recovery_key).context("failed to derive recovery keys")?;
        let wrapped_master_key = wrap_master_key_for_recovery(&raw_master_key, &recovery_keys)
            .context("failed to wrap master key under the recovery key")?;

        self.grpc
            .set_recovery_key(&recovery_keys.auth_key, wrapped_master_key.as_bytes())
            .await
            .context("failed to set recovery key")?;

        Ok(recovery_key.to_string())
    }

    async fn delete_recovery_key(&self) -> Result<()> {
        self.grpc
            .delete_recovery_key()
            .await
            .context("failed to delete recovery key")
    }

    async fn recovery_key_status(&self) -> Result<Option<i64>> {
        self.grpc
            .get_recovery_key_status()
            .await
            .context("failed to read recovery key status")
    }

    async fn recover_account(
        &self,
        username: &str,
        recovery_key: &str,
        new_password: &str,
        device_name: &str,
        allow_insecure_storage: bool,
    ) -> Result<String> {
        ensure_strong_enough(new_password).context("refused the new password")?;
        self.ensure_no_open_session()
            .await
            .context("failed to check that no session is open")?;
        let location = self
            .secret_location(allow_insecure_storage)
            .await
            .context("failed to choose where to keep the session's secrets")?;
        let recovery_keys =
            derive_recovery_keys(recovery_key).context("failed to read recovery key")?;

        let (state, opaque_request) = self
            .opaque
            .start_registration(new_password)
            .context("failed to start OPAQUE registration")?;

        let (opaque_response, recovery_encrypted_master_key) = self
            .grpc
            .start_recovery(username, &recovery_keys.auth_key, &opaque_request)
            .await
            .map_err(recovery_key_rejected)
            .context("failed to start recovery")?;

        let wrapped_master_key = String::from_utf8(recovery_encrypted_master_key)
            .map_err(|_| ErrorKind::Encryption("server returned a non-UTF-8 master key".into()))
            .context("failed to decode master key returned by the server")?;
        let raw_master_key = unwrap_master_key_for_recovery(&recovery_keys, &wrapped_master_key)
            .context("failed to unwrap master key under the recovery key")?;

        let (opaque_upload, export_key) = self
            .finish_registration(state, new_password, opaque_response)
            .await
            .context("failed to finish OPAQUE registration")?;
        let new_wrapped_master_key = wrap_master_key(&raw_master_key, &export_key)
            .context("failed to wrap master key under the new export key")?;

        let (token, session_id, role) = self
            .grpc
            .finish_recovery(
                username,
                &recovery_keys.auth_key,
                &opaque_upload,
                new_wrapped_master_key.as_bytes(),
                device_name,
            )
            .await
            .map_err(recovery_key_rejected)
            .context("failed to finish recovery")?;

        let session = OpenedSession {
            token: &token,
            id: session_id,
        };
        self.open_session(username, session, &raw_master_key, role, location)
            .await
            .context("failed to open the new session locally")?;

        Ok(token)
    }

    fn analyze_password(&self, password: &str) -> PasswordAnalysis {
        analyze_password(password)
    }

    async fn list_sessions(&self) -> Result<Vec<OpenSession>> {
        let (sessions, current_session_id) = self
            .grpc
            .list_sessions()
            .await
            .context("failed to list the account's sessions")?;

        Ok(sessions
            .into_iter()
            .map(|session| OpenSession {
                is_current: session.id == current_session_id,
                ..session
            })
            .collect())
    }

    async fn revoke_session(&self, session_id: &str) -> Result<()> {
        self.grpc
            .revoke_session(session_id)
            .await
            .with_context(|| format!("failed to close session {session_id}"))
    }

    async fn is_secure_storage_available(&self) -> bool {
        self.secrets.is_secure_storage_available().await
    }

    async fn set_language(&self, language: &str) -> Result<()> {
        self.settings
            .set(LANGUAGE_SETTING, language)
            .await
            .context("failed to persist language preference")
    }

    async fn get_language(&self) -> Result<Option<String>> {
        self.settings
            .get(LANGUAGE_SETTING)
            .await
            .context("failed to read language preference")
    }

    async fn role(&self) -> Result<Option<Role>> {
        let Some(role) = self
            .settings
            .get(ROLE_SETTING)
            .await
            .context("failed to read cached role")?
        else {
            return Ok(None);
        };

        role.parse()
            .map(Some)
            .map_err(|err| ErrorKind::InvalidResponse(format!("invalid cached role: {err}")).into())
    }
}

/// Registered with `sessions` by [`super::init`]: a session the server
/// rejected is logged out locally, the same way as [`Service::logout`] but
/// without telling the server, which already considers it closed.
#[async_trait]
impl ExpiredSessionHandler for UsersClient {
    async fn end_expired_session(&self) -> Result<()> {
        if !self
            .sessions
            .is_connected()
            .await
            .context("failed to check for the rejected session's token")?
        {
            return Ok(());
        }

        self.documents.stop_sync();
        self.clear_local_state()
            .await
            .context("failed to clear the rejected session's local state")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::FakeOpenSession;
    use super::super::crypto::{MockOpaqueClient, fake_login_state, fake_registration_state};
    use super::super::grpc_client::MockFydeClient;
    use super::*;
    use crate::domains::documents::MockEmbeddingCache;
    use crate::domains::mcp::MockLifecycle;
    use crate::domains::secrets::{MockService as MockSecretsService, SESSION_TOKEN_SECRET};
    use crate::domains::settings::MockService as MockSettingsService;
    use crate::tools::client_dir::MockLocalFiles;
    use crate::tools::sql::MockLocalDatabase;

    fn client_with_deps(
        grpc: impl FydeClient + 'static,
        opaque: impl OpaqueClient + 'static,
        settings: MockSettingsService,
        secrets: MockSecretsService,
    ) -> UsersClient {
        UsersClient::with_deps(
            grpc,
            opaque,
            Arc::new(settings),
            Arc::new(secrets),
            Arc::new(MockLocalDatabase::new()),
            Arc::new(MockLocalFiles::new()),
            Arc::new(RecordingDocuments::default()),
        )
    }

    /// An embedding cache expecting to be cleared exactly once, and nothing
    /// else.
    fn cleared_cache() -> MockEmbeddingCache {
        let mut cache = MockEmbeddingCache::new();
        cache.expect_clear().times(1).return_const(());
        cache
    }

    /// A local MCP server expecting to be shut down exactly once, and
    /// nothing else.
    fn stopped_mcp() -> MockLifecycle {
        let mut mcp = MockLifecycle::new();
        mcp.expect_shutdown().times(1).return_const(());
        mcp
    }

    /// A [`DocumentsService`] fake recording whether
    /// [`DocumentsService::start_sync`]/[`DocumentsService::stop_sync`] were
    /// called, for tests that don't need a live changelog. Every other
    /// method is unused by [`UsersClient`], so left unimplemented.
    #[derive(Default)]
    struct RecordingDocuments {
        start_sync_called: std::sync::atomic::AtomicBool,
        stop_sync_called: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl DocumentsService for RecordingDocuments {
        async fn upload(
            &self,
            _request: crate::domains::documents::UploadRequest,
        ) -> Result<uuid::Uuid> {
            unimplemented!()
        }

        async fn get(
            &self,
            _id: uuid::Uuid,
        ) -> Result<Option<crate::domains::documents::Document>> {
            unimplemented!()
        }

        async fn thumbnail(
            &self,
            _id: uuid::Uuid,
        ) -> Result<Option<crate::domains::documents::Thumbnail>> {
            unimplemented!()
        }

        async fn list(
            &self,
            _offset: i64,
            _limit: i64,
        ) -> Result<Vec<crate::domains::documents::Metadata>> {
            unimplemented!()
        }

        async fn search(
            &self,
            _query: crate::domains::documents::SearchQuery,
        ) -> Result<Vec<crate::domains::documents::Metadata>> {
            unimplemented!()
        }

        async fn search_facets(
            &self,
            _text: &str,
            _filters: &crate::domains::documents::SearchFilters,
        ) -> Result<crate::domains::documents::SearchFacets> {
            unimplemented!()
        }

        async fn similar(
            &self,
            _id: uuid::Uuid,
            _min_confidence: f32,
            _limit: i64,
        ) -> Result<Vec<crate::domains::documents::SimilarDocument>> {
            unimplemented!()
        }

        async fn update_metadata(
            &self,
            _metadata: crate::domains::documents::Metadata,
        ) -> Result<()> {
            unimplemented!()
        }

        async fn move_document(
            &self,
            _id: uuid::Uuid,
            _folder_id: Option<uuid::Uuid>,
        ) -> Result<()> {
            unimplemented!()
        }

        async fn trash(&self, _id: uuid::Uuid) -> Result<()> {
            unimplemented!()
        }

        async fn restore(&self, _id: uuid::Uuid) -> Result<()> {
            unimplemented!()
        }

        async fn list_bin(&self) -> Result<Vec<crate::domains::documents::TrashedDocument>> {
            unimplemented!()
        }

        async fn delete_permanently(&self, _id: uuid::Uuid) -> Result<()> {
            unimplemented!()
        }

        async fn empty_bin(&self) -> Result<u32> {
            unimplemented!()
        }

        async fn bin_retention(&self) -> Result<u16> {
            unimplemented!()
        }

        async fn set_bin_retention(&self, _days: u16) -> Result<()> {
            unimplemented!()
        }

        async fn start_sync(&self) -> Result<()> {
            self.start_sync_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn stop_sync(&self) {
            self.stop_sync_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn indexing_model_error(&self) -> Option<crate::ErrorCode> {
            unimplemented!()
        }

        fn sync_progress(&self) -> crate::SyncProgress {
            unimplemented!()
        }
    }

    /// A [`MockOpaqueClient`] wired up for a successful `create()` call:
    /// `start_registration` returns a placeholder state plus `request`,
    /// and `finish_registration` returns `upload`/`export_key` regardless
    /// of what it's called with, so real OPAQUE/Argon2 never runs in these
    /// tests.
    fn opaque_for_create(
        request: &'static [u8],
        upload: &'static [u8],
        export_key: &'static [u8],
    ) -> MockOpaqueClient {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_registration()
            .times(1)
            .returning(move |_| Ok((fake_registration_state(), request.to_vec())));
        opaque
            .expect_finish_registration()
            .times(1)
            .returning(move |_, _, _| Ok((upload.to_vec(), Zeroizing::new(export_key.to_vec()))));
        opaque
    }

    /// The export key [`opaque_for_login`]'s `MockOpaqueClient` produces —
    /// shared with [`login_master_key`] so callers can build a server
    /// response the resulting `login()` call can actually unwrap.
    const LOGIN_EXPORT_KEY: &[u8] = b"the-login-export-key";

    fn opaque_for_login(request: &'static [u8], upload: &'static [u8]) -> MockOpaqueClient {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_login()
            .times(1)
            .returning(move |_| Ok((fake_login_state(), request.to_vec())));
        opaque
            .expect_finish_login()
            .times(1)
            .returning(move |_, _, _| {
                Ok((upload.to_vec(), Zeroizing::new(LOGIN_EXPORT_KEY.to_vec())))
            });
        opaque
    }

    /// Expects exactly one decoy `FinishLogin` closing the exchange
    /// `login_id` for `device_name` ([`UsersClient::abandon_login`]),
    /// answered the way the server answers a finalization that doesn't
    /// verify.
    fn expect_abandoned_login(
        grpc: &mut MockFydeClient,
        login_id: &'static str,
        device_name: &'static str,
    ) {
        let decoy_len = abandoned_login_finalization().len();
        grpc.expect_finish_login()
            .withf(move |id, upload, name, replace_session_id| {
                id == login_id
                    && upload.len() == decoy_len
                    && name == device_name
                    && replace_session_id.is_none()
            })
            .times(1)
            .returning(|_, _, _, _| {
                Err(tonic::Status::unauthenticated("invalid credentials").into())
            });
    }

    /// A master key wrapped under [`LOGIN_EXPORT_KEY`], for `MockFydeClient`
    /// `finish_login` expectations to return as `encrypted_master_key` —
    /// what a real server would send back, and what `login()` must be able
    /// to unwrap with the export key `opaque_for_login`'s mock produces.
    fn login_master_key() -> Vec<u8> {
        super::super::crypto::generate_and_wrap_master_key(LOGIN_EXPORT_KEY)
            .unwrap()
            .1
            .into_bytes()
    }

    /// The id of the session the server opens in these tests.
    const SESSION_ID: Uuid = Uuid::from_u128(0x0193_0000_0000_7000_8000_0000_0000_0001);

    /// A successful `FinishLogin` answer carrying `encrypted_master_key`.
    fn succeeded(encrypted_master_key: Vec<u8>) -> FinishedLogin {
        FinishedLogin::Succeeded {
            session_token: "a-token".to_string(),
            session_id: SESSION_ID,
            encrypted_master_key,
            role: Role::User,
        }
    }

    #[tokio::test]
    async fn create_returns_and_stores_the_session_token() {
        let opaque = opaque_for_create(b"the-request", b"the-upload", b"the-export-key");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_registration()
            .withf(|username, request| username == "alice" && request == b"the-request")
            .returning(|_, _| Ok(b"the-response".to_vec()));
        mock_grpc
            .expect_finish_registration()
            .withf(|username, upload, device_name, _, _| {
                username == "alice" && upload == b"the-upload" && device_name == "Pierre's iPhone"
            })
            .returning(|_, _, _, _, _| Ok(("a-token".to_string(), SESSION_ID, Role::User)));

        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        let token = client
            .create(
                "alice",
                "correct horse battery staple",
                "Pierre's iPhone",
                false,
            )
            .await
            .unwrap();

        assert_eq!(token, "a-token");
    }

    #[tokio::test]
    async fn create_persists_the_same_raw_master_key_it_sends_wrapped_to_the_server() {
        let opaque = opaque_for_create(b"the-request", b"the-upload", b"the-export-key");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_registration()
            .returning(|_, _| Ok(b"the-response".to_vec()));

        // Captures what `create` sends the server as `encrypted_master_key`
        // so it can be compared against what it persists locally below.
        let sent_master_key: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let capture = sent_master_key.clone();
        mock_grpc.expect_finish_registration().times(1).returning(
            move |_, _, _, encrypted_master_key, _| {
                *capture.lock().unwrap() = Some(encrypted_master_key.to_vec());
                Ok(("a-token".to_string(), SESSION_ID, Role::User))
            },
        );

        let persisted_master_key: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .returning(|_, _, _| Ok(()));
        let set_master_key = persisted_master_key.clone();
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(move |_, value, _| {
                *set_master_key.lock().unwrap() = Some(value.to_string());
                Ok(())
            });
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);
        client
            .create("alice", "correct horse battery staple", "device", false)
            .await
            .unwrap();

        // What's sent to the server is the *wrapped* form (opaque to it);
        // what's persisted locally is the *raw* key underneath — never the
        // wrapped form itself (see `MASTER_KEY_SECRET`'s doc). Unwrapping
        // the sent bytes under the export key `opaque_for_create` produced
        // must yield exactly what was persisted.
        let sent = sent_master_key.lock().unwrap().clone().unwrap();
        let sent_wrapped = String::from_utf8(sent).unwrap();
        let unwrapped_from_sent =
            super::super::crypto::unwrap_master_key(b"the-export-key", &sent_wrapped).unwrap();

        let persisted = persisted_master_key.lock().unwrap().clone().unwrap();
        let persisted_raw = decode_master_key(&persisted).unwrap();

        assert_eq!(unwrapped_from_sent, persisted_raw);
    }

    #[tokio::test]
    async fn create_persists_an_encrypted_master_key_in_the_credential_store() {
        let opaque = opaque_for_create(b"the-request", b"the-upload", b"the-export-key");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_registration()
            .returning(|_, _| Ok(b"the-response".to_vec()));
        mock_grpc
            .expect_finish_registration()
            .returning(|_, _, _, _, _| Ok(("a-token".to_string(), SESSION_ID, Role::User)));

        // Captures what `create` persists so it can be read back and
        // asserted on below, without a generic key/value store.
        let persisted_master_key: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        let set_master_key = persisted_master_key.clone();
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(move |_, value, _| {
                *set_master_key.lock().unwrap() = Some(value.to_string());
                Ok(())
            });
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .create(
                "alice",
                "correct horse battery staple",
                "Pierre's iPhone",
                false,
            )
            .await
            .unwrap();

        let stored = persisted_master_key
            .lock()
            .unwrap()
            .clone()
            .expect("create must persist a master key");
        assert_ne!(stored, "correct horse battery staple");
        assert!(!stored.is_empty());
    }

    #[tokio::test]
    async fn create_persists_the_session_token_in_the_credential_store() {
        let opaque = opaque_for_create(b"the-request", b"the-upload", b"the-export-key");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_registration()
            .returning(|_, _| Ok(b"the-response".to_vec()));
        mock_grpc
            .expect_finish_registration()
            .returning(|_, _, _, _, _| Ok(("a-token".to_string(), SESSION_ID, Role::User)));

        // Captures what `create` persists under `SESSION_TOKEN_SECRET` so
        // it can be read back and asserted on below.
        let persisted_token: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        let set_token = persisted_token.clone();
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(move |_, value, _| {
                *set_token.lock().unwrap() = Some(value.to_string());
                Ok(())
            });
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .create(
                "alice",
                "correct horse battery staple",
                "Pierre's iPhone",
                false,
            )
            .await
            .unwrap();

        assert_eq!(
            persisted_token.lock().unwrap().clone(),
            Some("a-token".to_string())
        );
    }

    #[tokio::test]
    async fn login_closes_the_server_exchange_when_the_password_fails_locally() {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_login()
            .times(1)
            .returning(|_| Ok((fake_login_state(), b"the-request".to_vec())));
        opaque
            .expect_finish_login()
            .times(1)
            .returning(|_, _, _| Err(ErrorKind::InvalidCredentials.into()));
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .times(1)
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        expect_abandoned_login(&mut mock_grpc, "a-login-id", "Pierre's iPhone");

        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .returning(|_| Ok(None));
        // No `expect_set()`: nothing is persisted.
        let client = client_with_deps(mock_grpc, opaque, MockSettingsService::new(), secrets);

        let err = client
            .login("alice", "wrong password", "Pierre's iPhone", false, None)
            .await
            .unwrap_err();

        // The decoy's UNAUTHENTICATED doesn't replace the local verdict.
        assert_eq!(err.code(), ErrorCode::InvalidCredentials);
    }

    #[tokio::test]
    async fn login_returns_and_stores_the_session_token() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .withf(|username, request| username == "alice" && request == b"the-request")
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .withf(|login_id, upload, device_name, replace_session_id| {
                login_id == "a-login-id"
                    && upload == b"the-upload"
                    && device_name == "Pierre's iPhone"
                    && replace_session_id.is_none()
            })
            .returning(|_, _, _, _| Ok(succeeded(login_master_key())));

        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        let token = client
            .login(
                "alice",
                "correct horse battery staple",
                "Pierre's iPhone",
                false,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            token,
            LoginOutcome::LoggedIn {
                session_token: "a-token".to_string()
            }
        );
    }

    #[tokio::test]
    async fn login_clears_the_master_key_again_when_the_session_token_cant_be_persisted() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .times(1)
            .returning(|_, _, _, _| Ok(succeeded(login_master_key())));

        let mut settings = MockSettingsService::new();
        settings.expect_set().times(3).returning(|_, _| Ok(()));
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        let mut order = mockall::Sequence::new();
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .in_sequence(&mut order)
            .returning(|_, _, _| Ok(()));
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .times(1)
            .in_sequence(&mut order)
            .returning(|_, _, _| Err(ErrorKind::Encryption("keychain locked".into()).into()));
        secrets
            .expect_clear()
            .times(1)
            .in_sequence(&mut order)
            .returning(|| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        let err = client
            .login(
                "alice",
                "correct horse battery staple",
                "Pierre's iPhone",
                false,
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::Encryption);
    }

    #[tokio::test]
    async fn login_starts_the_sync() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .times(1)
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .times(1)
            .returning(|_, _, _, _| Ok(succeeded(login_master_key())));
        let mut settings = MockSettingsService::new();
        settings.expect_set().times(3).returning(|_, _| Ok(()));
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets.expect_set().times(2).returning(|_, _, _| Ok(()));
        let documents = Arc::new(RecordingDocuments::default());

        let client = UsersClient::with_deps(
            mock_grpc,
            opaque,
            Arc::new(settings),
            Arc::new(secrets),
            Arc::new(MockLocalDatabase::new()),
            Arc::new(MockLocalFiles::new()),
            documents.clone(),
        );

        client
            .login(
                "alice",
                "correct horse battery staple",
                "Pierre's iPhone",
                false,
                None,
            )
            .await
            .unwrap();

        assert!(
            documents
                .start_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn login_leaves_the_sync_to_the_caller_without_auto_sync() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .times(1)
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .times(1)
            .returning(|_, _, _, _| Ok(succeeded(login_master_key())));
        let mut settings = MockSettingsService::new();
        settings.expect_set().times(3).returning(|_, _| Ok(()));
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets.expect_set().times(2).returning(|_, _, _| Ok(()));
        let documents = Arc::new(RecordingDocuments::default());

        let client = UsersClient::with_deps(
            mock_grpc,
            opaque,
            Arc::new(settings),
            Arc::new(secrets),
            Arc::new(MockLocalDatabase::new()),
            Arc::new(MockLocalFiles::new()),
            documents.clone(),
        )
        .without_auto_sync();

        client
            .login(
                "alice",
                "correct horse battery staple",
                "Pierre's iPhone",
                false,
                None,
            )
            .await
            .unwrap();

        assert!(
            !documents
                .start_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn login_returns_the_open_sessions_at_the_limit_without_persisting_anything() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let open = vec![
            FakeOpenSession::new().with_device_name("laptop").build(),
            FakeOpenSession::new().with_device_name("phone").build(),
        ];
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        let returned = open.clone();
        mock_grpc
            .expect_finish_login()
            .times(1)
            .return_once(move |_, _, _, _| {
                Ok(FinishedLogin::SessionLimitReached {
                    max_sessions: 2,
                    sessions: returned,
                })
            });

        // No `expect_set()` on either mock: the mock panics if `login`
        // persists anything, since no session was opened.
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));

        let client = client_with_deps(mock_grpc, opaque, MockSettingsService::new(), secrets);

        let outcome = client
            .login(
                "alice",
                "correct horse battery staple",
                "device",
                false,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            LoginOutcome::SessionLimitReached {
                max_sessions: 2,
                sessions: open,
            }
        );
    }

    #[tokio::test]
    async fn login_forwards_the_session_to_replace() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .withf(|_, _, _, replace_session_id| *replace_session_id == Some("old-session"))
            .times(1)
            .returning(|_, _, _, _| Ok(succeeded(login_master_key())));

        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets.expect_set().times(2).returning(|_, _, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        let outcome = client
            .login(
                "alice",
                "correct horse battery staple",
                "device",
                false,
                Some("old-session"),
            )
            .await
            .unwrap();

        assert_eq!(
            outcome,
            LoginOutcome::LoggedIn {
                session_token: "a-token".to_string()
            }
        );
    }

    #[tokio::test]
    async fn login_persists_the_session_token_in_the_credential_store() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .returning(|_, _, _, _| Ok(succeeded(login_master_key())));

        let persisted_token: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        let set_token = persisted_token.clone();
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(move |_, value, _| {
                *set_token.lock().unwrap() = Some(value.to_string());
                Ok(())
            });
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .login(
                "alice",
                "correct horse battery staple",
                "device",
                false,
                None,
            )
            .await
            .unwrap();

        assert_eq!(
            persisted_token.lock().unwrap().clone(),
            Some("a-token".to_string())
        );
    }

    #[tokio::test]
    async fn login_persists_the_raw_master_key_it_unwraps_from_the_server() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        let wrapped_master_key = login_master_key();
        let returned_master_key = wrapped_master_key.clone();
        mock_grpc
            .expect_finish_login()
            .returning(move |_, _, _, _| Ok(succeeded(returned_master_key.clone())));

        let persisted_master_key: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let mut settings = MockSettingsService::new();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .returning(|_, _, _| Ok(()));
        let set_master_key = persisted_master_key.clone();
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(move |_, value, _| {
                *set_master_key.lock().unwrap() = Some(value.to_string());
                Ok(())
            });
        settings
            .expect_set()
            .withf(|key, _| key == ROLE_SETTING)
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .login(
                "alice",
                "correct horse battery staple",
                "device",
                false,
                None,
            )
            .await
            .unwrap();

        // What the server returned is the *wrapped* form; what must be
        // persisted locally is the raw key underneath it, unwrapped under
        // the login's export key — never the wrapped form itself (see
        // `MASTER_KEY_SECRET`'s doc).
        let expected_raw = super::super::crypto::unwrap_master_key(
            LOGIN_EXPORT_KEY,
            &String::from_utf8(wrapped_master_key).unwrap(),
        )
        .unwrap();
        let persisted = persisted_master_key.lock().unwrap().clone().unwrap();
        assert_eq!(decode_master_key(&persisted).unwrap(), expected_raw);
    }

    /// A [`MockSecretsService`] reporting a session as already open, the
    /// state `logout` acts on and `create`/`login` refuse to run in.
    fn secrets_with_open_session() -> MockSecretsService {
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .returning(|_| Ok(Some("a-token".to_string())));
        secrets
    }

    #[tokio::test]
    async fn create_refuses_without_contacting_the_server_while_a_session_is_open() {
        // No `MockOpaqueClient`/`MockFydeClient` expectations set up: either
        // panics if called, proving nothing happens before the check.
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets_with_open_session(),
        );

        let err = client
            .create("bob", "correct horse battery staple", "device", false)
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::AlreadyLoggedIn));
    }

    #[tokio::test]
    async fn create_refuses_a_weak_password_before_anything_else() {
        // No expectations on any mock, not even the open-session check:
        // the password is refused first.
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );

        let err = client
            .create("bob", "qwerty", "device", false)
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::WeakPassword(_)));
    }

    #[tokio::test]
    async fn change_password_refuses_a_weak_new_password_before_checking_the_old_one() {
        // No `MockOpaqueClient` expectations: the old password is never
        // verified, and nothing reaches the server.
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );

        let err = client
            .change_password("correct horse battery staple", "qwerty")
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::WeakPassword(_)));
    }

    #[test]
    fn analyze_password_refuses_common_and_short_passwords() {
        for password in ["", "abc", "qwerty", "12345678"] {
            let analysis = analyze_password(password);
            assert_eq!(analysis.strength(), PasswordStrength::Weak, "{password:?}");
            assert!(!analysis.is_accepted(), "{password:?}");
        }
    }

    #[test]
    fn analyze_password_accepts_long_mixed_passwords() {
        let analysis = analyze_password("correct horse battery staple");

        assert_eq!(analysis.strength(), PasswordStrength::VeryStrong);
        assert!(analysis.is_accepted());
        assert!(analysis.score() >= 75);
    }

    #[test]
    fn analyze_password_counts_characters_not_bytes() {
        assert_eq!(analyze_password("éléphant").length(), 8);
    }

    /// A [`MockSecretsService`] with no session open, on a device whose OS
    /// credential store is `available` or not.
    fn secrets_without_session(available: bool) -> MockSecretsService {
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .returning(|_| Ok(None));
        secrets
            .expect_is_secure_storage_available()
            .returning(move || available);
        secrets
    }

    #[tokio::test]
    async fn create_refuses_without_contacting_the_server_when_secure_storage_is_unavailable() {
        // No `MockOpaqueClient`/`MockFydeClient` expectations set up: either
        // panics if called, so no account is created server-side for a
        // session this device couldn't keep.
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets_without_session(false),
        );

        let err = client
            .create("alice", "correct horse battery staple", "device", false)
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::SecureStorageUnavailable));
    }

    #[tokio::test]
    async fn create_keeps_secrets_in_the_database_when_allowed_without_secure_storage() {
        let opaque = opaque_for_create(b"the-request", b"the-upload", b"the-export-key");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_registration()
            .returning(|_, _| Ok(b"the-response".to_vec()));
        mock_grpc
            .expect_finish_registration()
            .returning(|_, _, _, _, _| Ok(("a-token".to_string(), SESSION_ID, Role::User)));
        let mut settings = MockSettingsService::new();
        settings.expect_set().returning(|_, _| Ok(()));
        let mut secrets = secrets_without_session(false);
        secrets
            .expect_set()
            .withf(|key, _, location| {
                key == MASTER_KEY_SECRET && *location == SecretLocation::Database
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        secrets
            .expect_set()
            .withf(|key, value, location| {
                key == SESSION_TOKEN_SECRET
                    && value == "a-token"
                    && *location == SecretLocation::Database
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .create("alice", "correct horse battery staple", "device", true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_keeps_secrets_in_secure_storage_whenever_available() {
        let opaque = opaque_for_create(b"the-request", b"the-upload", b"the-export-key");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_registration()
            .returning(|_, _| Ok(b"the-response".to_vec()));
        mock_grpc
            .expect_finish_registration()
            .returning(|_, _, _, _, _| Ok(("a-token".to_string(), SESSION_ID, Role::User)));
        let mut settings = MockSettingsService::new();
        settings.expect_set().returning(|_, _| Ok(()));
        let mut secrets = secrets_without_session(true);
        // Both secrets, despite `allow_insecure_storage`: the flag only
        // matters on a device without a credential store.
        secrets
            .expect_set()
            .withf(|_, _, location| *location == SecretLocation::SecureStorage)
            .times(2)
            .returning(|_, _, _| Ok(()));
        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .create("alice", "correct horse battery staple", "device", true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn login_refuses_without_contacting_the_server_when_secure_storage_is_unavailable() {
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets_without_session(false),
        );

        let err = client
            .login(
                "alice",
                "correct horse battery staple",
                "device",
                false,
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::SecureStorageUnavailable));
    }

    #[tokio::test]
    async fn login_keeps_secrets_in_the_database_when_allowed_without_secure_storage() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .returning(|_, _, _, _| Ok(succeeded(login_master_key())));
        let mut settings = MockSettingsService::new();
        settings.expect_set().returning(|_, _| Ok(()));
        let mut secrets = secrets_without_session(false);
        secrets
            .expect_set()
            .withf(|key, _, location| {
                key == MASTER_KEY_SECRET && *location == SecretLocation::Database
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        secrets
            .expect_set()
            .withf(|key, value, location| {
                key == SESSION_TOKEN_SECRET
                    && value == "a-token"
                    && *location == SecretLocation::Database
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .login(
                "alice",
                "correct horse battery staple",
                "device",
                true,
                None,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn login_refuses_without_contacting_the_server_while_a_session_is_open() {
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets_with_open_session(),
        );

        let err = client
            .login("bob", "correct horse battery staple", "device", false, None)
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::AlreadyLoggedIn));
    }

    #[tokio::test]
    async fn login_persists_nothing_when_the_returned_master_key_cannot_be_unwrapped() {
        let opaque = opaque_for_login(b"the-request", b"the-upload");
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-response".to_vec())));
        mock_grpc
            .expect_finish_login()
            .returning(|_, _, _, _| Ok(succeeded(b"not a wrapped master key".to_vec())));

        // No `expect_set()` on either mock: the mock panics if `login`
        // persists anything — in particular the session token, which would
        // otherwise leave a session that looks open but can't decrypt.
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_is_secure_storage_available()
            .returning(|| true);
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));

        let client = client_with_deps(mock_grpc, opaque, MockSettingsService::new(), secrets);

        client
            .login(
                "alice",
                "correct horse battery staple",
                "device",
                false,
                None,
            )
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn list_sessions_flags_the_current_session() {
        let laptop = FakeOpenSession::new().with_device_name("laptop").build();
        let phone = FakeOpenSession::new().with_device_name("phone").build();
        let phone_id = phone.id().to_string();
        let listed = vec![laptop.clone(), phone.clone()];
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_list_sessions()
            .times(1)
            .return_once(move || Ok((listed, phone_id)));

        let client = client_with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );
        let sessions = client.list_sessions().await.unwrap();

        assert_eq!(
            sessions,
            vec![
                laptop,
                FakeOpenSession::new()
                    .with_id(phone.id())
                    .with_device_name("phone")
                    .with_created_at(phone.created_at())
                    .with_is_current(true)
                    .build(),
            ]
        );
    }

    #[tokio::test]
    async fn revoke_session_closes_the_named_session() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_revoke_session()
            .withf(|session_id| session_id == "the-session")
            .times(1)
            .returning(|_| Ok(()));

        let client = client_with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );

        client.revoke_session("the-session").await.unwrap();
    }

    #[tokio::test]
    async fn revoke_session_propagates_the_servers_refusal() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_revoke_session()
            .times(1)
            .returning(|_| Err(tonic::Status::not_found("session not found").into()));

        let client = client_with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );
        let err = client.revoke_session("the-session").await.unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::NotFoundOnServer);
    }

    #[tokio::test]
    async fn logout_closes_the_server_session_and_clears_local_state() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc.expect_logout().times(1).returning(|| Ok(()));

        let mut secrets = secrets_with_open_session();
        secrets.expect_clear().times(1).returning(|| Ok(()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));

        let client = UsersClient::with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(stopped_mcp());

        client.logout().await.unwrap();
    }

    #[tokio::test]
    async fn logout_clears_the_embedding_cache_only_once_the_secrets_are_cleared() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc.expect_logout().times(1).returning(|| Ok(()));

        let mut order = mockall::Sequence::new();
        let mut secrets = secrets_with_open_session();
        secrets
            .expect_clear()
            .times(1)
            .in_sequence(&mut order)
            .returning(|| Ok(()));
        let mut cache = MockEmbeddingCache::new();
        cache
            .expect_clear()
            .times(1)
            .in_sequence(&mut order)
            .return_const(());
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));

        let client = UsersClient::with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cache)
        .with_mcp(stopped_mcp());

        client.logout().await.unwrap();
    }

    #[tokio::test]
    async fn logout_stops_the_local_mcp_server_before_clearing_the_secrets() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc.expect_logout().times(1).returning(|| Ok(()));

        let mut order = mockall::Sequence::new();
        let mut mcp = MockLifecycle::new();
        mcp.expect_shutdown()
            .times(1)
            .in_sequence(&mut order)
            .return_const(());
        let mut secrets = secrets_with_open_session();
        secrets
            .expect_clear()
            .times(1)
            .in_sequence(&mut order)
            .returning(|| Ok(()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));

        let client = UsersClient::with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(mcp);

        client.logout().await.unwrap();
    }

    #[tokio::test]
    async fn logout_clears_local_state_even_if_the_server_rejects_it() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_logout()
            .times(1)
            .returning(|| Err(ErrorKind::Grpc(tonic::Status::unavailable("server down")).into()));

        let mut secrets = secrets_with_open_session();
        secrets.expect_clear().times(1).returning(|| Ok(()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));

        let client = UsersClient::with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(stopped_mcp());

        client.logout().await.unwrap();
    }

    #[tokio::test]
    async fn logout_still_wipes_the_local_database_if_clearing_secrets_fails() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc.expect_logout().returning(|| Ok(()));

        let mut secrets = secrets_with_open_session();
        secrets
            .expect_clear()
            .times(1)
            .returning(|| Err(ErrorKind::Encryption("keychain locked".into()).into()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));

        let client = UsersClient::with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(stopped_mcp());

        assert!(client.logout().await.is_err());
    }

    #[tokio::test]
    async fn logout_still_clears_secrets_and_the_local_database_if_deleting_files_fails() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc.expect_logout().times(1).returning(|| Ok(()));

        let mut secrets = secrets_with_open_session();
        secrets.expect_clear().times(1).returning(|| Ok(()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files
            .expect_clear()
            .times(1)
            .returning(|| Err(std::io::Error::other("permission denied").into()));

        let client = UsersClient::with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(stopped_mcp());

        assert!(client.logout().await.is_err());
    }

    #[tokio::test]
    async fn logout_is_a_no_op_without_an_open_session() {
        // No `expect_logout()`/`expect_clear()`/`expect_wipe()` set up: each
        // mock panics if called.
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        let documents = Arc::new(RecordingDocuments::default());

        let client = UsersClient::with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(MockLocalDatabase::new()),
            Arc::new(MockLocalFiles::new()),
            documents.clone(),
        );

        client.logout().await.unwrap();

        assert!(
            !documents
                .stop_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn logout_clears_local_state_without_telling_the_server_when_the_token_cant_be_read() {
        // No `expect_logout()`: the mock panics if the server is called.
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Err(ErrorKind::Encryption("keychain locked".into()).into()));
        secrets.expect_clear().times(1).returning(|| Ok(()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));
        let mut mcp = MockLifecycle::new();
        mcp.expect_shutdown().times(1).return_const(());

        let client = UsersClient::with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(mcp);

        client.logout().await.unwrap();
    }

    #[tokio::test]
    async fn logout_stops_a_running_sync() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc.expect_logout().returning(|| Ok(()));

        let mut secrets = secrets_with_open_session();
        secrets.expect_clear().returning(|| Ok(()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().returning(|| Ok(()));
        let documents = Arc::new(RecordingDocuments::default());

        let client = UsersClient::with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            documents.clone(),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(stopped_mcp());

        client.logout().await.unwrap();

        assert!(
            documents
                .stop_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn end_expired_session_stops_sync_and_clears_local_state_without_telling_the_server() {
        // No `expect_logout()`: the mock panics if the server is told.
        let mut secrets = secrets_with_open_session();
        secrets.expect_clear().times(1).returning(|| Ok(()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));
        let documents = Arc::new(RecordingDocuments::default());

        let client = UsersClient::with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            documents.clone(),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(stopped_mcp());

        client.end_expired_session().await.unwrap();

        assert!(
            documents
                .stop_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn end_expired_session_still_wipes_the_local_database_if_clearing_secrets_fails() {
        let mut secrets = secrets_with_open_session();
        secrets
            .expect_clear()
            .times(1)
            .returning(|| Err(ErrorKind::Encryption("keychain locked".into()).into()));
        let mut local_db = MockLocalDatabase::new();
        local_db.expect_wipe().times(1).returning(|| Ok(()));
        let mut local_files = MockLocalFiles::new();
        local_files.expect_clear().times(1).returning(|| Ok(()));

        let client = UsersClient::with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            Arc::new(RecordingDocuments::default()),
        )
        .with_embedding_cache(cleared_cache())
        .with_mcp(stopped_mcp());

        let err = client.end_expired_session().await.unwrap_err();

        assert!(err.has_context());
    }

    #[tokio::test]
    async fn end_expired_session_is_a_no_op_once_the_session_is_already_gone() {
        // No `expect_clear()`/`expect_wipe()`: each mock panics if called.
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_| Ok(None));
        let documents = Arc::new(RecordingDocuments::default());

        let client = UsersClient::with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(MockLocalDatabase::new()),
            Arc::new(MockLocalFiles::new()),
            documents.clone(),
        );

        client.end_expired_session().await.unwrap();

        assert!(
            !documents
                .stop_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    const OLD_EXPORT_KEY: &[u8] = b"the-old-export-key";
    const NEW_EXPORT_KEY: &[u8] = b"the-new-export-key";

    /// A [`MockSettingsService`] whose cached username (see
    /// [`USERNAME_SETTING`]) is `alice`, read once by `change_password()`.
    fn settings_with_username() -> MockSettingsService {
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == USERNAME_SETTING)
            .times(1)
            .returning(|_| Ok(Some("alice".to_string())));
        settings
    }

    /// A [`MockOpaqueClient`] wired up for a successful `change_password()`
    /// call: verifying the old password locally (`start_login`/
    /// `finish_login`, never reaching the server's `FinishLogin`) and
    /// registering the new one (`start_registration`/`finish_registration`),
    /// regardless of what either is called with, so real OPAQUE/Argon2
    /// never runs in these tests.
    fn opaque_for_change_password() -> MockOpaqueClient {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_login()
            .times(1)
            .returning(|_| Ok((fake_login_state(), b"the-login-request".to_vec())));
        opaque.expect_finish_login().times(1).returning(|_, _, _| {
            Ok((
                b"the-login-upload".to_vec(),
                Zeroizing::new(OLD_EXPORT_KEY.to_vec()),
            ))
        });
        opaque
            .expect_start_registration()
            .times(1)
            .returning(|_| Ok((fake_registration_state(), b"the-new-request".to_vec())));
        opaque
            .expect_finish_registration()
            .times(1)
            .returning(|_, _, _| {
                Ok((
                    b"the-new-upload".to_vec(),
                    Zeroizing::new(NEW_EXPORT_KEY.to_vec()),
                ))
            });
        opaque
    }

    /// An OPAQUE client for one `delete_account`, whose local finish
    /// answers `password_ok`.
    fn opaque_for_deletion(password_ok: bool) -> MockOpaqueClient {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_login()
            .withf(|password| password == "the password")
            .times(1)
            .returning(|_| Ok((fake_login_state(), b"the-request".to_vec())));
        opaque
            .expect_finish_login()
            .withf(|_, password, response| {
                password == "the password" && response == b"the-response"
            })
            .times(1)
            .returning(move |_, _, _| {
                if password_ok {
                    Ok((b"the-upload".to_vec(), Zeroizing::new(vec![1; 64])))
                } else {
                    Err(ErrorKind::InvalidCredentials.into())
                }
            });
        opaque
    }

    fn expect_deletion_started(grpc: &mut MockFydeClient) {
        grpc.expect_start_delete_account()
            .withf(|request| request == b"the-request")
            .times(1)
            .returning(|_| Ok(("a-deletion".to_string(), b"the-response".to_vec())));
    }

    /// A client for `delete_account` whose local state expects to be wiped
    /// (`wiped`) or left alone.
    fn deletion_client(
        grpc: MockFydeClient,
        opaque: MockOpaqueClient,
        wiped: bool,
    ) -> (UsersClient, Arc<RecordingDocuments>) {
        let mut secrets = secrets_with_open_session();
        let mut local_db = MockLocalDatabase::new();
        let mut local_files = MockLocalFiles::new();
        if wiped {
            secrets.expect_clear().times(1).returning(|| Ok(()));
            local_db.expect_wipe().times(1).returning(|| Ok(()));
            local_files.expect_clear().times(1).returning(|| Ok(()));
        }
        let documents = Arc::new(RecordingDocuments::default());
        let client = UsersClient::with_deps(
            grpc,
            opaque,
            Arc::new(MockSettingsService::new()),
            Arc::new(secrets),
            Arc::new(local_db),
            Arc::new(local_files),
            documents.clone(),
        );
        let client = if wiped {
            client
                .with_embedding_cache(cleared_cache())
                .with_mcp(stopped_mcp())
        } else {
            client
        };
        (client, documents)
    }

    #[tokio::test]
    async fn delete_account_proves_the_password_then_wipes_this_device() {
        let mut grpc = MockFydeClient::new();
        expect_deletion_started(&mut grpc);
        grpc.expect_finish_delete_account()
            .withf(|id, upload| id == "a-deletion" && upload == b"the-upload")
            .times(1)
            .returning(|_, _| Ok(()));
        let (client, documents) = deletion_client(grpc, opaque_for_deletion(true), true);

        client.delete_account("the password").await.unwrap();

        assert!(
            documents
                .stop_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn delete_account_with_a_wrong_password_closes_the_exchange_and_keeps_everything() {
        let mut grpc = MockFydeClient::new();
        expect_deletion_started(&mut grpc);
        // The decoy closing the server's pending exchange, never the real
        // upload: the password failed locally.
        grpc.expect_finish_delete_account()
            .withf(|id, upload| id == "a-deletion" && upload != b"the-upload")
            .times(1)
            .returning(|_, _| Err(tonic::Status::permission_denied("invalid password").into()));
        let (client, documents) = deletion_client(grpc, opaque_for_deletion(false), false);

        let err = client.delete_account("the password").await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidCredentials);
        assert!(
            !documents
                .stop_sync_called
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn delete_account_reads_the_servers_permission_denied_as_a_wrong_password() {
        let mut grpc = MockFydeClient::new();
        expect_deletion_started(&mut grpc);
        grpc.expect_finish_delete_account()
            .times(1)
            .returning(|_, _| Err(tonic::Status::permission_denied("invalid password").into()));
        let (client, _) = deletion_client(grpc, opaque_for_deletion(true), false);

        let err = client.delete_account("the password").await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidCredentials);
    }

    #[tokio::test]
    async fn delete_account_of_an_administrator_is_refused_before_any_password_is_checked() {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_login()
            .times(1)
            .returning(|_| Ok((fake_login_state(), b"the-request".to_vec())));
        // No `expect_finish_login()`: the refusal comes first.
        let mut grpc = MockFydeClient::new();
        grpc.expect_start_delete_account().times(1).returning(|_| {
            Err(tonic::Status::failed_precondition("an admin account can't delete itself").into())
        });
        let (client, _) = deletion_client(grpc, opaque, false);

        let err = client.delete_account("the password").await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::AccountDeletionRefused);
    }

    #[tokio::test]
    async fn delete_account_needs_a_session_on_this_device() {
        // No expectations on the OPAQUE client or the server: nothing runs.
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == SESSION_TOKEN_SECRET)
            .returning(|_| Ok(None));
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets,
        );

        let err = client.delete_account("the password").await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::NotSignedIn);
    }

    #[tokio::test]
    async fn change_password_sends_the_raw_master_key_wrapped_under_the_new_export_key() {
        let opaque = opaque_for_change_password();
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .withf(|username, request| username == "alice" && request == b"the-login-request")
            .times(1)
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-login-response".to_vec())));
        // Closed with a decoy even though the old password checked out: the
        // real finalization would open a session.
        expect_abandoned_login(&mut mock_grpc, "a-login-id", PASSWORD_CHECK_DEVICE_NAME);
        mock_grpc
            .expect_start_change_password()
            .withf(|request| request == b"the-new-request")
            .times(1)
            .returning(|_| Ok(b"the-registration-response".to_vec()));

        // Captures what `change_password` sends the server as the new
        // `encrypted_master_key`, so it can be checked against the raw key
        // read back from the credential store below.
        let sent_master_key: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let capture = sent_master_key.clone();
        mock_grpc
            .expect_finish_change_password()
            .withf(|upload, key| upload == b"the-new-upload" && !key.is_empty())
            .times(1)
            .returning(move |_, key| {
                *capture.lock().unwrap() = Some(key.to_vec());
                Ok(())
            });

        let raw_master_key = b"the-raw-master-key--------------".to_vec();
        let encoded_master_key = encode_master_key(&raw_master_key).unwrap().to_string();

        let settings = settings_with_username();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(move |_| Ok(Some(encoded_master_key.clone())));
        // No `expect_set()` set up: the mock panics if it's called, proving
        // `change_password` never rewrites the master key — the raw key it
        // already cached stays untouched, since only what protects it
        // server-side changes.

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        client
            .change_password("old password", "new password")
            .await
            .unwrap();

        let sent = sent_master_key.lock().unwrap().clone().unwrap();
        let sent_wrapped = String::from_utf8(sent).unwrap();
        let unwrapped_from_sent =
            super::super::crypto::unwrap_master_key(NEW_EXPORT_KEY, &sent_wrapped).unwrap();
        assert_eq!(*unwrapped_from_sent, raw_master_key);
    }

    #[tokio::test]
    async fn change_password_fails_on_the_wrong_old_password_without_registering_a_new_one() {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_login()
            .times(1)
            .returning(|_| Ok((fake_login_state(), b"the-login-request".to_vec())));
        opaque
            .expect_finish_login()
            .times(1)
            .returning(|_, _, _| Err(ErrorKind::InvalidCredentials.into()));
        // No `expect_start_registration()`/`expect_finish_registration()`
        // set up: the mock panics if either is called, proving a wrong old
        // password never reaches the new-password registration exchange.

        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .withf(|username, _| username == "alice")
            .times(1)
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-login-response".to_vec())));
        expect_abandoned_login(&mut mock_grpc, "a-login-id", PASSWORD_CHECK_DEVICE_NAME);
        // No `expect_start_change_password()`/`expect_finish_change_password()`
        // set up either: the mock panics if either is called.

        let settings = settings_with_username();
        let secrets = MockSecretsService::new();
        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        let err = client
            .change_password("wrong password", "new password")
            .await
            .unwrap_err();

        assert!(err.has_context());
    }

    #[tokio::test]
    async fn change_password_fails_without_a_master_key_in_the_credential_store() {
        let opaque = opaque_for_change_password();
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_login()
            .times(1)
            .returning(|_, _| Ok(("a-login-id".to_string(), b"the-login-response".to_vec())));
        expect_abandoned_login(&mut mock_grpc, "a-login-id", PASSWORD_CHECK_DEVICE_NAME);
        mock_grpc
            .expect_start_change_password()
            .times(1)
            .returning(|_| Ok(b"the-registration-response".to_vec()));
        // No `expect_finish_change_password()` set up: the mock panics if
        // it's called, proving a missing local master key is caught before
        // ever sending the new registration record to the server.

        let settings = settings_with_username();
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(|_| Ok(None));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        let err = client
            .change_password("old password", "new password")
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::Encryption(_)));
    }

    #[tokio::test]
    async fn change_password_fails_without_a_cached_username_before_any_server_call() {
        // No `MockFydeClient`/`MockOpaqueClient` expectations: the mocks
        // panic if called, proving nothing is verified or sent without a
        // username to verify the current password against.
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == USERNAME_SETTING)
            .times(1)
            .returning(|_| Ok(None));
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            settings,
            MockSecretsService::new(),
        );

        let err = client
            .change_password("old password", "new password")
            .await
            .unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::UsernameUnknown));
        assert_eq!(err.code(), ErrorCode::UsernameUnknown);
    }

    #[tokio::test]
    async fn set_language_persists_it_under_language_setting() {
        let mut settings = MockSettingsService::new();
        let secrets = MockSecretsService::new();
        settings
            .expect_set()
            .withf(|key, value| key == LANGUAGE_SETTING && value == "fr")
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            settings,
            secrets,
        );

        client.set_language("fr").await.unwrap();
    }

    #[tokio::test]
    async fn get_language_returns_the_persisted_value() {
        let mut settings = MockSettingsService::new();
        let secrets = MockSecretsService::new();
        settings
            .expect_get()
            .withf(|key| key == LANGUAGE_SETTING)
            .times(1)
            .returning(|_| Ok(Some("fr".to_string())));

        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            settings,
            secrets,
        );

        assert_eq!(client.get_language().await.unwrap(), Some("fr".to_string()));
    }

    #[tokio::test]
    async fn get_language_returns_none_when_never_set() {
        let mut settings = MockSettingsService::new();
        let secrets = MockSecretsService::new();
        settings
            .expect_get()
            .withf(|key| key == LANGUAGE_SETTING)
            .times(1)
            .returning(|_| Ok(None));

        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            settings,
            secrets,
        );

        assert_eq!(client.get_language().await.unwrap(), None);
    }

    #[test]
    fn language_code_takes_the_language_of_posix_and_bcp47_locales() {
        assert_eq!(language_code("fr"), Some("fr".to_string()));
        assert_eq!(language_code("FR"), Some("fr".to_string()));
        assert_eq!(language_code("fr_FR.UTF-8"), Some("fr".to_string()));
        assert_eq!(language_code("fr-FR"), Some("fr".to_string()));
        assert_eq!(language_code("en_US"), Some("en".to_string()));
    }

    #[test]
    fn env_language_skips_variables_set_to_an_empty_string() {
        let env = |name: &str| match name {
            "LC_ALL" => Some(String::new()),
            "LANG" => Some("fr_FR.UTF-8".to_string()),
            _ => None,
        };
        assert_eq!(env_language(env), Some("fr".to_string()));
    }

    #[test]
    fn env_language_takes_the_first_non_empty_variable_in_posix_order() {
        let env = |name: &str| match name {
            "LC_ALL" => None,
            "LC_MESSAGES" => Some("de_DE".to_string()),
            "LANG" => Some("fr_FR.UTF-8".to_string()),
            _ => None,
        };
        assert_eq!(env_language(env), Some("de".to_string()));
    }

    #[test]
    fn env_language_keeps_a_non_empty_c_locale_from_falling_through() {
        let env = |name: &str| match name {
            "LC_ALL" => Some("C".to_string()),
            "LANG" => Some("fr_FR.UTF-8".to_string()),
            _ => None,
        };
        assert_eq!(env_language(env), None);
    }

    #[test]
    fn language_code_rejects_what_is_not_a_language() {
        assert_eq!(language_code(""), None);
        assert_eq!(language_code("C"), None);
        assert_eq!(language_code("POSIX"), None);
        assert_eq!(language_code("C.UTF-8"), None);
        assert_eq!(language_code("12"), None);
    }

    #[tokio::test]
    async fn role_returns_the_cached_value() {
        let mut settings = MockSettingsService::new();
        let secrets = MockSecretsService::new();
        settings
            .expect_get()
            .withf(|key| key == ROLE_SETTING)
            .times(1)
            .returning(|_| Ok(Some("admin".to_string())));

        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            settings,
            secrets,
        );

        assert_eq!(client.role().await.unwrap(), Some(Role::Admin));
    }

    #[tokio::test]
    async fn role_returns_none_when_never_set() {
        let mut settings = MockSettingsService::new();
        let secrets = MockSecretsService::new();
        settings
            .expect_get()
            .withf(|key| key == ROLE_SETTING)
            .times(1)
            .returning(|_| Ok(None));

        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            settings,
            secrets,
        );

        assert_eq!(client.role().await.unwrap(), None);
    }

    /// A [`MockSecretsService`] holding `master_key` as the cached master key.
    fn secrets_with_master_key(master_key: Vec<u8>) -> MockSecretsService {
        let mut secrets = MockSecretsService::new();
        let encoded = encode_master_key(&master_key).unwrap().to_string();
        secrets
            .expect_get()
            .withf(|key| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(move |_| Ok(Some(encoded.clone())));
        secrets
    }

    #[tokio::test]
    async fn generate_recovery_key_sends_the_master_key_wrapped_under_the_returned_key() {
        let master_key = vec![42u8; 32];
        let sent_auth_key: Arc<Mutex<Vec<u8>>> = Arc::default();
        let sent_wrapped: Arc<Mutex<Vec<u8>>> = Arc::default();
        let mut mock_grpc = MockFydeClient::new();
        let (capture_auth_key, capture_wrapped) = (sent_auth_key.clone(), sent_wrapped.clone());
        mock_grpc
            .expect_set_recovery_key()
            .times(1)
            .returning(move |auth_key, wrapped| {
                *capture_auth_key.lock().unwrap() = auth_key.to_vec();
                *capture_wrapped.lock().unwrap() = wrapped.to_vec();
                Ok(())
            });

        let client = client_with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets_with_master_key(master_key.clone()),
        );

        let recovery_key = client.generate_recovery_key().await.unwrap();

        assert_eq!(recovery_key.split(' ').count(), 24);
        let keys = derive_recovery_keys(&recovery_key).unwrap();
        assert_eq!(*sent_auth_key.lock().unwrap(), keys.auth_key);
        let wrapped = sent_wrapped.lock().unwrap().clone();
        let unwrapped =
            unwrap_master_key_for_recovery(&keys, &String::from_utf8(wrapped).unwrap()).unwrap();
        assert_eq!(*unwrapped, master_key);
    }

    #[tokio::test]
    async fn generate_recovery_key_generates_a_new_key_each_time() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_set_recovery_key()
            .times(2)
            .returning(|_, _| Ok(()));
        let mut secrets = MockSecretsService::new();
        let encoded = encode_master_key(&[42u8; 32]).unwrap().to_string();
        secrets
            .expect_get()
            .withf(|key| key == MASTER_KEY_SECRET)
            .times(2)
            .returning(move |_| Ok(Some(encoded.clone())));

        let client = client_with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets,
        );

        let first = client.generate_recovery_key().await.unwrap();
        let second = client.generate_recovery_key().await.unwrap();

        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn generate_recovery_key_fails_without_a_master_key_in_the_credential_store() {
        // No `expect_set_recovery_key()`: the server must not be called.
        let mut secrets = MockSecretsService::new();
        secrets
            .expect_get()
            .withf(|key| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(|_| Ok(None));

        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets,
        );

        let err = client.generate_recovery_key().await.unwrap_err();

        assert!(matches!(err.kind(), ErrorKind::Encryption(_)));
    }

    #[tokio::test]
    async fn delete_recovery_key_deletes_it_on_the_server() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_delete_recovery_key()
            .times(1)
            .returning(|| Ok(()));

        let client = client_with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );

        client.delete_recovery_key().await.unwrap();
    }

    #[tokio::test]
    async fn recovery_key_status_reports_the_servers_answer() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_get_recovery_key_status()
            .times(1)
            .returning(|| Ok(Some(1_700_000_000)));

        let client = client_with_deps(
            mock_grpc,
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );

        assert_eq!(
            client.recovery_key_status().await.unwrap(),
            Some(1_700_000_000)
        );
    }

    const NEW_PASSWORD: &str = "correct horse battery staple";

    #[tokio::test]
    async fn recover_account_rewraps_the_recovered_master_key_and_opens_a_session() {
        let master_key = vec![42u8; 32];
        let recovery_key = generate_recovery_key().unwrap();
        let keys = derive_recovery_keys(&recovery_key).unwrap();
        let recovery_wrapped = wrap_master_key_for_recovery(&master_key, &keys)
            .unwrap()
            .into_bytes();

        let opaque = opaque_for_create(b"the-request", b"the-upload", NEW_EXPORT_KEY);
        let mut mock_grpc = MockFydeClient::new();
        let auth_key = keys.auth_key;
        mock_grpc
            .expect_start_recovery()
            .withf(move |username, sent_auth_key, request| {
                username == "alice" && sent_auth_key == auth_key && request == b"the-request"
            })
            .times(1)
            .returning(move |_, _, _| Ok((b"the-response".to_vec(), recovery_wrapped.clone())));
        let sent_master_key: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let capture = sent_master_key.clone();
        mock_grpc
            .expect_finish_recovery()
            .withf(move |username, sent_auth_key, upload, _, device_name| {
                username == "alice"
                    && sent_auth_key == auth_key
                    && upload == b"the-upload"
                    && device_name == "device"
            })
            .times(1)
            .returning(move |_, _, _, wrapped, _| {
                *capture.lock().unwrap() = Some(wrapped.to_vec());
                Ok(("a-token".to_string(), SESSION_ID, Role::User))
            });

        let mut secrets = secrets_without_session(true);
        secrets
            .expect_set()
            .withf(|key, _, _| key == SESSION_TOKEN_SECRET)
            .times(1)
            .returning(|_, _, _| Ok(()));
        let persisted_master_key: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let persist = persisted_master_key.clone();
        secrets
            .expect_set()
            .withf(|key, _, _| key == MASTER_KEY_SECRET)
            .times(1)
            .returning(move |_, value, _| {
                *persist.lock().unwrap() = Some(value.to_string());
                Ok(())
            });
        let mut settings = MockSettingsService::new();
        settings
            .expect_set()
            .withf(|key, value| key == ROLE_SETTING && value == "user")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == USERNAME_SETTING && value == "alice")
            .times(1)
            .returning(|_, _| Ok(()));
        settings
            .expect_set()
            .withf(|key, value| key == SESSION_ID_SETTING && *value == SESSION_ID.to_string())
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client_with_deps(mock_grpc, opaque, settings, secrets);

        let token = client
            .recover_account("alice", &recovery_key, NEW_PASSWORD, "device", false)
            .await
            .unwrap();

        assert_eq!(token, "a-token");
        let persisted = persisted_master_key.lock().unwrap().clone().unwrap();
        assert_eq!(*decode_master_key(&persisted).unwrap(), master_key);
        let sent = sent_master_key.lock().unwrap().clone().unwrap();
        assert_eq!(
            *unwrap_master_key(NEW_EXPORT_KEY, &String::from_utf8(sent).unwrap()).unwrap(),
            master_key
        );
    }

    #[tokio::test]
    async fn recover_account_rejects_a_malformed_recovery_key_without_contacting_the_server() {
        // No opaque/grpc expectations: neither may be called.
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets_without_session(true),
        );

        let err = client
            .recover_account("alice", "not a recovery key", NEW_PASSWORD, "device", false)
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidRecoveryKey);
    }

    #[tokio::test]
    async fn recover_account_reports_the_servers_rejection_as_an_invalid_recovery_key() {
        let mut opaque = MockOpaqueClient::new();
        opaque
            .expect_start_registration()
            .times(1)
            .returning(|_| Ok((fake_registration_state(), b"the-request".to_vec())));
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc
            .expect_start_recovery()
            .times(1)
            .returning(|_, _, _| Err(ErrorKind::Grpc(tonic::Status::unauthenticated("no")).into()));

        let client = client_with_deps(
            mock_grpc,
            opaque,
            MockSettingsService::new(),
            secrets_without_session(true),
        );

        let err = client
            .recover_account(
                "alice",
                &generate_recovery_key().unwrap(),
                NEW_PASSWORD,
                "device",
                false,
            )
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidRecoveryKey);
    }

    #[tokio::test]
    async fn recover_account_refuses_a_weak_new_password_before_anything_else() {
        // No mock expectations at all: nothing may be called.
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            MockSecretsService::new(),
        );

        let err = client
            .recover_account(
                "alice",
                &generate_recovery_key().unwrap(),
                "abc",
                "device",
                false,
            )
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::WeakPassword);
    }

    #[tokio::test]
    async fn recover_account_refuses_while_a_session_is_open() {
        let client = client_with_deps(
            MockFydeClient::new(),
            MockOpaqueClient::new(),
            MockSettingsService::new(),
            secrets_with_open_session(),
        );

        let err = client
            .recover_account(
                "alice",
                &generate_recovery_key().unwrap(),
                NEW_PASSWORD,
                "device",
                false,
            )
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::AlreadyLoggedIn);
    }
}
