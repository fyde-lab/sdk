use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::domains::documents::{DocumentType, Metadata, SearchOrder};
use crate::domains::folders::{FolderColor, FolderIcon};

/// How to reach the local MCP server, from
/// [`super::Service::enable`]/[`super::Service::status`].
#[derive(Clone, PartialEq, Eq)]
pub struct McpServer {
    pub(super) port: u16,
    pub(super) token: Zeroizing<String>,
    pub(super) running: bool,
}

impl McpServer {
    /// The URL MCP clients connect to: `http://127.0.0.1:<port>/mcp`.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    /// The loopback port it listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The bearer token every request must carry, as `Authorization: Bearer
    /// <token>`: 64 hex characters. A secret: whoever holds it can read and
    /// change the vault while the server runs, so show it only to the user
    /// setting up their MCP client.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Whether it's serving right now. `false` once enabled only when
    /// `Client::init` couldn't start it again (its port taken meanwhile):
    /// [`super::Service::enable`] it again, on another port if need be.
    pub fn running(&self) -> bool {
        self.running
    }
}

impl std::fmt::Debug for McpServer {
    // Never the token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("port", &self.port)
            .field("token", &"<redacted>")
            .field("running", &self.running)
            .finish()
    }
}

/// How long [`RunningServer::stop`] waits for the server to finish serving
/// before aborting it.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// A local MCP server serving, from [`super::Runner::start`]. Dropping it
/// stops it too, without waiting.
pub(crate) struct RunningServer {
    port: u16,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl RunningServer {
    /// The server listening on `port`, run by `task` (if any: none in
    /// tests), until `stop` is cancelled.
    pub(crate) fn new(port: u16, stop: CancellationToken, task: Option<JoinHandle<()>>) -> Self {
        Self { port, stop, task }
    }

    /// The port it actually listens on (the free one picked for port `0`).
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Stops it, waiting up to [`STOP_TIMEOUT`] for it to stop serving (its
    /// port is free once this returns), then aborting it.
    pub(crate) async fn stop(mut self) {
        self.stop.cancel();
        if let Some(mut task) = self.task.take()
            && tokio::time::timeout(STOP_TIMEOUT, &mut task).await.is_err()
        {
            tracing::warn!("the local MCP server didn't stop in {STOP_TIMEOUT:?}, aborting it");
            task.abort();
        }
    }
}

impl std::fmt::Debug for RunningServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningServer")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// A `search_documents` call: [`crate::domains::documents::SearchQuery`]'s
/// fields, the folder filter split in two (at most one of them set) and the
/// page's bounds defaulting when left out.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DocumentSearch {
    pub(crate) text: String,
    /// Only the documents in this folder and below it.
    pub(crate) folder_id: Option<Uuid>,
    /// Only the documents at the root, in À classer.
    pub(crate) unfiled_only: bool,
    pub(crate) types: Vec<DocumentType>,
    pub(crate) created_from: Option<i64>,
    pub(crate) created_until: Option<i64>,
    pub(crate) order: SearchOrder,
    pub(crate) offset: Option<i64>,
    pub(crate) limit: Option<i64>,
}

/// A page of `search_documents` results.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DocumentPage {
    pub(crate) documents: Vec<Metadata>,
    /// The `offset` of the next page, `None` on the last one.
    pub(crate) next_offset: Option<i64>,
}

/// A document as `read_document` returns it: its metadata, its transcript
/// moved out of it, and the page of that transcript asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DocumentText {
    /// Its metadata, with an empty `transcript`.
    pub(crate) metadata: Metadata,
    /// Up to [`super::TRANSCRIPT_PAGE_CHARS`] characters of its
    /// transcript, starting at the `offset`th.
    pub(crate) text: String,
    pub(crate) offset: usize,
    /// The length of the whole transcript, in characters.
    pub(crate) total_chars: usize,
    /// Where the next page starts, `None` on the last one.
    pub(crate) next_offset: Option<usize>,
}

