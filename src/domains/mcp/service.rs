use std::sync::Arc;

use async_trait::async_trait;
use rand::Rng as _;
use tokio::sync::Mutex;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{
    DocumentPage, DocumentSearch, DocumentText, DocumentUpdate, FolderChange, Lifecycle, McpServer,
    Runner, RunningServer, Service, TRANSCRIPT_PAGE_CHARS, Tools, UploadInput,
};
use crate::domains::documents::{
    DEFAULT_SIMILAR_MIN_CONFIDENCE, FolderFilter, Metadata, SearchFilters, SearchQuery,
    Service as DocumentsService, SimilarDocument, Thumbnail, TrashedDocument, UploadRequest,
    UploadSource,
};
use crate::domains::folders::{
    CreateFolderRequest, Folder, FolderAppearance, FolderColor, FolderIcon,
    Service as FoldersService, UpdateFolderRequest,
};
use crate::domains::secrets::{
    MCP_SERVER_TOKEN_SECRET, SESSION_TOKEN_SECRET, SecretLocation, Service as SecretsService,
};
use crate::domains::settings::Service as SettingsService;
use crate::{ErrorContext as _, ErrorKind, Result};

/// The setting the local MCP server's port is kept under while it's
/// enabled: its presence is what "enabled" means.
const PORT_SETTING: &str = "mcp_server_port";

/// How many random bytes a token is made of (hex-encoded, twice as many
/// characters).
const TOKEN_BYTES: usize = 32;

/// The page `search_documents` returns when it's given no `limit`.
const DEFAULT_SEARCH_LIMIT: i64 = 20;

/// The largest page `search_documents` and `find_similar_documents` return:
/// an assistant reads every result.
const MAX_RESULTS: i64 = 100;

/// The page `find_similar_documents` returns when it's given no `limit`.
const DEFAULT_SIMILAR_LIMIT: i64 = 10;

/// The appearance `create_folder` gives a top-level folder created without
/// one, which a top-level folder can't do without.
const DEFAULT_TOP_LEVEL_APPEARANCE: FolderAppearance = FolderAppearance {
    color: FolderColor::Sand,
    icon: FolderIcon::Folder,
};

/// The default [`Service`] and [`Lifecycle`]: enables, disables and runs the
/// local MCP server through an injected [`Runner`], keeping its port in
/// `settings` and its token in `secrets`.
pub(super) struct McpClient {
    settings: Arc<dyn SettingsService>,
    secrets: Arc<dyn SecretsService>,
    runner: Arc<dyn Runner>,
    /// The server running, if it is. Locked across every change, so two
    /// calls never start or stop it at the same time.
    running: Mutex<Option<RunningServer>>,
}

impl McpClient {
    pub(super) fn new(
        settings: Arc<dyn SettingsService>,
        secrets: Arc<dyn SecretsService>,
        runner: Arc<dyn Runner>,
    ) -> Self {
        Self {
            settings,
            secrets,
            runner,
            running: Mutex::new(None),
        }
    }

    /// The port the server is enabled on, `None` if it isn't enabled.
    async fn enabled_port(&self) -> Result<Option<u16>> {
        let Some(port) = self
            .settings
            .get(PORT_SETTING)
            .await
            .context("failed to read the local MCP server's port")?
        else {
            return Ok(None);
        };
        port.parse()
            .map(Some)
            .with_context(|| format!("invalid local MCP server port {port:?}"))
    }

    async fn token(&self) -> Result<Option<Zeroizing<String>>> {
        Ok(self
            .secrets
            .get(MCP_SERVER_TOKEN_SECRET)
            .await
            .context("failed to read the local MCP server's token")?
            .map(Zeroizing::new))
    }

    /// The token the server was enabled with, or a new one, stored where
    /// the session's secrets are: the OS credential store whenever it's
    /// usable, else the local database, which a session open on a device
    /// without one means the user accepted.
    async fn token_or_new(&self) -> Result<Zeroizing<String>> {
        if let Some(token) = self.token().await? {
            return Ok(token);
        }
        let mut bytes = Zeroizing::new([0u8; TOKEN_BYTES]);
        rand::rng().fill_bytes(bytes.as_mut_slice());
        let token = Zeroizing::new(crate::tools::hex::encode(bytes.as_slice()));
        let location = if self.secrets.is_secure_storage_available().await {
            SecretLocation::SecureStorage
        } else {
            SecretLocation::Database
        };
        self.secrets
            .set(MCP_SERVER_TOKEN_SECRET, &token, location)
            .await
            .context("failed to store the local MCP server's token")?;
        Ok(token)
    }

    async fn require_session(&self) -> Result<()> {
        let token = self
            .secrets
            .get(SESSION_TOKEN_SECRET)
            .await
            .context("failed to check for an open session")?
            .map(Zeroizing::new);
        match token {
            Some(_) => Ok(()),
            None => Err(ErrorKind::NotSignedIn.into()),
        }
    }
}

#[async_trait]
impl Service for McpClient {
    async fn enable(&self, port: u16) -> Result<McpServer> {
        self.require_session()
            .await
            .context("refused to enable the local MCP server")?;
        let mut running = self.running.lock().await;
        let token = self.token_or_new().await?;
        if let Some(current) = running.as_ref()
            && (port == 0 || port == current.port())
        {
            let port = current.port();
            self.settings
                .set(PORT_SETTING, &port.to_string())
                .await
                .context("failed to save the local MCP server's port")?;
            return Ok(McpServer {
                port,
                token,
                running: true,
            });
        }

        let started = self
            .runner
            .start(port, token.clone())
            .await
            .context("failed to start the local MCP server")?;
        let port = started.port();
        // Only once it's listening, so a failure leaves it as it was.
        if let Err(err) = self.settings.set(PORT_SETTING, &port.to_string()).await {
            started.stop().await;
            return Err(err).context("failed to save the local MCP server's port");
        }
        if let Some(previous) = running.replace(started) {
            previous.stop().await;
        }
        tracing::info!("local MCP server listening on 127.0.0.1:{port}");
        Ok(McpServer {
            port,
            token,
            running: true,
        })
    }

