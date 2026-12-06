//! The local MCP server: lets an AI assistant running on this device (an MCP
//! client such as Claude Desktop) search, read, organize and upload the
//! user's documents through the [Model Context
//! Protocol](https://modelcontextprotocol.io), over Streamable HTTP.
//!
//! **Exposure.** It only ever listens on `127.0.0.1`, at
//! `http://127.0.0.1:<port>/mcp`. Every request must carry the bearer token
//! [`Service::enable`] generated (`Authorization: Bearer <token>`, compared
//! in constant time), else it's answered 401. A `Host` other than
//! `127.0.0.1:<port>`/`localhost:<port>` (DNS rebinding) and any `Origin`
//! header (a web page: MCP clients send none) are answered 403. What it
//! serves is decrypted plaintext, so the token is a secret
//! (`secrets::MCP_SERVER_TOKEN_SECRET`, in `secrets::ALL_SECRETS`), never a setting,
//! and only the port is kept in `settings`.
//!
//! **Lifecycle.** Enabling needs an open session (`NotSignedIn`).
//! Enabled, it's started again by `Client::init` (see [`Lifecycle::resume`]),
//! which never fails over it: a port taken meanwhile only leaves it enabled
//! but not running ([`McpServer::running`]). [`Service::disable`] stops it and
//! forgets its port and token, so enabling it again issues a new token.
//! Logout (and a session the server rejects) stops it through
//! [`Lifecycle::shutdown`], before wiping the secrets and database its
//! token and port live in. Dropping the `Client` stops it too.
//!
//! **Tools** (`tools.rs`, through [`Tools`]): `search_documents`,
//! `read_document` (its transcript, by pages of [`TRANSCRIPT_PAGE_CHARS`]),
//! `get_document_thumbnail`, `find_similar_documents`, `list_folders`,
//! `upload_document` (a local PDF's path, or its base64 content),
//! `update_document` (name, type), `move_document`, `create_folder`,
//! `update_folder` and `move_folder`. Nothing deletes: deleting stays in the
//! application. Writes are published like the application's (changelog
//! events), so they show up once synced back. Tool calls are logged by name
//! only, never with their arguments or results.

mod http_server;
mod models;
mod service;
mod tools;

use std::sync::Arc;

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use uuid::Uuid;
use zeroize::Zeroizing;

#[cfg(any(test, feature = "testing"))]
pub use models::FakeMcpServer;
pub use models::McpServer;
pub(crate) use models::{
    DocumentPage, DocumentSearch, DocumentText, DocumentUpdate, FolderChange, RunningServer,
    UploadInput,
};
#[cfg(test)]
pub(crate) use models::{FakeDocumentPage, FakeDocumentText};

use crate::Result;
use crate::domains::documents::{
    Service as DocumentsService, SimilarDocument, Thumbnail, TrashedDocument,
};
use crate::domains::folders::{Folder, Service as FoldersService};
use crate::domains::secrets::Service as SecretsService;
use crate::domains::settings::Service as SettingsService;

/// The port [`Service::enable`] is meant to be called with when the user
/// didn't pick one.
pub const DEFAULT_MCP_SERVER_PORT: u16 = 40052;

/// How many characters of a document's transcript the `read_document` tool
/// returns at a time.
pub(crate) const TRANSCRIPT_PAGE_CHARS: usize = 20_000;

/// Turns the local MCP server on and off. See the module docs.
#[cfg_attr(test, automock)]
#[async_trait]
pub trait Service: Send + Sync {
    /// Enables the local MCP server on `127.0.0.1:port` (`0` for any free
    /// port, kept for the next launches once picked) and starts it, then
    /// returns how to reach it. Keeps the token it was already enabled
    /// with, if it was, and moves it to `port` if it was running on another
    /// one (the new port is listened on before the old one is let go, so a
    /// failure leaves it as it was). Fails with
    /// [`crate::ErrorCode::NotSignedIn`] without a session open on this
    /// device, and with [`crate::ErrorCode::McpServerPortUnavailable`] if
    /// `port` can't be listened on (another program holds it, say).
    async fn enable(&self, port: u16) -> Result<McpServer>;

    /// Stops the local MCP server, if it's running, and disables it: it no
    /// longer starts with the `Client`, and its token is forgotten. A no-op
    /// if it isn't enabled.
    async fn disable(&self) -> Result<()>;

    /// How to reach the local MCP server, and whether it's running, or
    /// `None` if it isn't enabled.
    async fn status(&self) -> Result<Option<McpServer>>;
}

/// The local MCP server's lifecycle as the rest of the SDK drives it.
#[cfg_attr(test, automock)]
#[async_trait]
pub(crate) trait Lifecycle: Send + Sync {
    /// Starts the local MCP server if it's enabled, for `Client::init`.
    /// Never fails: a failure to start is only logged, and leaves it
    /// enabled but not running.
    async fn resume(&self);

