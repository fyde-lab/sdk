use std::sync::Arc;

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use tonic::transport::Channel;

use crate::domains::sessions::{Service as SessionsService, SessionsClient};
use uuid::Uuid;

use crate::{ErrorContext as _, ErrorKind, Result};

use super::{OpenSession, Role};

/// Generated protobuf/gRPC bindings for the `users` service, compiled by
/// `build.rs` from `users/v1/users.proto` in the `buf.build/fyde-lab/api`
/// BSR module (sourced from `../server/protos`).
mod proto {
    tonic::include_proto!("users.v1");
}

/// Generated bindings for `account_deletion/v1/account_deletion.proto`.
mod deletion_proto {
    tonic::include_proto!("account_deletion.v1");
}

use deletion_proto::{
    FinishDeleteAccountRequest, StartDeleteAccountRequest,
    account_deletion_service_client::AccountDeletionServiceClient as GeneratedDeletionClient,
};

use proto::{
    DeleteRecoveryKeyRequest, FinishChangePasswordRequest, FinishLoginRequest,
    FinishRecoveryRequest, FinishRegistrationRequest, GetRecoveryKeyStatusRequest,
    ListSessionsRequest, LogoutRequest, RevokeSessionRequest, SessionInfo, SetRecoveryKeyRequest,
    StartChangePasswordRequest, StartLoginRequest, StartRecoveryRequest, StartRegistrationRequest,
    finish_login_response, users_service_client::UsersServiceClient as GeneratedUsersClient,
};

/// Converts a listed `SessionInfo` into an [`OpenSession`], not flagged as
/// current: deciding which one is, is `service.rs`'s job.
fn to_open_session(session: SessionInfo) -> OpenSession {
    OpenSession {
        id: session.id,
        device_name: session.device_name,
        created_at: session.created_at,
        is_current: false,
    }
}

/// Converts the raw `role` field of a `FinishRegistrationResponse`/
/// `FinishLoginResponse` into [`Role`]. Defaults to [`Role::User`] for
/// `ROLE_UNSPECIFIED` or any value this client doesn't recognize (e.g. an
/// older client talking to a server that added a new role), rather than
/// failing the call over a field that's informational only.
fn to_role(value: i32) -> Role {
    match proto::Role::try_from(value) {
        Ok(proto::Role::Admin) => Role::Admin,
        Ok(proto::Role::User) | Ok(proto::Role::Unspecified) | Err(_) => Role::User,
    }
}

/// Parses the `session_id` a response opening a session names it by. Empty
/// (a server too old to send one) or malformed is an invalid response.
fn parse_session_id(session_id: &str) -> Result<Uuid> {
    Uuid::parse_str(session_id).map_err(|err| {
        ErrorKind::InvalidResponse(format!("invalid session id {session_id:?}: {err}")).into()
    })
}

/// What the server's `FinishLogin` answered, once the credentials checked
/// out. Its `Debug` output never shows the session token or the wrapped
/// master key.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum FinishedLogin {
    /// A session was opened. `encrypted_master_key` is the account's master
    /// key, still encrypted client-side under a key derived from the OPAQUE
    /// export key (see [`super::crypto::unwrap_master_key`]).
    Succeeded {
        session_token: String,
        /// The id of the session just opened.
        session_id: Uuid,
        encrypted_master_key: Vec<u8>,
        role: Role,
    },
    /// The account is at its plan's session limit: no session was opened.
    SessionLimitReached {
        max_sessions: u32,
        sessions: Vec<OpenSession>,
    },
}

impl std::fmt::Debug for FinishedLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FinishedLogin::Succeeded {
                session_id, role, ..
            } => f
                .debug_struct("Succeeded")
                .field("session_token", &"[redacted]")
                .field("session_id", session_id)
                .field("encrypted_master_key", &"[redacted]")
                .field("role", role)
                .finish(),
            FinishedLogin::SessionLimitReached {
                max_sessions,
                sessions,
            } => f
                .debug_struct("SessionLimitReached")
                .field("max_sessions", max_sessions)
                .field("sessions", sessions)
                .finish(),
        }
    }
}