    async fn disable(&self) -> Result<()> {
        let mut running = self.running.lock().await;
        if let Some(server) = running.take() {
            server.stop().await;
            tracing::info!("local MCP server stopped");
        }
        let forgot_port = self
            .settings
            .delete(PORT_SETTING)
            .await
            .context("failed to forget the local MCP server's port");
        let forgot_token = self
            .secrets
            .delete(MCP_SERVER_TOKEN_SECRET)
            .await
            .context("failed to forget the local MCP server's token");
        forgot_port.and(forgot_token)
    }

    async fn status(&self) -> Result<Option<McpServer>> {
        let running = self.running.lock().await;
        let Some(port) = self.enabled_port().await? else {
            return Ok(None);
        };
        let Some(token) = self.token().await? else {
            tracing::warn!(
                "the local MCP server is enabled but has no token: reporting it disabled"
            );
            return Ok(None);
        };
        Ok(Some(McpServer {
            port,
            token,
            running: running.is_some(),
        }))
    }
}

#[async_trait]
impl Lifecycle for McpClient {
    async fn resume(&self) {
        let mut running = self.running.lock().await;
        if running.is_some() {
            return;
        }
        let enabled = match (self.enabled_port().await, self.token().await) {
            (Ok(Some(port)), Ok(Some(token))) => (port, token),
            (Ok(None), _) | (_, Ok(None)) => return,
            (Err(err), _) | (_, Err(err)) => {
                tracing::warn!("failed to read whether the local MCP server is enabled: {err}");
                return;
            }
        };
        let (port, token) = enabled;
        match self.runner.start(port, token).await {
            Ok(server) => {
                tracing::info!("local MCP server listening on 127.0.0.1:{}", server.port());
                *running = Some(server);
            }
            Err(err) => tracing::warn!("failed to start the local MCP server again: {err}"),
        }
    }

    async fn shutdown(&self) {
        if let Some(server) = self.running.lock().await.take() {
            server.stop().await;
            tracing::info!("local MCP server stopped");
        }
    }
}

/// The default [`Tools`]: the local MCP server's tools over the documents
/// and folders services, applying the defaults and bounds an assistant's
/// calls get.
pub(super) struct VaultTools {
    documents: Arc<dyn DocumentsService>,
    folders: Arc<dyn FoldersService>,
}

impl VaultTools {
    pub(super) fn new(
        documents: Arc<dyn DocumentsService>,
        folders: Arc<dyn FoldersService>,
    ) -> Self {
        Self { documents, folders }
    }

    async fn metadata(&self, id: Uuid) -> Result<Metadata> {
        let document = self
            .documents
            .get(id)
            .await
            .with_context(|| format!("failed to read document {id}"))?
            .ok_or(ErrorKind::DocumentNotFound(id))?;
        Ok(document.metadata().clone())
    }
}

/// `limit`, or `default` without one, at most [`MAX_RESULTS`]. A
/// non-positive one is left for the documents service to refuse.
fn page_limit(limit: Option<i64>, default: i64) -> i64 {
    limit.unwrap_or(default).min(MAX_RESULTS)
}

/// The page of `transcript` starting at its `offset`th character (see
/// [`DocumentText`]).
fn transcript_page(metadata: Metadata, transcript: &str, offset: usize) -> DocumentText {
    let total_chars = transcript.chars().count();
    let text: String = transcript
        .chars()
        .skip(offset)
        .take(TRANSCRIPT_PAGE_CHARS)
        .collect();
    let end = offset.saturating_add(TRANSCRIPT_PAGE_CHARS);
    DocumentText {
        metadata,
        text,
        offset,
        total_chars,
        next_offset: (end < total_chars).then_some(end),
    }
}

#[async_trait]
impl Tools for VaultTools {
    async fn search(&self, search: DocumentSearch) -> Result<DocumentPage> {
        let folder = match (search.folder_id, search.unfiled_only) {
            (None, false) => None,
            (Some(id), false) => Some(FolderFilter::Within(id)),
            (None, true) => Some(FolderFilter::Unfiled),
            (Some(_), true) => {
                return Err(ErrorKind::InvalidMcpToolArguments(
                    "pass a folder or ask for unfiled documents only, not both".into(),
                )
                .into());
            }
        };
        let query = SearchQuery {
            text: search.text,
            filters: SearchFilters {
                folder,
                types: search.types,
                content_types: Vec::new(),
                created_from: search.created_from,
                created_until: search.created_until,
            },
            order: search.order,
            offset: search.offset.unwrap_or(0),
            limit: page_limit(search.limit, DEFAULT_SEARCH_LIMIT),
        };
        let (offset, limit) = (query.offset, query.limit);
        let documents = self
            .documents
            .search(query)
            .await
            .context("failed to search documents")?;
        // Only a short page is sure to be the last.
        let next_offset =
            (documents.len() as i64 >= limit).then(|| offset + documents.len() as i64);
        Ok(DocumentPage {
            documents,
            next_offset,
        })
    }

    async fn read(&self, id: Uuid, offset: Option<usize>) -> Result<DocumentText> {
        let mut metadata = self.metadata(id).await?;
        let transcript = std::mem::take(&mut metadata.transcript);
        Ok(transcript_page(metadata, &transcript, offset.unwrap_or(0)))
    }

    async fn thumbnail(&self, id: Uuid) -> Result<Option<Thumbnail>> {
        // A thumbnail not drawn yet is `None` too: tell them apart.
        self.metadata(id).await?;
        self.documents
            .thumbnail(id)
            .await
            .with_context(|| format!("failed to read document {id}'s thumbnail"))
    }