/// An `upload_document` call: either a `path`, or a `file_name` and its
/// `content`.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct UploadInput {
    /// A PDF on this device.
    pub(crate) path: Option<std::path::PathBuf>,
    pub(crate) file_name: Option<String>,
    pub(crate) content: Option<Vec<u8>>,
    pub(crate) name: Option<String>,
    pub(crate) folder_id: Option<Uuid>,
}

impl std::fmt::Debug for UploadInput {
    // Never the document's bytes.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadInput")
            .field("path", &self.path)
            .field("file_name", &self.file_name)
            .field("content_bytes", &self.content.as_ref().map(Vec::len))
            .field("name", &self.name)
            .field("folder_id", &self.folder_id)
            .finish()
    }
}

/// An `update_document` call: each field left `None` is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocumentUpdate {
    pub(crate) id: Uuid,
    pub(crate) name: Option<String>,
    pub(crate) r#type: Option<DocumentType>,
}

/// A `create_folder` or `update_folder` call: each field left `None` is
/// defaulted (creating) or kept (updating), a colour without an icon (or
/// the other way round) included.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FolderChange {
    /// The folder to update.
    pub(crate) id: Uuid,
    /// The folder to create it in, `None` for the top level.
    pub(crate) parent_id: Option<Uuid>,
    pub(crate) name: Option<String>,
    pub(crate) color: Option<FolderColor>,
    pub(crate) icon: Option<FolderIcon>,
}

/// Builds a [`McpServer`] with random-but-plausible data, overridable field
/// by field, for use in tests.
#[cfg(any(test, feature = "testing"))]
pub struct FakeMcpServer {
    server: McpServer,
}

#[cfg(any(test, feature = "testing"))]
impl Default for FakeMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, feature = "testing"))]
impl FakeMcpServer {
    pub fn new() -> Self {
        Self {
            server: McpServer {
                port: 40_000 + crate::tools::testing::random_u64(10_000) as u16,
                token: Zeroizing::new(crate::tools::testing::random_hex(32)),
                running: true,
            },
        }
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.server.port = port;
        self
    }

    pub fn with_token(mut self, token: &str) -> Self {
        self.server.token = Zeroizing::new(token.to_string());
        self
    }

    pub fn with_running(mut self, running: bool) -> Self {
        self.server.running = running;
        self
    }

    pub fn build(self) -> McpServer {
        self.server
    }
}

/// Builds a [`DocumentPage`] of random documents, the last one, for use in
/// tests.
#[cfg(test)]
pub(crate) struct FakeDocumentPage {
    page: DocumentPage,
}

#[cfg(test)]
impl FakeDocumentPage {
    pub(crate) fn new() -> Self {
        Self {
            page: DocumentPage {
                documents: vec![crate::domains::documents::FakeMetadata::new().build()],
                next_offset: None,
            },
        }
    }

    pub(crate) fn with_documents(mut self, documents: Vec<Metadata>) -> Self {
        self.page.documents = documents;
        self
    }

    pub(crate) fn with_next_offset(mut self, next_offset: Option<i64>) -> Self {
        self.page.next_offset = next_offset;
        self
    }

    pub(crate) fn build(self) -> DocumentPage {
        self.page
    }
}

/// Builds a [`DocumentText`] holding a whole short transcript, for use in
/// tests.
#[cfg(test)]
pub(crate) struct FakeDocumentText {
    text: DocumentText,
}

#[cfg(test)]
impl FakeDocumentText {
    pub(crate) fn new() -> Self {
        let text = crate::tools::testing::random_word().to_string();
        Self {
            text: DocumentText {
                metadata: crate::domains::documents::FakeMetadata::new()
                    .with_transcript("")
                    .build(),
                total_chars: text.chars().count(),
                text,
                offset: 0,
                next_offset: None,
            },
        }
    }

    pub(crate) fn with_page(
        mut self,
        text: &str,
        offset: usize,
        total_chars: usize,
        next_offset: Option<usize>,
    ) -> Self {
        self.text.text = text.to_string();
        self.text.offset = offset;
        self.text.total_chars = total_chars;
        self.text.next_offset = next_offset;
        self
    }

    pub(crate) fn build(self) -> DocumentText {
        self.text
    }
}