/// A gRPC transport for talking to the fyde server's users service. Knows
/// nothing about OPAQUE or users semantics beyond the raw proto types —
/// every method here just carries opaque protocol bytes back and forth;
/// [`super::crypto`] is what actually drives the OPAQUE exchange. Abstracted
/// as a trait so callers can be tested against [`MockFydeClient`] instead of
/// a live server.
#[cfg_attr(test, automock)]
#[async_trait]
pub(super) trait FydeClient: Send + Sync {
    /// First step of registration: forwards a serialized OPAQUE
    /// `RegistrationRequest` for `username` and returns the server's
    /// serialized `RegistrationResponse`.
    async fn start_registration(&self, username: &str, opaque_request: &[u8]) -> Result<Vec<u8>>;

    /// Second and final step of registration: sends the serialized OPAQUE
    /// `RegistrationUpload` for `username`, the master key encrypted
    /// client-side under a key derived from the OPAQUE export key, and the
    /// account's preferred interface language, and opens a session for
    /// `device_name`, returning its session token and id alongside the
    /// newly created account's role.
    async fn finish_registration(
        &self,
        username: &str,
        opaque_upload: &[u8],
        device_name: &str,
        encrypted_master_key: &[u8],
        language: &str,
    ) -> Result<(String, Uuid, Role)>;

    /// First step of logging in: forwards a serialized OPAQUE
    /// `CredentialRequest` for `username` and returns the server's
    /// serialized `CredentialResponse` alongside the `login_id`
    /// correlating this call with the matching `finish_login` call.
    async fn start_login(&self, username: &str, opaque_request: &[u8])
    -> Result<(String, Vec<u8>)>;

    /// Second and final step of logging in: sends the serialized OPAQUE
    /// `CredentialFinalization` for the exchange identified by `login_id`
    /// and opens a session for `device_name` — closing
    /// `replace_session_id` in its place, if given — unless the account is
    /// at its plan's session limit (see [`FinishedLogin`]).
    async fn finish_login<'a>(
        &self,
        login_id: &str,
        opaque_upload: &[u8],
        device_name: &str,
        replace_session_id: Option<&'a str>,
    ) -> Result<FinishedLogin>;

    /// Closes the session currently authenticating outgoing calls (see
    /// [`crate::domains::sessions::Service::authenticated_request`]).
    async fn logout(&self) -> Result<()>;

    /// Lists every session open on the account behind the currently
    /// authenticated session, oldest first, alongside that session's own id.
    async fn list_sessions(&self) -> Result<(Vec<OpenSession>, String)>;

    /// Closes `session_id`, one of the sessions of the account behind the
    /// currently authenticated session.
    async fn revoke_session(&self, session_id: &str) -> Result<()>;

    /// First step of changing the password of the account behind the
    /// currently authenticated session: forwards a serialized OPAQUE
    /// `RegistrationRequest` derived from the new password and returns the
    /// server's serialized `RegistrationResponse`. The account to change is
    /// derived server-side from the session, not a username field.
    async fn start_change_password(&self, opaque_request: &[u8]) -> Result<Vec<u8>>;

    /// Second and final step of changing password: sends the serialized
    /// OPAQUE `RegistrationUpload` derived from the new password, plus the
    /// master key re-encrypted client-side under a key derived from the new
    /// password's export key, replacing the account's previous
    /// registration record and encrypted master key.
    async fn finish_change_password(
        &self,
        opaque_upload: &[u8],
        encrypted_master_key: &[u8],
    ) -> Result<()>;

    /// Sets up the recovery key of the account behind the currently
    /// authenticated session, replacing its previous one: sends the auth key
    /// derived from it and the master key encrypted under it.
    async fn set_recovery_key(
        &self,
        recovery_auth_key: &[u8],
        recovery_encrypted_master_key: &[u8],
    ) -> Result<()>;

    /// Deletes the recovery key of the account behind the currently
    /// authenticated session, if any.
    async fn delete_recovery_key(&self) -> Result<()>;

    /// Returns when the recovery key of the account behind the currently
    /// authenticated session was set up, in Unix seconds, or `None` if it
    /// has none.
    async fn get_recovery_key_status(&self) -> Result<Option<i64>>;

    /// First step of recovering `username`'s account: sends the auth key
    /// derived from its recovery key and a serialized OPAQUE
    /// `RegistrationRequest` derived from the new password, and returns the
    /// server's serialized `RegistrationResponse` alongside the master key
    /// encrypted under the recovery key.
    async fn start_recovery(
        &self,
        username: &str,
        recovery_auth_key: &[u8],
        opaque_request: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>)>;

    /// Second and final step of recovering `username`'s account: sends the
    /// serialized OPAQUE `RegistrationUpload` derived from the new password
    /// and the master key re-encrypted under its export key, and opens a
    /// session for `device_name`, returning its token, its id and the
    /// account's role.
    async fn finish_recovery(
        &self,
        username: &str,
        recovery_auth_key: &[u8],
        opaque_upload: &[u8],
        encrypted_master_key: &[u8],
        device_name: &str,
    ) -> Result<(String, Uuid, Role)>;

    /// First step of deleting the account behind the currently
    /// authenticated session: forwards a serialized OPAQUE
    /// `CredentialRequest` derived from its password, and returns the
    /// deletion's id and the server's serialized `CredentialResponse`.
    async fn start_delete_account(&self, opaque_request: &[u8]) -> Result<(String, Vec<u8>)>;

    /// Second and final step: sends the serialized OPAQUE
    /// `CredentialFinalization` proving the password for `deletion_id`, and
    /// the server deletes the account and everything it holds. The raw
    /// gRPC outcome: what a refusal means is `service.rs`'s call.
    async fn finish_delete_account(&self, deletion_id: &str, opaque_upload: &[u8]) -> Result<()>;
}