    async fn similar(
        &self,
        id: Uuid,
        min_confidence: Option<f32>,
        limit: Option<i64>,
    ) -> Result<Vec<SimilarDocument>> {
        self.documents
            .similar(
                id,
                min_confidence.unwrap_or(DEFAULT_SIMILAR_MIN_CONFIDENCE),
                page_limit(limit, DEFAULT_SIMILAR_LIMIT),
            )
            .await
            .with_context(|| format!("failed to find documents similar to {id}"))
    }

    async fn folders(&self) -> Result<Vec<Folder>> {
        self.folders.list().await.context("failed to list folders")
    }

    async fn upload(&self, input: UploadInput) -> Result<Uuid> {
        let source = match (input.path, input.file_name, input.content) {
            (Some(path), None, None) => UploadSource::Path(path),
            (None, Some(name), Some(content)) => UploadSource::Raw { name, content },
            _ => {
                return Err(ErrorKind::InvalidMcpToolArguments(
                    "pass either a file's path, or its file name and content".into(),
                )
                .into());
            }
        };
        self.documents
            .upload(UploadRequest {
                source,
                name: input.name,
                folder_id: input.folder_id,
                within_folder_id: None,
                attributes: Default::default(),
                issued_on: None,
            })
            .await
            .context("failed to upload the document")
    }

    async fn update_document(&self, update: DocumentUpdate) -> Result<()> {
        let mut metadata = self.metadata(update.id).await?;
        if let Some(name) = update.name {
            metadata.name = name;
        }
        if let Some(r#type) = update.r#type {
            metadata.r#type = Some(r#type);
        }
        self.documents
            .update_metadata(metadata)
            .await
            .with_context(|| format!("failed to update document {}", update.id))
    }

    async fn move_document(&self, id: Uuid, folder_id: Option<Uuid>) -> Result<()> {
        self.documents
            .move_document(id, folder_id)
            .await
            .with_context(|| format!("failed to move document {id}"))
    }

    async fn move_to_bin(&self, id: Uuid) -> Result<u16> {
        self.documents
            .trash(id)
            .await
            .with_context(|| format!("failed to put document {id} in the bin"))?;
        self.documents
            .bin_retention()
            .await
            .context("failed to read how long documents stay in the bin")
    }

    async fn bin(&self) -> Result<Vec<TrashedDocument>> {
        self.documents
            .list_bin()
            .await
            .context("failed to list the bin")
    }

    async fn restore_from_bin(&self, id: Uuid) -> Result<()> {
        self.documents
            .restore(id)
            .await
            .with_context(|| format!("failed to restore document {id} from the bin"))
    }

    async fn create_folder(&self, folder: FolderChange) -> Result<Folder> {
        let Some(name) = folder.name else {
            return Err(
                ErrorKind::InvalidMcpToolArguments("a new folder needs a name".into()).into(),
            );
        };
        // A top-level folder can't do without one. A subfolder shows its
        // top-level folder's: one given is passed along for the folders
        // service to refuse.
        let appearance = match (folder.parent_id, folder.color, folder.icon) {
            (Some(_), None, None) => None,
            (_, color, icon) => Some(FolderAppearance {
                color: color.unwrap_or(DEFAULT_TOP_LEVEL_APPEARANCE.color),
                icon: icon.unwrap_or(DEFAULT_TOP_LEVEL_APPEARANCE.icon),
            }),
        };
        self.folders
            .create(CreateFolderRequest {
                parent_id: folder.parent_id,
                name,
                appearance,
            })
            .await
            .context("failed to create the folder")
    }

    async fn update_folder(&self, folder: FolderChange) -> Result<()> {
        let id = folder.id;
        let appearance = match (folder.color, folder.icon) {
            (None, None) => None,
            (Some(color), Some(icon)) => Some(FolderAppearance { color, icon }),
            // The half not given is the folder's current one.
            (color, icon) => {
                let current = self
                    .folders()
                    .await?
                    .into_iter()
                    .find(|candidate| candidate.id == id)
                    .ok_or(ErrorKind::FolderNotFound(id))?
                    .appearance
                    .unwrap_or(DEFAULT_TOP_LEVEL_APPEARANCE);
                Some(FolderAppearance {
                    color: color.unwrap_or(current.color),
                    icon: icon.unwrap_or(current.icon),
                })
            }
        };
        self.folders
            .update(UpdateFolderRequest {
                id,
                name: folder.name,
                appearance,
            })
            .await
            .with_context(|| format!("failed to update folder {id}"))
    }