    /// Stops the local MCP server, if it's running, without disabling it,
    /// for logout (whose wipe disables it). Waits, briefly, for it to stop
    /// serving.
    async fn shutdown(&self);
}

/// Serves the local MCP server's tools over HTTP (`http_server.rs`).
#[cfg_attr(test, automock)]
#[async_trait]
pub(crate) trait Runner: Send + Sync {
    /// Starts listening on `127.0.0.1:port` (`0` for any free port),
    /// answering only requests carrying `token`, and returns the running
    /// server, which serves until it's stopped or dropped. Fails with
    /// [`crate::ErrorCode::McpServerPortUnavailable`] if `port` can't be
    /// listened on.
    async fn start(&self, port: u16, token: Zeroizing<String>) -> Result<RunningServer>;
}

/// What the local MCP server's tools do, in domain terms: `tools.rs` only
/// translates MCP calls to these and their results back.
#[cfg_attr(test, automock)]
#[async_trait]
pub(crate) trait Tools: Send + Sync {
    /// The metadata of the documents matching `search`, a page at a time
    /// (see [`DocumentSearch`]).
    async fn search(&self, search: DocumentSearch) -> Result<DocumentPage>;

    /// The document `id`'s metadata and the page of its transcript
    /// starting at the `offset`th character (see [`DocumentText`]). Fails
    /// with [`crate::ErrorCode::DocumentNotFound`] for one not synced here.
    async fn read(&self, id: Uuid, offset: Option<usize>) -> Result<DocumentText>;

    /// The document `id`'s first page as a PNG, `None` if it isn't drawn
    /// yet. Fails with [`crate::ErrorCode::DocumentNotFound`] for one not
    /// synced here.
    async fn thumbnail(&self, id: Uuid) -> Result<Option<Thumbnail>>;

    /// The documents close in meaning to the document `id`, most similar
    /// first.
    async fn similar(
        &self,
        id: Uuid,
        min_confidence: Option<f32>,
        limit: Option<i64>,
    ) -> Result<Vec<SimilarDocument>>;

    /// Every folder synced here.
    async fn folders(&self) -> Result<Vec<Folder>>;

    /// Uploads a document (see [`UploadInput`]) and returns its id.
    async fn upload(&self, input: UploadInput) -> Result<Uuid>;

    /// Renames and/or retypes a document (see [`DocumentUpdate`]).
    async fn update_document(&self, update: DocumentUpdate) -> Result<()>;

    /// Moves the document `id` into `folder_id` (`None` for the root).
    async fn move_document(&self, id: Uuid, folder_id: Option<Uuid>) -> Result<()>;

    /// Creates a folder (see [`FolderChange`], whose `id` is ignored).
    async fn create_folder(&self, folder: FolderChange) -> Result<Folder>;

    /// Renames and/or recolours a folder (see [`FolderChange`], whose
    /// `parent_id` is ignored).
    async fn update_folder(&self, folder: FolderChange) -> Result<()>;

    /// Moves the folder `id` under `parent_id` (`None` for the top level).
    async fn move_folder(&self, id: Uuid, parent_id: Option<Uuid>) -> Result<()>;

    /// Puts the document `id` in the bin, returning how many days it can
    /// be restored for. Never deletes for good.
    async fn move_to_bin(&self, id: Uuid) -> Result<u16>;

    /// The documents in the bin synced here, most recently trashed first.
    async fn bin(&self) -> Result<Vec<TrashedDocument>>;

    /// Takes the document `id` out of the bin, back where it was.
    async fn restore_from_bin(&self, id: Uuid) -> Result<()>;
}

/// The local MCP server's service, both as callers see it ([`Service`]) and
/// as `Client::init` and logout drive it ([`Lifecycle`]).
pub(crate) struct Mcp {
    pub(crate) service: Arc<dyn Service>,
    pub(crate) lifecycle: Arc<dyn Lifecycle>,
}

/// Initializes the local MCP server's service: its port is kept in
/// `settings` and its token in `secrets`, and its tools read and write
/// through `documents` and `folders`. Nothing is started until
/// [`Lifecycle::resume`] or [`Service::enable`].
pub(crate) fn init(
    settings: Arc<dyn SettingsService>,
    secrets: Arc<dyn SecretsService>,
    documents: Arc<dyn DocumentsService>,
    folders: Arc<dyn FoldersService>,
) -> Mcp {
    let tools = Arc::new(service::VaultTools::new(documents, folders));
    let runner = Arc::new(http_server::HttpRunner::new(tools));
    let client = Arc::new(service::McpClient::new(settings, secrets, runner));
    Mcp {
        service: client.clone(),
        lifecycle: client,
    }
}