/// The production [`FydeClient`] implementation, backed by a tonic
/// [`Channel`] shared with every other domain's gRPC client (see
/// [`crate::Client::init`]), so they all reuse the same underlying
/// connection instead of each opening one of their own. The channel is
/// typically opened lazily (via `Endpoint::connect_lazy`), so the SDK can be
/// used offline for anything that doesn't reach this client; a call that
/// does need the server surfaces a connection failure as
/// [`crate::ErrorCode::ServerUnreachable`]. Cloning a [`Channel`] is cheap — it's
/// just a handle to the same underlying connection — so a fresh generated
/// client is created per call. Every call, including `logout` itself, is
/// authenticated by attaching the session token currently persisted in
/// the secrets store (if any) as a bearer `authorization` header (see
/// [`crate::domains::sessions::Service::authenticated_request`]) — harmless
/// for the registration, login and recovery steps, which the server doesn't
/// require one for. Only the calls made from a session (change password,
/// sessions and recovery key management) check their outcome for a session
/// the server rejected (see
/// [`crate::domains::sessions::Service::check_response`]): the
/// registration/login/recovery steps run without a session, and `logout` is
/// already ending it.
pub(super) struct GrpcClient {
    channel: Channel,
    sessions: Arc<SessionsClient>,
}

impl GrpcClient {
    /// Creates a client for the users service using the shared `channel`
    /// connection to the fyde server, authenticating every call via
    /// `sessions`.
    pub fn new(channel: Channel, sessions: Arc<SessionsClient>) -> Self {
        Self { channel, sessions }
    }

    /// Returns a generated client wrapping the shared connection.
    fn client(&self) -> GeneratedUsersClient<Channel> {
        GeneratedUsersClient::new(self.channel.clone())
    }

    /// Returns a generated `account_deletion.v1` client on the same
    /// connection.
    fn deletion_client(&self) -> GeneratedDeletionClient<Channel> {
        GeneratedDeletionClient::new(self.channel.clone())
    }
}