    async fn move_folder(&self, id: Uuid, parent_id: Option<Uuid>) -> Result<()> {
        self.folders
            .move_folder(id, parent_id)
            .await
            .with_context(|| format!("failed to move folder {id}"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use mockall::predicate::eq;
    use tokio_util::sync::CancellationToken;

    use super::super::{FakeMcpServer, MockRunner};
    use super::*;
    use crate::ErrorCode;
    use crate::domains::documents::{
        DocumentType, FakeDocument, FakeMetadata, MockService as MockDocuments, SearchOrder,
    };
    use crate::domains::folders::{FakeFolder, MockService as MockFolders};
    use crate::domains::secrets::MockService as MockSecrets;
    use crate::domains::settings::MockService as MockSettings;

    /// A server "listening" on `port`, and the token its stop cancels.
    fn running_on(port: u16) -> (RunningServer, CancellationToken) {
        let stop = CancellationToken::new();
        (RunningServer::new(port, stop.clone(), None), stop)
    }

    fn signed_in(secrets: &mut MockSecrets) {
        secrets
            .expect_get()
            .with(eq(SESSION_TOKEN_SECRET))
            .returning(|_| Ok(Some("a-session".into())));
    }

    fn with_token(secrets: &mut MockSecrets, token: &'static str) {
        secrets
            .expect_get()
            .with(eq(MCP_SERVER_TOKEN_SECRET))
            .returning(move |_| Ok(Some(token.into())));
    }

    fn client(settings: MockSettings, secrets: MockSecrets, runner: MockRunner) -> McpClient {
        McpClient::new(Arc::new(settings), Arc::new(secrets), Arc::new(runner))
    }

    #[tokio::test]
    async fn enable_refuses_without_a_session() {
        let mut secrets = MockSecrets::new();
        secrets
            .expect_get()
            .with(eq(SESSION_TOKEN_SECRET))
            .return_once(|_| Ok(None));
        let mcp = client(MockSettings::new(), secrets, MockRunner::new());

        let err = mcp.enable(4000).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::NotSignedIn);
    }

    #[tokio::test]
    async fn enable_issues_a_token_starts_the_server_and_saves_its_port() {
        let stored = Arc::new(StdMutex::new(None::<(String, SecretLocation)>));
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        secrets
            .expect_get()
            .with(eq(MCP_SERVER_TOKEN_SECRET))
            .return_once(|_| Ok(None));
        secrets
            .expect_is_secure_storage_available()
            .return_once(|| true);
        let capture = stored.clone();
        secrets
            .expect_set()
            .withf(|key, _, _| key == MCP_SERVER_TOKEN_SECRET)
            .times(1)
            .returning(move |_, value, location| {
                *capture.lock().unwrap() = Some((value.to_string(), location));
                Ok(())
            });
        let started_with = Arc::new(StdMutex::new(None::<String>));
        let capture = started_with.clone();
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .withf(|port, _| *port == 4000)
            .times(1)
            .returning(move |port, token| {
                *capture.lock().unwrap() = Some(token.to_string());
                Ok(running_on(port).0)
            });
        let mut settings = MockSettings::new();
        settings
            .expect_set()
            .with(eq(PORT_SETTING), eq("4000"))
            .times(1)
            .returning(|_, _| Ok(()));
        let mcp = client(settings, secrets, runner);

        let server = mcp.enable(4000).await.unwrap();

        let (token, location) = stored.lock().unwrap().clone().unwrap();
        assert_eq!(token.len(), 2 * TOKEN_BYTES);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(location, SecretLocation::SecureStorage);
        assert_eq!(
            started_with.lock().unwrap().as_deref(),
            Some(token.as_str())
        );
        assert_eq!(server.token(), token);
        assert_eq!(server.port(), 4000);
        assert_eq!(server.url(), "http://127.0.0.1:4000/mcp");
        assert!(server.running());
    }

    #[tokio::test]
    async fn enable_keeps_the_token_in_the_database_without_a_credential_store() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        secrets
            .expect_get()
            .with(eq(MCP_SERVER_TOKEN_SECRET))
            .return_once(|_| Ok(None));
        secrets
            .expect_is_secure_storage_available()
            .return_once(|| false);
        secrets
            .expect_set()
            .withf(|key, _, location| {
                key == MCP_SERVER_TOKEN_SECRET && *location == SecretLocation::Database
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .times(1)
            .returning(|port, _| Ok(running_on(port).0));
        let mut settings = MockSettings::new();
        settings.expect_set().times(1).returning(|_, _| Ok(()));
        let mcp = client(settings, secrets, runner);

        mcp.enable(4000).await.unwrap();
    }

    #[tokio::test]
    async fn enable_keeps_the_token_it_was_enabled_with() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .withf(|_, token| token.as_str() == "the-token")
            .times(1)
            .returning(|port, _| Ok(running_on(port).0));
        let mut settings = MockSettings::new();
        settings.expect_set().times(1).returning(|_, _| Ok(()));
        let mcp = client(settings, secrets, runner);

        assert_eq!(mcp.enable(4000).await.unwrap().token(), "the-token");
    }

    #[tokio::test]
    async fn enable_saves_the_port_picked_for_port_zero() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .with(eq(0), mockall::predicate::always())
            .times(1)
            .returning(|_, _| Ok(running_on(51234).0));
        let mut settings = MockSettings::new();
        settings
            .expect_set()
            .with(eq(PORT_SETTING), eq("51234"))
            .times(1)
            .returning(|_, _| Ok(()));
        let mcp = client(settings, secrets, runner);

        assert_eq!(mcp.enable(0).await.unwrap().port(), 51234);
    }

    #[tokio::test]
    async fn enable_leaves_a_server_running_on_the_same_port_as_it_is() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        let (server, stop) = running_on(4000);
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .times(1)
            .return_once(move |_, _| Ok(server));
        let mut settings = MockSettings::new();
        settings
            .expect_set()
            .with(eq(PORT_SETTING), eq("4000"))
            .times(2)
            .returning(|_, _| Ok(()));
        let mcp = client(settings, secrets, runner);
        mcp.enable(4000).await.unwrap();

        let again = mcp.enable(4000).await.unwrap();

        assert_eq!(again.port(), 4000);
        assert!(!stop.is_cancelled());
    }

    #[tokio::test]
    async fn enable_on_another_port_stops_the_previous_server_once_the_new_one_listens() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        let (first, first_stop) = running_on(4000);
        let (second, second_stop) = running_on(4001);
        let mut runner = MockRunner::new();
        let mut sequence = mockall::Sequence::new();
        runner
            .expect_start()
            .with(eq(4000), mockall::predicate::always())
            .times(1)
            .in_sequence(&mut sequence)
            .return_once(move |_, _| Ok(first));
        let stopped_before_start = first_stop.clone();
        runner
            .expect_start()
            .with(eq(4001), mockall::predicate::always())
            .times(1)
            .in_sequence(&mut sequence)
            .return_once(move |_, _| {
                assert!(!stopped_before_start.is_cancelled());
                Ok(second)
            });
        let mut settings = MockSettings::new();
        settings.expect_set().times(2).returning(|_, _| Ok(()));
        let mcp = client(settings, secrets, runner);
        mcp.enable(4000).await.unwrap();

        assert_eq!(mcp.enable(4001).await.unwrap().port(), 4001);