#[async_trait]
impl FydeClient for GrpcClient {
    async fn start_registration(&self, username: &str, opaque_request: &[u8]) -> Result<Vec<u8>> {
        let request = self
            .sessions
            .authenticated_request(StartRegistrationRequest {
                username: username.to_string(),
                opaque_request: opaque_request.to_vec(),
            })
            .await
            .context("failed to authenticate the StartRegistration request")?;

        let response = self
            .client()
            .start_registration(request)
            .await
            .context("failed to start registration")?
            .into_inner();

        Ok(response.opaque_response)
    }

    async fn finish_registration(
        &self,
        username: &str,
        opaque_upload: &[u8],
        device_name: &str,
        encrypted_master_key: &[u8],
        language: &str,
    ) -> Result<(String, Uuid, Role)> {
        let request = self
            .sessions
            .authenticated_request(FinishRegistrationRequest {
                username: username.to_string(),
                opaque_upload: opaque_upload.to_vec(),
                device_name: device_name.to_string(),
                encrypted_master_key: encrypted_master_key.to_vec(),
                language: language.to_string(),
            })
            .await
            .context("failed to authenticate the FinishRegistration request")?;

        let response = self
            .client()
            .finish_registration(request)
            .await
            .context("failed to finish registration")?
            .into_inner();
        let session_id = parse_session_id(&response.session_id)
            .context("FinishRegistration named an invalid session")?;

        Ok((response.session_token, session_id, to_role(response.role)))
    }

    async fn start_login(
        &self,
        username: &str,
        opaque_request: &[u8],
    ) -> Result<(String, Vec<u8>)> {
        let request = self
            .sessions
            .authenticated_request(StartLoginRequest {
                username: username.to_string(),
                opaque_request: opaque_request.to_vec(),
            })
            .await
            .context("failed to authenticate the StartLogin request")?;

        let response = self
            .client()
            .start_login(request)
            .await
            .context("failed to start login")?
            .into_inner();

        Ok((response.login_id, response.opaque_response))
    }

    async fn finish_login<'a>(
        &self,
        login_id: &str,
        opaque_upload: &[u8],
        device_name: &str,
        replace_session_id: Option<&'a str>,
    ) -> Result<FinishedLogin> {
        let request = self
            .sessions
            .authenticated_request(FinishLoginRequest {
                login_id: login_id.to_string(),
                opaque_upload: opaque_upload.to_vec(),
                device_name: device_name.to_string(),
                replace_session_id: replace_session_id.unwrap_or_default().to_string(),
                // Always a regular session: an app device counts toward the
                // plan's session limit.
                admin_session: false,
            })
            .await
            .context("failed to authenticate the FinishLogin request")?;

        let response = self
            .client()
            .finish_login(request)
            .await
            .context("failed to finish login")?
            .into_inner();

        match response.result {
            Some(finish_login_response::Result::Succeeded(succeeded)) => {
                Ok(FinishedLogin::Succeeded {
                    session_id: parse_session_id(&succeeded.session_id)
                        .context("FinishLogin named an invalid session")?,
                    session_token: succeeded.session_token,
                    encrypted_master_key: succeeded.encrypted_master_key,
                    role: to_role(succeeded.role),
                })
            }
            Some(finish_login_response::Result::SessionLimitReached(reached)) => {
                Ok(FinishedLogin::SessionLimitReached {
                    max_sessions: reached.max_sessions,
                    sessions: reached.sessions.into_iter().map(to_open_session).collect(),
                })
            }
            None => Err(crate::ErrorKind::InvalidResponse(
                "finish login response had no result".to_string(),
            ))
            .context("failed to finish login"),
        }
    }

    async fn logout(&self) -> Result<()> {
        let request = self
            .sessions
            .authenticated_request(LogoutRequest {})
            .await
            .context("failed to authenticate the Logout request")?;

        self.client()
            .logout(request)
            .await
            .context("failed to log out")?;

        Ok(())
    }

    async fn list_sessions(&self) -> Result<(Vec<OpenSession>, String)> {
        let request = self
            .sessions
            .authenticated_request(ListSessionsRequest {})
            .await
            .context("failed to authenticate the ListSessions request")?;

        let response = self
            .sessions
            .check_response(self.client().list_sessions(request).await)
            .await
            .context("failed to list sessions")?
            .into_inner();

        Ok((
            response.sessions.into_iter().map(to_open_session).collect(),
            response.current_session_id,
        ))
    }

    async fn revoke_session(&self, session_id: &str) -> Result<()> {
        let request = self
            .sessions
            .authenticated_request(RevokeSessionRequest {
                session_id: session_id.to_string(),
            })
            .await
            .context("failed to authenticate the RevokeSession request")?;

        self.sessions
            .check_response(self.client().revoke_session(request).await)
            .await
            .with_context(|| format!("failed to revoke session {session_id}"))?;

        Ok(())
    }

    async fn start_change_password(&self, opaque_request: &[u8]) -> Result<Vec<u8>> {
        let request = self
            .sessions
            .authenticated_request(StartChangePasswordRequest {
                opaque_request: opaque_request.to_vec(),
            })
            .await
            .context("failed to authenticate the StartChangePassword request")?;

        let response = self
            .sessions
            .check_response(self.client().start_change_password(request).await)
            .await
            .context("failed to start change password")?
            .into_inner();

        Ok(response.opaque_response)
    }

    async fn finish_change_password(
        &self,
        opaque_upload: &[u8],
        encrypted_master_key: &[u8],
    ) -> Result<()> {
        let request = self
            .sessions
            .authenticated_request(FinishChangePasswordRequest {
                opaque_upload: opaque_upload.to_vec(),
                encrypted_master_key: encrypted_master_key.to_vec(),
            })
            .await
            .context("failed to authenticate the FinishChangePassword request")?;

        self.sessions
            .check_response(self.client().finish_change_password(request).await)
            .await
            .context("failed to finish change password")?;

        Ok(())
    }

    async fn set_recovery_key(
        &self,
        recovery_auth_key: &[u8],
        recovery_encrypted_master_key: &[u8],
    ) -> Result<()> {
        let request = self
            .sessions
            .authenticated_request(SetRecoveryKeyRequest {
                recovery_auth_key: recovery_auth_key.to_vec(),
                recovery_encrypted_master_key: recovery_encrypted_master_key.to_vec(),
            })
            .await
            .context("failed to authenticate the SetRecoveryKey request")?;

        self.sessions
            .check_response(self.client().set_recovery_key(request).await)
            .await
            .context("failed to set recovery key")?;

        Ok(())
    }

    async fn delete_recovery_key(&self) -> Result<()> {
        let request = self
            .sessions
            .authenticated_request(DeleteRecoveryKeyRequest {})
            .await
            .context("failed to authenticate the DeleteRecoveryKey request")?;

        self.sessions
            .check_response(self.client().delete_recovery_key(request).await)
            .await
            .context("failed to delete recovery key")?;

        Ok(())
    }

    async fn get_recovery_key_status(&self) -> Result<Option<i64>> {
        let request = self
            .sessions
            .authenticated_request(GetRecoveryKeyStatusRequest {})
            .await
            .context("failed to authenticate the GetRecoveryKeyStatus request")?;

        let response = self
            .sessions
            .check_response(self.client().get_recovery_key_status(request).await)
            .await
            .context("failed to get recovery key status")?
            .into_inner();

        Ok(response.configured.then_some(response.created_at))
    }

    async fn start_recovery(
        &self,
        username: &str,
        recovery_auth_key: &[u8],
        opaque_request: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let request = self
            .sessions
            .authenticated_request(StartRecoveryRequest {
                username: username.to_string(),
                recovery_auth_key: recovery_auth_key.to_vec(),
                opaque_request: opaque_request.to_vec(),
            })
            .await
            .context("failed to authenticate the StartRecovery request")?;

        let response = self
            .client()
            .start_recovery(request)
            .await
            .context("failed to start recovery")?
            .into_inner();

        Ok((
            response.opaque_response,
            response.recovery_encrypted_master_key,
        ))
    }

    async fn finish_recovery(
        &self,
        username: &str,
        recovery_auth_key: &[u8],
        opaque_upload: &[u8],
        encrypted_master_key: &[u8],
        device_name: &str,
    ) -> Result<(String, Uuid, Role)> {
        let request = self
            .sessions
            .authenticated_request(FinishRecoveryRequest {
                username: username.to_string(),
                recovery_auth_key: recovery_auth_key.to_vec(),
                opaque_upload: opaque_upload.to_vec(),
                encrypted_master_key: encrypted_master_key.to_vec(),
                device_name: device_name.to_string(),
            })
            .await
            .context("failed to authenticate the FinishRecovery request")?;

        let response = self
            .client()
            .finish_recovery(request)
            .await
            .context("failed to finish recovery")?
            .into_inner();
        let session_id = parse_session_id(&response.session_id)
            .context("FinishRecovery named an invalid session")?;

        Ok((response.session_token, session_id, to_role(response.role)))
    }

    async fn start_delete_account(&self, opaque_request: &[u8]) -> Result<(String, Vec<u8>)> {
        let request = self
            .sessions
            .authenticated_request(StartDeleteAccountRequest {
                opaque_request: opaque_request.to_vec(),
            })
            .await
            .context("failed to authenticate the StartDeleteAccount request")?;

        let response = self
            .sessions
            .check_response(self.deletion_client().start_delete_account(request).await)
            .await
            .context("failed to start deleting the account")?
            .into_inner();

        Ok((response.deletion_id, response.opaque_response))
    }

    async fn finish_delete_account(&self, deletion_id: &str, opaque_upload: &[u8]) -> Result<()> {
        let request = self
            .sessions
            .authenticated_request(FinishDeleteAccountRequest {
                deletion_id: deletion_id.to_string(),
                opaque_upload: opaque_upload.to_vec(),
            })
            .await
            .context("failed to authenticate the FinishDeleteAccount request")?;

        self.sessions
            .check_response(self.deletion_client().finish_delete_account(request).await)
            .await
            .context("failed to delete the account")?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tonic::transport::Endpoint;

    use super::*;
    use crate::domains::secrets::MockService as MockSecretsService;

    #[tokio::test]
    async fn new_does_not_connect_to_the_server() {
        // A syntactically valid but unreachable address, connected lazily:
        // if `client()` dialed eagerly at construction, this would fail
        // here rather than on first use below.
        let mut secrets = MockSecretsService::new();
        secrets.expect_get().returning(|_| Ok(None));
        let sessions = Arc::new(SessionsClient::new(Arc::new(secrets)));
        let channel = Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let grpc = GrpcClient::new(channel, sessions);

        let err = grpc.start_login("alice", b"the-request").await.unwrap_err();

        assert!(err.has_context());
    }

    #[test]
    fn parse_session_id_reads_a_canonical_uuid() {
        let id = Uuid::now_v7();

        assert_eq!(parse_session_id(&id.to_string()).unwrap(), id);
    }

    /// A server too old to name the session sends it empty.
    #[test]
    fn parse_session_id_rejects_an_empty_or_malformed_id() {
        for session_id in ["", "not-a-uuid"] {
            let err = parse_session_id(session_id).unwrap_err();

            assert_eq!(err.code(), crate::ErrorCode::InvalidServerResponse);
        }
    }

    #[test]
    fn login_outcomes_never_show_the_session_token_or_master_key_in_debug_output() {
        let finished = format!(
            "{:?}",
            FinishedLogin::Succeeded {
                session_token: "secret-token".to_string(),
                session_id: Uuid::now_v7(),
                encrypted_master_key: b"secret-key".to_vec(),
                role: Role::User,
            }
        );
        let outcome = format!(
            "{:?}",
            crate::domains::users::LoginOutcome::LoggedIn {
                session_token: "secret-token".to_string(),
            }
        );

        for debug in [finished, outcome] {
            assert!(!debug.contains("secret"), "{debug}");
        }
    }
}