        assert!(first_stop.is_cancelled());
        assert!(!second_stop.is_cancelled());
    }

    #[tokio::test]
    async fn enable_failing_to_listen_saves_nothing_and_keeps_the_running_server() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        let (first, first_stop) = running_on(4000);
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .with(eq(4000), mockall::predicate::always())
            .times(1)
            .return_once(move |_, _| Ok(first));
        runner
            .expect_start()
            .with(eq(4001), mockall::predicate::always())
            .times(1)
            .return_once(|port, _| {
                Err(ErrorKind::McpServerPortUnavailable {
                    port,
                    source: std::io::ErrorKind::AddrInUse.into(),
                }
                .into())
            });
        let mut settings = MockSettings::new();
        settings
            .expect_set()
            .with(eq(PORT_SETTING), eq("4000"))
            .times(1)
            .returning(|_, _| Ok(()));
        let mcp = client(settings, secrets, runner);
        mcp.enable(4000).await.unwrap();

        let err = mcp.enable(4001).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::McpServerPortUnavailable);
        assert!(err.has_context());
        assert!(!first_stop.is_cancelled());
    }

    #[tokio::test]
    async fn enable_stops_the_new_server_when_its_port_cant_be_saved() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        let (server, stop) = running_on(4000);
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .times(1)
            .return_once(move |_, _| Ok(server));
        let mut settings = MockSettings::new();
        settings
            .expect_set()
            .times(1)
            .returning(|_, _| Err(ErrorKind::InvalidResponse("disk full".into()).into()));
        let mcp = client(settings, secrets, runner);

        assert!(mcp.enable(4000).await.is_err());

        assert!(stop.is_cancelled());
    }

    #[tokio::test]
    async fn disable_stops_the_server_and_forgets_its_port_and_token() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        secrets
            .expect_delete()
            .with(eq(MCP_SERVER_TOKEN_SECRET))
            .times(1)
            .returning(|_| Ok(()));
        let (server, stop) = running_on(4000);
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .times(1)
            .return_once(move |_, _| Ok(server));
        let mut settings = MockSettings::new();
        settings.expect_set().times(1).returning(|_, _| Ok(()));
        settings
            .expect_delete()
            .with(eq(PORT_SETTING))
            .times(1)
            .returning(|_| Ok(()));
        let mcp = client(settings, secrets, runner);
        mcp.enable(4000).await.unwrap();

        mcp.disable().await.unwrap();

        assert!(stop.is_cancelled());
    }

    #[tokio::test]
    async fn disable_forgets_the_token_even_if_the_port_cant_be() {
        let mut secrets = MockSecrets::new();
        secrets
            .expect_delete()
            .with(eq(MCP_SERVER_TOKEN_SECRET))
            .times(1)
            .returning(|_| Ok(()));
        let mut settings = MockSettings::new();
        settings
            .expect_delete()
            .times(1)
            .returning(|_| Err(ErrorKind::InvalidResponse("locked".into()).into()));
        let mcp = client(settings, secrets, MockRunner::new());

        assert!(mcp.disable().await.unwrap_err().has_context());
    }

    #[tokio::test]
    async fn status_is_none_when_not_enabled() {
        let mut settings = MockSettings::new();
        settings
            .expect_get()
            .with(eq(PORT_SETTING))
            .return_once(|_| Ok(None));
        let mcp = client(settings, MockSecrets::new(), MockRunner::new());

        assert_eq!(mcp.status().await.unwrap(), None);
    }

    #[tokio::test]
    async fn status_reports_an_enabled_server_not_running() {
        let mut settings = MockSettings::new();
        settings
            .expect_get()
            .with(eq(PORT_SETTING))
            .return_once(|_| Ok(Some("4000".into())));
        let mut secrets = MockSecrets::new();
        with_token(&mut secrets, "the-token");
        let mcp = client(settings, secrets, MockRunner::new());

        let status = mcp.status().await.unwrap();

        assert_eq!(
            status,
            Some(
                FakeMcpServer::new()
                    .with_port(4000)
                    .with_token("the-token")
                    .with_running(false)
                    .build()
            )
        );
    }

    #[test]
    fn a_server_never_shows_its_token_in_debug() {
        let server = FakeMcpServer::new().with_token("0123abcd").build();

        assert!(!format!("{server:?}").contains("0123abcd"));
    }

    #[tokio::test]
    async fn status_reports_a_running_server() {
        let mut secrets = MockSecrets::new();
        signed_in(&mut secrets);
        with_token(&mut secrets, "the-token");
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .times(1)
            .returning(|port, _| Ok(running_on(port).0));
        let mut settings = MockSettings::new();
        settings.expect_set().times(1).returning(|_, _| Ok(()));
        settings
            .expect_get()
            .with(eq(PORT_SETTING))
            .return_once(|_| Ok(Some("4000".into())));
        let mcp = client(settings, secrets, runner);
        mcp.enable(4000).await.unwrap();

        assert!(mcp.status().await.unwrap().unwrap().running());
    }

    #[tokio::test]
    async fn status_reports_disabled_without_a_token() {
        let mut settings = MockSettings::new();
        settings
            .expect_get()
            .return_once(|_| Ok(Some("4000".into())));
        let mut secrets = MockSecrets::new();
        secrets
            .expect_get()
            .with(eq(MCP_SERVER_TOKEN_SECRET))
            .return_once(|_| Ok(None));
        let mcp = client(settings, secrets, MockRunner::new());

        assert_eq!(mcp.status().await.unwrap(), None);
    }

    #[tokio::test]
    async fn resume_starts_an_enabled_server_with_its_token() {
        let mut settings = MockSettings::new();
        settings
            .expect_get()
            .with(eq(PORT_SETTING))
            .return_once(|_| Ok(Some("4000".into())));
        let mut secrets = MockSecrets::new();
        with_token(&mut secrets, "the-token");
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .withf(|port, token| *port == 4000 && token.as_str() == "the-token")
            .times(1)
            .returning(|port, _| Ok(running_on(port).0));
        let mcp = client(settings, secrets, runner);

        mcp.resume().await;

        assert!(mcp.running.lock().await.is_some());
    }

    #[tokio::test]
    async fn resume_starts_nothing_when_not_enabled() {
        let mut settings = MockSettings::new();
        settings.expect_get().return_once(|_| Ok(None));
        let mut secrets = MockSecrets::new();
        with_token(&mut secrets, "the-token");
        let mcp = client(settings, secrets, MockRunner::new());

        mcp.resume().await;

        assert!(mcp.running.lock().await.is_none());
    }

    #[tokio::test]
    async fn resume_never_fails_when_the_port_is_taken() {
        let mut settings = MockSettings::new();
        settings
            .expect_get()
            .return_once(|_| Ok(Some("4000".into())));
        let mut secrets = MockSecrets::new();
        with_token(&mut secrets, "the-token");
        let mut runner = MockRunner::new();
        runner.expect_start().times(1).returning(|port, _| {
            Err(ErrorKind::McpServerPortUnavailable {
                port,
                source: std::io::ErrorKind::AddrInUse.into(),
            }
            .into())
        });
        let mcp = client(settings, secrets, runner);

        mcp.resume().await;

        assert!(mcp.running.lock().await.is_none());
    }

    #[tokio::test]
    async fn shutdown_stops_the_server_without_disabling_it() {
        let mut settings = MockSettings::new();
        settings
            .expect_get()
            .return_once(|_| Ok(Some("4000".into())));
        let mut secrets = MockSecrets::new();
        with_token(&mut secrets, "the-token");
        let (server, stop) = running_on(4000);
        let mut runner = MockRunner::new();
        runner
            .expect_start()
            .times(1)
            .return_once(move |_, _| Ok(server));
        let mcp = client(settings, secrets, runner);
        mcp.resume().await;

        mcp.shutdown().await;

        assert!(stop.is_cancelled());
        assert!(mcp.running.lock().await.is_none());
    }

    fn tools(documents: MockDocuments, folders: MockFolders) -> VaultTools {
        VaultTools::new(Arc::new(documents), Arc::new(folders))
    }

    fn search(limit: Option<i64>) -> DocumentSearch {
        DocumentSearch {
            text: "invoice".into(),
            types: vec![DocumentType::Invoice],
            order: SearchOrder::Newest,
            limit,
            ..DocumentSearch::default()
        }
    }

    #[tokio::test]
    async fn search_defaults_its_page() {
        let found = vec![FakeMetadata::new().build()];
        let returned = found.clone();
        let mut documents = MockDocuments::new();
        documents
            .expect_search()
            .with(eq(SearchQuery {
                text: "invoice".into(),
                filters: SearchFilters {
                    types: vec![DocumentType::Invoice],
                    ..SearchFilters::default()
                },
                order: SearchOrder::Newest,
                offset: 0,
                limit: DEFAULT_SEARCH_LIMIT,
            }))
            .times(1)
            .return_once(move |_| Ok(returned));
        let tools = tools(documents, MockFolders::new());

        let page = tools.search(search(None)).await.unwrap();

        assert_eq!(page.documents, found);
        assert_eq!(page.next_offset, None);
    }

    #[tokio::test]
    async fn search_points_past_a_full_page() {
        let mut documents = MockDocuments::new();
        documents.expect_search().times(1).return_once(|_| {
            Ok(vec![
                FakeMetadata::new().build(),
                FakeMetadata::new().build(),
            ])
        });
        let tools = tools(documents, MockFolders::new());

        let page = tools
            .search(DocumentSearch {
                offset: Some(10),
                limit: Some(2),
                ..DocumentSearch::default()
            })
            .await
            .unwrap();

        assert_eq!(page.next_offset, Some(12));
    }

    #[tokio::test]
    async fn search_caps_its_page() {
        let mut documents = MockDocuments::new();
        documents
            .expect_search()
            .withf(|query| query.limit == MAX_RESULTS)
            .times(1)
            .return_once(|_| Ok(Vec::new()));
        let tools = tools(documents, MockFolders::new());

        tools.search(search(Some(10_000))).await.unwrap();
    }

    #[tokio::test]
    async fn search_filters_by_folder_or_unfiled() {
        let folder_id = Uuid::now_v7();
        let mut documents = MockDocuments::new();
        documents
            .expect_search()
            .withf(move |query| query.filters.folder == Some(FolderFilter::Within(folder_id)))
            .times(1)
            .return_once(|_| Ok(Vec::new()));
        documents
            .expect_search()
            .withf(|query| query.filters.folder == Some(FolderFilter::Unfiled))
            .times(1)
            .return_once(|_| Ok(Vec::new()));
        let tools = tools(documents, MockFolders::new());

        tools
            .search(DocumentSearch {
                folder_id: Some(folder_id),
                ..DocumentSearch::default()
            })
            .await
            .unwrap();
        tools
            .search(DocumentSearch {
                unfiled_only: true,
                ..DocumentSearch::default()
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn search_refuses_both_a_folder_and_unfiled_only() {
        let tools = tools(MockDocuments::new(), MockFolders::new());

        let err = tools
            .search(DocumentSearch {
                folder_id: Some(Uuid::now_v7()),
                unfiled_only: true,
                ..DocumentSearch::default()
            })
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidMcpToolArguments);
    }

    #[test]
    fn transcript_page_returns_one_page_and_where_the_next_starts() {
        let transcript = "é".repeat(TRANSCRIPT_PAGE_CHARS + 5);
        let metadata = FakeMetadata::new().with_transcript("").build();

        let first = transcript_page(metadata.clone(), &transcript, 0);
        let last = transcript_page(metadata, &transcript, TRANSCRIPT_PAGE_CHARS);

        assert_eq!(first.text.chars().count(), TRANSCRIPT_PAGE_CHARS);
        assert_eq!(first.total_chars, TRANSCRIPT_PAGE_CHARS + 5);
        assert_eq!(first.next_offset, Some(TRANSCRIPT_PAGE_CHARS));
        assert_eq!(last.text, "é".repeat(5));
        assert_eq!(last.next_offset, None);
    }

    #[test]
    fn transcript_page_past_the_end_is_empty() {
        let page = transcript_page(FakeMetadata::new().build(), "short", usize::MAX);

        assert_eq!(page.text, "");
        assert_eq!(page.next_offset, None);
    }

    #[tokio::test]
    async fn read_moves_the_transcript_out_of_the_metadata() {
        let document = FakeDocument::new()
            .with_metadata(FakeMetadata::new().with_transcript("the text").build())
            .build();
        let id = document.id();
        let mut documents = MockDocuments::new();
        documents
            .expect_get()
            .with(eq(id))
            .times(1)
            .return_once(move |_| Ok(Some(document)));
        let tools = tools(documents, MockFolders::new());

        let read = tools.read(id, None).await.unwrap();

        assert_eq!(read.text, "the text");
        assert_eq!(read.metadata.transcript, "");
        assert_eq!(read.offset, 0);
    }

    #[tokio::test]
    async fn read_fails_for_a_document_not_synced_here() {
        let mut documents = MockDocuments::new();
        documents.expect_get().times(1).return_once(|_| Ok(None));
        let tools = tools(documents, MockFolders::new());

        let err = tools.read(Uuid::now_v7(), None).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::DocumentNotFound);
    }

    #[tokio::test]
    async fn thumbnail_fails_for_a_document_not_synced_here() {
        let mut documents = MockDocuments::new();
        documents.expect_get().times(1).return_once(|_| Ok(None));
        let tools = tools(documents, MockFolders::new());

        let err = tools.thumbnail(Uuid::now_v7()).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::DocumentNotFound);
    }

    #[tokio::test]
    async fn thumbnail_is_none_for_one_not_drawn_yet() {
        let document = FakeDocument::new().build();
        let id = document.id();
        let mut documents = MockDocuments::new();
        documents
            .expect_get()
            .times(1)
            .return_once(move |_| Ok(Some(document)));
        documents
            .expect_thumbnail()
            .with(eq(id))
            .times(1)
            .return_once(|_| Ok(None));
        let tools = tools(documents, MockFolders::new());

        assert_eq!(tools.thumbnail(id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn similar_defaults_its_confidence_and_page() {
        let id = Uuid::now_v7();
        let mut documents = MockDocuments::new();
        documents
            .expect_similar()
            .with(
                eq(id),
                eq(DEFAULT_SIMILAR_MIN_CONFIDENCE),
                eq(DEFAULT_SIMILAR_LIMIT),
            )
            .times(1)
            .return_once(|_, _, _| Ok(Vec::new()));
        let tools = tools(documents, MockFolders::new());

        tools.similar(id, None, None).await.unwrap();
    }

    fn upload(path: Option<&str>, file_name: Option<&str>, content: Option<&[u8]>) -> UploadInput {
        UploadInput {
            path: path.map(Into::into),
            file_name: file_name.map(Into::into),
            content: content.map(<[u8]>::to_vec),
            name: Some("Tax notice".into()),
            folder_id: None,
        }
    }

    #[tokio::test]
    async fn upload_reads_a_path() {
        let id = Uuid::now_v7();
        let mut documents = MockDocuments::new();
        documents
            .expect_upload()
            .with(eq(UploadRequest {
                source: UploadSource::Path("/tmp/notice.pdf".into()),
                name: Some("Tax notice".into()),
                folder_id: None,
                within_folder_id: None,
                attributes: Default::default(),
                issued_on: None,
            }))
            .times(1)
            .return_once(move |_| Ok(id));
        let tools = tools(documents, MockFolders::new());

        assert_eq!(
            tools
                .upload(upload(Some("/tmp/notice.pdf"), None, None))
                .await
                .unwrap(),
            id
        );
    }

    #[tokio::test]
    async fn upload_sends_content() {
        let mut documents = MockDocuments::new();
        documents
            .expect_upload()
            .withf(|request| {
                request.source
                    == UploadSource::Raw {
                        name: "notice.pdf".into(),
                        content: b"%PDF".to_vec(),
                    }
            })
            .times(1)
            .return_once(|_| Ok(Uuid::now_v7()));
        let tools = tools(documents, MockFolders::new());

        tools
            .upload(upload(None, Some("notice.pdf"), Some(b"%PDF")))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn upload_refuses_both_or_neither_source() {
        let tools = tools(MockDocuments::new(), MockFolders::new());

        for input in [
            upload(None, None, None),
            upload(None, Some("notice.pdf"), None),
            upload(None, None, Some(b"%PDF")),
            upload(Some("/tmp/notice.pdf"), Some("notice.pdf"), Some(b"%PDF")),
        ] {
            let err = tools.upload(input).await.unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidMcpToolArguments);
        }
    }

    #[tokio::test]
    async fn update_document_changes_only_what_it_is_given() {
        let metadata = FakeMetadata::new()
            .with_name("scan")
            .with_type(DocumentType::Other)
            .build();
        let document = FakeDocument::new().with_metadata(metadata.clone()).build();
        let id = document.id();
        let mut documents = MockDocuments::new();
        documents
            .expect_get()
            .times(1)
            .return_once(move |_| Ok(Some(document)));
        let expected = Metadata {
            r#type: Some(DocumentType::TaxNotice),
            ..metadata
        };
        documents
            .expect_update_metadata()
            .with(eq(expected))
            .times(1)
            .return_once(|_| Ok(()));
        let tools = tools(documents, MockFolders::new());

        tools
            .update_document(DocumentUpdate {
                id,
                name: None,
                r#type: Some(DocumentType::TaxNotice),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_folder_gives_a_top_level_folder_a_default_appearance() {
        let folder = FakeFolder::new().build();
        let created = folder.clone();
        let mut folders = MockFolders::new();
        folders
            .expect_create()
            .with(eq(CreateFolderRequest {
                parent_id: None,
                name: "Taxes".into(),
                appearance: Some(DEFAULT_TOP_LEVEL_APPEARANCE),
            }))
            .times(1)
            .return_once(move |_| Ok(created));
        let tools = tools(MockDocuments::new(), folders);

        assert_eq!(
            tools
                .create_folder(FolderChange {
                    name: Some("Taxes".into()),
                    ..FolderChange::default()
                })
                .await
                .unwrap(),
            folder
        );
    }

    #[tokio::test]
    async fn create_folder_gives_a_subfolder_no_appearance_of_its_own() {
        let parent = Uuid::now_v7();
        let mut folders = MockFolders::new();
        folders
            .expect_create()
            .with(eq(CreateFolderRequest {
                parent_id: Some(parent),
                name: "2026".into(),
                appearance: None,
            }))
            .times(1)
            .return_once(move |_| Ok(FakeFolder::new().with_parent(parent).build()));
        let tools = tools(MockDocuments::new(), folders);

        tools
            .create_folder(FolderChange {
                parent_id: Some(parent),
                name: Some("2026".into()),
                ..FolderChange::default()
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_folder_completes_half_an_appearance() {
        let mut folders = MockFolders::new();
        folders
            .expect_create()
            .withf(|request| {
                request.appearance
                    == Some(FolderAppearance {
                        color: FolderColor::Teal,
                        icon: DEFAULT_TOP_LEVEL_APPEARANCE.icon,
                    })
            })
            .times(1)
            .return_once(|_| Ok(FakeFolder::new().build()));
        let tools = tools(MockDocuments::new(), folders);

        tools
            .create_folder(FolderChange {
                name: Some("Taxes".into()),
                color: Some(FolderColor::Teal),
                ..FolderChange::default()
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_folder_refuses_no_name() {
        let tools = tools(MockDocuments::new(), MockFolders::new());

        let err = tools
            .create_folder(FolderChange::default())
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidMcpToolArguments);
    }

    #[tokio::test]
    async fn update_folder_keeps_the_half_of_its_appearance_not_given() {
        let folder = FakeFolder::new()
            .with_appearance(Some(FolderAppearance {
                color: FolderColor::Rose,
                icon: FolderIcon::Heart,
            }))
            .build();
        let id = folder.id;
        let mut folders = MockFolders::new();
        folders
            .expect_list()
            .times(1)
            .return_once(move || Ok(vec![folder]));
        folders
            .expect_update()
            .with(eq(UpdateFolderRequest {
                id,
                name: None,
                appearance: Some(FolderAppearance {
                    color: FolderColor::Rose,
                    icon: FolderIcon::Wallet,
                }),
            }))
            .times(1)
            .return_once(|_| Ok(()));
        let tools = tools(MockDocuments::new(), folders);

        tools
            .update_folder(FolderChange {
                id,
                icon: Some(FolderIcon::Wallet),
                ..FolderChange::default()
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_folder_renames_without_reading_the_folders() {
        let id = Uuid::now_v7();
        let mut folders = MockFolders::new();
        folders
            .expect_update()
            .with(eq(UpdateFolderRequest {
                id,
                name: Some("Bills".into()),
                appearance: None,
            }))
            .times(1)
            .return_once(|_| Ok(()));
        let tools = tools(MockDocuments::new(), folders);

        tools
            .update_folder(FolderChange {
                id,
                name: Some("Bills".into()),
                ..FolderChange::default()
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn update_folder_fails_for_a_folder_not_synced_here() {
        let mut folders = MockFolders::new();
        folders
            .expect_list()
            .times(1)
            .return_once(|| Ok(Vec::new()));
        let tools = tools(MockDocuments::new(), folders);

        let err = tools
            .update_folder(FolderChange {
                id: Uuid::now_v7(),
                color: Some(FolderColor::Blue),
                ..FolderChange::default()
            })
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::FolderNotFound);
    }

    #[tokio::test]
    async fn move_to_bin_trashes_the_document_and_says_for_how_long_it_stays() {
        let id = Uuid::now_v7();
        let mut documents = MockDocuments::new();
        documents
            .expect_trash()
            .with(eq(id))
            .times(1)
            .return_once(|_| Ok(()));
        documents
            .expect_bin_retention()
            .times(1)
            .return_once(|| Ok(7));
        // Never deletes for good.
        documents.expect_delete_permanently().never();
        documents.expect_empty_bin().never();
        let tools = tools(documents, MockFolders::new());

        assert_eq!(tools.move_to_bin(id).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn move_to_bin_fails_with_context_when_trashing_fails() {
        let mut documents = MockDocuments::new();
        documents
            .expect_trash()
            .times(1)
            .return_once(|_| Err(ErrorKind::InvalidChangelogEvent("refused".into()).into()));
        let tools = tools(documents, MockFolders::new());

        let err = tools.move_to_bin(Uuid::now_v7()).await.unwrap_err();

        assert!(err.has_context(), "missing context: {err}");
    }

    #[tokio::test]
    async fn bin_lists_the_documents_in_it() {
        let trashed = vec![crate::domains::documents::FakeTrashedDocument::new().build()];
        let returned = trashed.clone();
        let mut documents = MockDocuments::new();
        documents
            .expect_list_bin()
            .times(1)
            .return_once(move || Ok(returned));
        let tools = tools(documents, MockFolders::new());

        assert_eq!(tools.bin().await.unwrap(), trashed);
    }

    #[tokio::test]
    async fn restore_from_bin_restores_the_document() {
        let id = Uuid::now_v7();
        let mut documents = MockDocuments::new();
        documents
            .expect_restore()
            .with(eq(id))
            .times(1)
            .return_once(|_| Ok(()));
        let tools = tools(documents, MockFolders::new());

        tools.restore_from_bin(id).await.unwrap();
    }
}
