//! The local MCP server's tools: translates each MCP tool call into a
//! [`Tools`] call, and its result (or error) back. No rule lives here.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine as _;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{Json, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{DocumentSearch, DocumentText, DocumentUpdate, FolderChange, Tools, UploadInput};
use crate::domains::documents::{
    Attribute, DocumentType, Metadata, SearchOrder, SimilarDocument, TrashedDocument,
};
use crate::domains::folders::{Folder, FolderColor, FolderIcon};

/// What the server tells MCP clients about itself and how to use it.
const INSTRUCTIONS: &str = "Fyde is the user's end-to-end encrypted document vault (bills, \
payslips, tax notices, contracts, ...). These tools read the vault as synced to this device: \
find documents with search_documents, then read their text with read_document. Documents are \
filed in nested folders (list_folders). Every change you make (uploading, renaming, moving, \
creating folders) is published to all the user's devices and shows up in search results once \
synced back, usually within seconds. Nothing can be deleted for good through these tools: \
move_to_bin puts a document in the user's bin, where it's left out of every search, until \
restored (restore_from_bin) or deleted once it has been there longer than the user chose.";

/// The MCP handler serving [`Tools`]: one per MCP session.
#[derive(Clone)]
pub(super) struct McpHandler {
    tools: Arc<dyn Tools>,
    tool_router: ToolRouter<Self>,
}

/// A tool failure as the MCP client sees it: its message and code. The
/// message is the technical one (with its context), for the assistant to
/// work from: it may quote ids, never document text.
fn failure(tool: &str, err: crate::Error) -> String {
    tracing::debug!(tool, code = %err.code(), "local MCP server tool call failed");
    format!("{err} ({})", err.code())
}

/// Logs a tool call, by name only: its arguments may quote the user's
/// documents.
fn called(tool: &str) {
    tracing::debug!(tool, "local MCP server tool called");
}

/// How `search_documents` orders its results.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Order {
    /// Best match first, matching by meaning as well as by words; newest
    /// first without text.
    #[default]
    Relevance,
    Newest,
    Oldest,
}

impl From<Order> for SearchOrder {
    fn from(order: Order) -> Self {
        match order {
            Order::Relevance => Self::Relevance,
            Order::Newest => Self::Newest,
            Order::Oldest => Self::Oldest,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchParams {
    /// Free text: every word must prefix-match the document's name, file
    /// name, text or type, case- and accent-insensitively ("fact" matches
    /// "Facturé"). With `relevance` order, documents close in meaning match
    /// too. Leave it out to list documents by the other filters alone.
    #[serde(default)]
    text: String,
    /// Only documents in this folder or any folder below it.
    folder_id: Option<Uuid>,
    /// Only documents filed in no folder ("À classer"). Not with
    /// `folder_id`.
    #[serde(default)]
    unfiled_only: bool,
    /// Only documents of one of these types.
    #[serde(default)]
    types: Vec<DocumentType>,
    /// Only documents added at or after this Unix timestamp, in seconds.
    created_from: Option<i64>,
    /// Only documents added at or before this Unix timestamp, in seconds.
    created_until: Option<i64>,
    #[serde(default)]
    order: Order,
    /// How many results to skip, to page through them (default 0).
    offset: Option<i64>,
    /// How many results to return, at most 100 (default 20).
    limit: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DocumentParams {
    /// The document's id.
    id: Uuid,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadParams {
    /// The document's id.
    id: Uuid,
    /// The character to start reading its text at, from a previous call's
    /// `next_offset` (default 0).
    offset: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SimilarParams {
    /// The document to find others like.
    id: Uuid,
    /// How close in meaning a document must be, from 0.0 (barely related)
    /// to 1.0 (identical text), default 0.25.
    min_confidence: Option<f32>,
    /// How many documents to return, at most 100 (default 10).
    limit: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UploadParams {
    /// The absolute path of a PDF file on this device. Either this, or
    /// `file_name` and `content_base64`.
    path: Option<String>,
    /// The PDF's file name, ending in `.pdf`, with `content_base64`.
    file_name: Option<String>,
    /// The PDF's bytes, base64-encoded (standard alphabet, padded), with
    /// `file_name`.
    content_base64: Option<String>,
    /// The name to give the document, if not its file name without its
    /// extension.
    name: Option<String>,
    /// The folder to file it in. Left out, one is guessed from what the
    /// folders already hold.
    folder_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateDocumentParams {
    /// The document's id.
    id: Uuid,
    /// Its new name.
    name: Option<String>,
    /// Its new type.
    r#type: Option<DocumentType>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MoveDocumentParams {
    /// The document's id.
    id: Uuid,
    /// The folder to move it into. Left out, it moves to the root ("À
    /// classer").
    folder_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateFolderParams {
    /// 1 to 60 characters, unique among its siblings (case-insensitively).
    name: String,
    /// The folder to create it in. Left out, it's a top-level folder.
    parent_id: Option<Uuid>,
    /// Top-level folders only (default `Sand`).
    color: Option<FolderColor>,
    /// Top-level folders only (default `Folder`).
    icon: Option<FolderIcon>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateFolderParams {
    /// The folder's id.
    id: Uuid,
    /// Its new name: 1 to 60 characters, unique among its siblings.
    name: Option<String>,
    /// Its new colour, top-level folders only.
    color: Option<FolderColor>,
    /// Its new icon, top-level folders only.
    icon: Option<FolderIcon>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MoveFolderParams {
    /// The folder's id.
    id: Uuid,
    /// The folder to move it under. Left out, it becomes a top-level
    /// folder.
    parent_id: Option<Uuid>,
}

/// A document's metadata, without its text.
#[derive(Debug, Serialize, JsonSchema)]
struct DocumentSummary {
    id: Uuid,
    name: String,
    /// The file name it was uploaded as.
    original_name: String,
    content_type: String,
    /// When it was added, as a Unix timestamp in seconds.
    created_at: i64,
    /// Its size, in bytes.
    size: u64,
    /// `null` when it couldn't be told.
    r#type: Option<DocumentType>,
    /// `null` at the root ("À classer").
    folder_id: Option<Uuid>,
    /// The date it was issued on, as printed on it (`YYYY-MM-DD`), `null`
    /// when it isn't known.
    issued_on: Option<String>,
    /// The data read from it (`reference`, `amount`, `due_date`, ...).
    attributes: BTreeMap<String, AttributeValue>,
}

impl From<Metadata> for DocumentSummary {
    fn from(metadata: Metadata) -> Self {
        Self {
            id: metadata.id,
            name: metadata.name,
            original_name: metadata.original_name,
            content_type: metadata.content_type,
            created_at: metadata.created_at,
            size: metadata.size,
            r#type: metadata.r#type,
            folder_id: metadata.folder_id,
            issued_on: metadata.issued_on,
            attributes: metadata
                .attributes
                .into_iter()
                .map(|(name, value)| (name, value.into()))
                .collect(),
        }
    }
}

/// A document attribute's value.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum AttributeValue {
    Text(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    /// A sum of money, in `currency`'s minor unit (cents for `EUR`).
    Amount {
        minor_units: i64,
        currency: String,
    },
    /// One value among `options`.
    Select {
        selected: String,
        options: Vec<String>,
    },
}

impl From<Attribute> for AttributeValue {
    fn from(attribute: Attribute) -> Self {
        match attribute {
            // An ISO 8601 `YYYY-MM-DD` date.
            Attribute::String(value) | Attribute::Date(value) => Self::Text(value),
            Attribute::Integer(value) => Self::Integer(value),
            Attribute::Float(value) => Self::Float(value),
            Attribute::Boolean(value) => Self::Boolean(value),
            Attribute::Amount {
                minor_units,
                currency,
            } => Self::Amount {
                minor_units,
                currency,
            },
            Attribute::Select { selected, options } => Self::Select { selected, options },
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
struct SearchResults {
    documents: Vec<DocumentSummary>,
    /// The `offset` of the next page, `null` on the last one.
    next_offset: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct ReadResult {
    document: DocumentSummary,
    /// This page of the document's text (as read from its PDF's text
    /// layer).
    text: String,
    /// Where this page starts in the whole text, in characters.
    offset: usize,
    /// The whole text's length, in characters.
    total_chars: usize,
    /// The `offset` to read the next page from, `null` on the last one.
    next_offset: Option<usize>,
}

impl From<DocumentText> for ReadResult {
    fn from(text: DocumentText) -> Self {
        Self {
            document: text.metadata.into(),
            text: text.text,
            offset: text.offset,
            total_chars: text.total_chars,
            next_offset: text.next_offset,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
struct SimilarResult {
    document: DocumentSummary,
    /// How close in meaning, from 0.0 to 1.0.
    confidence: f32,
}

#[derive(Debug, Serialize, JsonSchema)]
struct SimilarResults {
    documents: Vec<SimilarResult>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct BinEntry {
    document: DocumentSummary,
    /// When it went to the bin, as a Unix timestamp in seconds.
    trashed_at: i64,
    /// When it's deleted for good, as a Unix timestamp in seconds, unless
    /// restored first.
    deleted_at: i64,
}

impl From<TrashedDocument> for BinEntry {
    fn from(trashed: TrashedDocument) -> Self {
        Self {
            document: trashed.metadata.into(),
            trashed_at: trashed.trashed_at,
            deleted_at: trashed.deleted_at,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
struct BinList {
    documents: Vec<BinEntry>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct FolderSummary {
    id: Uuid,
    /// `null` for a top-level folder.
    parent_id: Option<Uuid>,
    name: String,
    /// Top-level folders only.
    color: Option<FolderColor>,
    /// Top-level folders only.
    icon: Option<FolderIcon>,
}

impl From<Folder> for FolderSummary {
    fn from(folder: Folder) -> Self {
        Self {
            id: folder.id,
            parent_id: folder.parent_id,
            name: folder.name,
            color: folder.appearance.map(|appearance| appearance.color),
            icon: folder.appearance.map(|appearance| appearance.icon),
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
struct FolderList {
    folders: Vec<FolderSummary>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Uploaded {
    /// The new document's id. It's found by the other tools once synced.
    id: Uuid,
}

/// What a write tool answers: it's published, not applied yet.
fn published(what: &str) -> String {
    format!("{what}: the change shows up once synced back, usually within seconds.")
}

#[tool_router]
impl McpHandler {
    pub(super) fn new(tools: Arc<dyn Tools>) -> Self {
        Self {
            tools,
            tool_router: Self::tool_router(),
        }
    }

    /// Searches the user's documents, or lists them (no `text`), returning
    /// their metadata, never their text (see `read_document`).
    #[tool(annotations(read_only_hint = true))]
    async fn search_documents(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<Json<SearchResults>, String> {
        called("search_documents");
        let page = self
            .tools
            .search(DocumentSearch {
                text: params.text,
                folder_id: params.folder_id,
                unfiled_only: params.unfiled_only,
                types: params.types,
                created_from: params.created_from,
                created_until: params.created_until,
                order: params.order.into(),
                offset: params.offset,
                limit: params.limit,
            })
            .await
            .map_err(|err| failure("search_documents", err))?;
        Ok(Json(SearchResults {
            documents: page.documents.into_iter().map(Into::into).collect(),
            next_offset: page.next_offset,
        }))
    }

    /// Reads a document: its metadata and its text, a page of 20,000
    /// characters at a time.
    #[tool(annotations(read_only_hint = true))]
    async fn read_document(
        &self,
        Parameters(params): Parameters<ReadParams>,
    ) -> Result<Json<ReadResult>, String> {
        called("read_document");
        self.tools
            .read(params.id, params.offset)
            .await
            .map(|text| Json(text.into()))
            .map_err(|err| failure("read_document", err))
    }

    /// A document's first page, as a PNG image.
    #[tool(annotations(read_only_hint = true))]
    async fn get_document_thumbnail(
        &self,
        Parameters(params): Parameters<DocumentParams>,
    ) -> Result<CallToolResult, String> {
        called("get_document_thumbnail");
        let thumbnail = self
            .tools
            .thumbnail(params.id)
            .await
            .map_err(|err| failure("get_document_thumbnail", err))?;
        Ok(CallToolResult::success(vec![match thumbnail {
            Some(thumbnail) => ContentBlock::image(
                base64::engine::general_purpose::STANDARD.encode(&thumbnail.png),
                "image/png",
            ),
            None => {
                ContentBlock::text("This document's thumbnail isn't drawn yet: try again later.")
            }
        }]))
    }

    /// Finds the documents closest in meaning to a document, most similar
    /// first.
    #[tool(annotations(read_only_hint = true))]
    async fn find_similar_documents(
        &self,
        Parameters(params): Parameters<SimilarParams>,
    ) -> Result<Json<SimilarResults>, String> {
        called("find_similar_documents");
        let similar = self
            .tools
            .similar(params.id, params.min_confidence, params.limit)
            .await
            .map_err(|err| failure("find_similar_documents", err))?;
        Ok(Json(SimilarResults {
            documents: similar
                .into_iter()
                .map(
                    |SimilarDocument {
                         metadata,
                         confidence,
                     }| SimilarResult {
                        document: metadata.into(),
                        confidence,
                    },
                )
                .collect(),
        }))
    }

    /// Lists every folder of the vault (nested through `parent_id`).
    #[tool(annotations(read_only_hint = true))]
    async fn list_folders(&self) -> Result<Json<FolderList>, String> {
        called("list_folders");
        let folders = self
            .tools
            .folders()
            .await
            .map_err(|err| failure("list_folders", err))?;
        Ok(Json(FolderList {
            folders: folders.into_iter().map(Into::into).collect(),
        }))
    }

    /// Adds a PDF to the vault: its text is read, its type guessed and,
    /// without a `folder_id`, its folder too.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = false
    ))]
    async fn upload_document(
        &self,
        Parameters(params): Parameters<UploadParams>,
    ) -> Result<Json<Uploaded>, String> {
        called("upload_document");
        let content = params
            .content_base64
            .map(|content| base64::engine::general_purpose::STANDARD.decode(content))
            .transpose()
            .map_err(|err| format!("content_base64 isn't valid base64: {err}"))?;
        self.tools
            .upload(UploadInput {
                path: params.path.map(Into::into),
                file_name: params.file_name,
                content,
                name: params.name,
                folder_id: params.folder_id,
            })
            .await
            .map(|id| Json(Uploaded { id }))
            .map_err(|err| failure("upload_document", err))
    }

    /// Renames a document and/or changes its type.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true
    ))]
    async fn update_document(
        &self,
        Parameters(params): Parameters<UpdateDocumentParams>,
    ) -> Result<String, String> {
        called("update_document");
        self.tools
            .update_document(DocumentUpdate {
                id: params.id,
                name: params.name,
                r#type: params.r#type,
            })
            .await
            .map(|()| published("Document updated"))
            .map_err(|err| failure("update_document", err))
    }

    /// Moves a document into a folder, or to the root ("À classer").
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true
    ))]
    async fn move_document(
        &self,
        Parameters(params): Parameters<MoveDocumentParams>,
    ) -> Result<String, String> {
        called("move_document");
        self.tools
            .move_document(params.id, params.folder_id)
            .await
            .map(|()| published("Document moved"))
            .map_err(|err| failure("move_document", err))
    }

    /// Creates a folder, at the top level or inside another one.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = false
    ))]
    async fn create_folder(
        &self,
        Parameters(params): Parameters<CreateFolderParams>,
    ) -> Result<Json<FolderSummary>, String> {
        called("create_folder");
        self.tools
            .create_folder(FolderChange {
                id: Uuid::nil(),
                parent_id: params.parent_id,
                name: Some(params.name),
                color: params.color,
                icon: params.icon,
            })
            .await
            .map(|folder| Json(folder.into()))
            .map_err(|err| failure("create_folder", err))
    }

    /// Renames a folder and/or changes a top-level folder's colour or icon.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true
    ))]
    async fn update_folder(
        &self,
        Parameters(params): Parameters<UpdateFolderParams>,
    ) -> Result<String, String> {
        called("update_folder");
        self.tools
            .update_folder(FolderChange {
                id: params.id,
                parent_id: None,
                name: params.name,
                color: params.color,
                icon: params.icon,
            })
            .await
            .map(|()| published("Folder updated"))
            .map_err(|err| failure("update_folder", err))
    }

    /// Moves a folder, with everything it holds, under another folder or to
    /// the top level.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true
    ))]
    async fn move_folder(
        &self,
        Parameters(params): Parameters<MoveFolderParams>,
    ) -> Result<String, String> {
        called("move_folder");
        self.tools
            .move_folder(params.id, params.parent_id)
            .await
            .map(|()| published("Folder moved"))
            .map_err(|err| failure("move_folder", err))
    }

    /// Moves a document to the user's bin: it's left out of every search
    /// and listing, and deleted for good once it has been there as long as
    /// the user chose (30 days unless they changed it), unless restored
    /// first (`restore_from_bin`). Ask the user before using it.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = true,
        idempotent_hint = true
    ))]
    async fn move_to_bin(
        &self,
        Parameters(params): Parameters<DocumentParams>,
    ) -> Result<String, String> {
        called("move_to_bin");
        self.tools
            .move_to_bin(params.id)
            .await
            .map(|days| {
                published(&format!(
                    "Document moved to the bin, restorable for {days} days"
                ))
            })
            .map_err(|err| failure("move_to_bin", err))
    }

    /// Lists the documents in the user's bin, most recently trashed first,
    /// with when each is deleted for good.
    #[tool(annotations(read_only_hint = true))]
    async fn list_bin(&self) -> Result<Json<BinList>, String> {
        called("list_bin");
        let documents = self
            .tools
            .bin()
            .await
            .map_err(|err| failure("list_bin", err))?;
        Ok(Json(BinList {
            documents: documents.into_iter().map(Into::into).collect(),
        }))
    }

    /// Takes a document out of the bin, back into the folder it was in (to
    /// the root, "À classer", if that folder was deleted meanwhile).
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true
    ))]
    async fn restore_from_bin(
        &self,
        Parameters(params): Parameters<DocumentParams>,
    ) -> Result<String, String> {
        called("restore_from_bin");
        self.tools
            .restore_from_bin(params.id)
            .await
            .map(|()| published("Document restored from the bin"))
            .map_err(|err| failure("restore_from_bin", err))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("fyde", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use mockall::predicate::eq;

    use super::super::{FakeDocumentPage, FakeDocumentText, MockTools};
    use super::*;
    use crate::ErrorKind;
    use crate::domains::documents::{FakeMetadata, Thumbnail};
    use crate::domains::folders::{FakeFolder, FolderAppearance};

    fn handler(tools: MockTools) -> McpHandler {
        McpHandler::new(Arc::new(tools))
    }

    fn search_params(json: serde_json::Value) -> Parameters<SearchParams> {
        Parameters(serde_json::from_value(json).unwrap())
    }

    #[test]
    fn it_serves_every_tool() {
        let mut names: Vec<_> = McpHandler::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();

        assert_eq!(
            names,
            [
                "create_folder",
                "find_similar_documents",
                "get_document_thumbnail",
                "list_bin",
                "list_folders",
                "move_document",
                "move_folder",
                "move_to_bin",
                "read_document",
                "restore_from_bin",
                "search_documents",
                "update_document",
                "update_folder",
                "upload_document",
            ]
        );
    }

    #[tokio::test]
    async fn search_documents_translates_its_parameters() {
        let folder_id = Uuid::now_v7();
        let mut tools = MockTools::new();
        tools
            .expect_search()
            .with(eq(DocumentSearch {
                text: "edf".into(),
                folder_id: Some(folder_id),
                unfiled_only: false,
                types: vec![DocumentType::Invoice, DocumentType::TaxNotice],
                created_from: Some(1),
                created_until: Some(2),
                order: SearchOrder::Oldest,
                offset: Some(20),
                limit: Some(2),
            }))
            .times(1)
            .return_once(|_| {
                Ok(FakeDocumentPage::new()
                    .with_documents(vec![
                        FakeMetadata::new().build(),
                        FakeMetadata::new().build(),
                    ])
                    .with_next_offset(Some(22))
                    .build())
            });

        let Json(results) = handler(tools)
            .search_documents(search_params(serde_json::json!({
                "text": "edf",
                "folder_id": folder_id,
                "types": ["invoice", "tax_notice"],
                "created_from": 1,
                "created_until": 2,
                "order": "oldest",
                "offset": 20,
                "limit": 2,
            })))
            .await
            .unwrap();

        assert_eq!(results.documents.len(), 2);
        assert_eq!(results.next_offset, Some(22));
    }

    #[tokio::test]
    async fn search_documents_defaults_its_parameters() {
        let mut tools = MockTools::new();
        tools
            .expect_search()
            .with(eq(DocumentSearch::default()))
            .times(1)
            .return_once(|_| Ok(FakeDocumentPage::new().build()));

        let Json(results) = handler(tools)
            .search_documents(search_params(serde_json::json!({})))
            .await
            .unwrap();

        assert_eq!(results.next_offset, None);
    }

    #[tokio::test]
    async fn search_documents_reports_a_failure_with_its_code() {
        let mut tools = MockTools::new();
        tools
            .expect_search()
            .times(1)
            .return_once(|_| Err(ErrorKind::InvalidSearchQuery("negative offset".into()).into()));

        let err = handler(tools)
            .search_documents(search_params(serde_json::json!({ "offset": -1 })))
            .await
            .err()
            .expect("must fail");

        assert!(err.contains("negative offset"), "{err}");
        assert!(err.contains("FYDE-4008"), "{err}");
    }

    #[tokio::test]
    async fn summaries_leave_the_text_out() {
        let metadata = FakeMetadata::new()
            .with_transcript("secret text")
            .with_attributes(BTreeMap::from([(
                "amount".to_string(),
                Attribute::Amount {
                    minor_units: 4_250,
                    currency: "EUR".into(),
                },
            )]))
            .build();
        let mut tools = MockTools::new();
        tools.expect_search().times(1).return_once(move |_| {
            Ok(FakeDocumentPage::new()
                .with_documents(vec![metadata])
                .build())
        });

        let Json(results) = handler(tools)
            .search_documents(search_params(serde_json::json!({})))
            .await
            .unwrap();
        let json = serde_json::to_value(&results).unwrap();

        assert!(!json.to_string().contains("secret text"));
        assert_eq!(
            json["documents"][0]["attributes"]["amount"],
            serde_json::json!({ "minor_units": 4250, "currency": "EUR" })
        );
    }

    #[tokio::test]
    async fn read_document_returns_a_page_of_text() {
        let id = Uuid::now_v7();
        let mut tools = MockTools::new();
        tools
            .expect_read()
            .with(eq(id), eq(Some(10)))
            .times(1)
            .return_once(|_, _| {
                Ok(FakeDocumentText::new()
                    .with_page("page two", 10, 30, Some(18))
                    .build())
            });

        let Json(read) = handler(tools)
            .read_document(Parameters(ReadParams {
                id,
                offset: Some(10),
            }))
            .await
            .unwrap();

        assert_eq!(read.text, "page two");
        assert_eq!((read.offset, read.total_chars), (10, 30));
        assert_eq!(read.next_offset, Some(18));
    }

    #[tokio::test]
    async fn get_document_thumbnail_returns_a_png_image() {
        let mut tools = MockTools::new();
        tools.expect_thumbnail().times(1).return_once(|_| {
            Ok(Some(Thumbnail {
                png: b"\x89PNG".to_vec(),
                width: 1,
                height: 1,
            }))
        });

        let result = handler(tools)
            .get_document_thumbnail(Parameters(DocumentParams { id: Uuid::now_v7() }))
            .await
            .unwrap();
        let json = serde_json::to_value(&result).unwrap();

        assert_eq!(json["content"][0]["type"], "image");
        assert_eq!(json["content"][0]["mimeType"], "image/png");
        assert_eq!(json["content"][0]["data"], "iVBORw==");
    }

    #[tokio::test]
    async fn list_folders_returns_their_appearance() {
        let folder = FakeFolder::new()
            .with_appearance(Some(FolderAppearance {
                color: FolderColor::Teal,
                icon: FolderIcon::Wallet,
            }))
            .build();
        let mut tools = MockTools::new();
        tools
            .expect_folders()
            .times(1)
            .return_once(move || Ok(vec![folder]));

        let Json(list) = handler(tools).list_folders().await.unwrap();
        let json = serde_json::to_value(&list).unwrap();

        assert_eq!(json["folders"][0]["color"], "Teal");
        assert_eq!(json["folders"][0]["icon"], "Wallet");
    }

    #[tokio::test]
    async fn upload_document_decodes_its_content() {
        let received = Arc::new(Mutex::new(None));
        let capture = received.clone();
        let mut tools = MockTools::new();
        tools.expect_upload().times(1).return_once(move |input| {
            *capture.lock().unwrap() = Some(input);
            Ok(Uuid::nil())
        });

        handler(tools)
            .upload_document(Parameters(UploadParams {
                path: None,
                file_name: Some("notice.pdf".into()),
                content_base64: Some("JVBERg==".into()),
                name: None,
                folder_id: None,
            }))
            .await
            .unwrap();

        let input = received.lock().unwrap().take().unwrap();
        assert_eq!(input.file_name.as_deref(), Some("notice.pdf"));
        assert_eq!(input.content.as_deref(), Some(&b"%PDF"[..]));
    }

    #[tokio::test]
    async fn upload_document_refuses_invalid_base64() {
        let err = handler(MockTools::new())
            .upload_document(Parameters(UploadParams {
                path: None,
                file_name: Some("notice.pdf".into()),
                content_base64: Some("not base64!".into()),
                name: None,
                folder_id: None,
            }))
            .await
            .err()
            .expect("must fail");

        assert!(err.contains("base64"), "{err}");
    }

    #[tokio::test]
    async fn update_document_parses_its_type() {
        let id = Uuid::now_v7();
        let mut tools = MockTools::new();
        tools
            .expect_update_document()
            .with(eq(DocumentUpdate {
                id,
                name: None,
                r#type: Some(DocumentType::Payslip),
            }))
            .times(1)
            .return_once(|_| Ok(()));
        let params =
            serde_json::from_value(serde_json::json!({ "id": id, "type": "payslip" })).unwrap();

        handler(tools)
            .update_document(Parameters(params))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_folder_translates_its_appearance() {
        let parent = Uuid::now_v7();
        let mut tools = MockTools::new();
        tools
            .expect_create_folder()
            .with(eq(FolderChange {
                id: Uuid::nil(),
                parent_id: Some(parent),
                name: Some("2026".into()),
                color: Some(FolderColor::Blue),
                icon: None,
            }))
            .times(1)
            .return_once(move |_| Ok(FakeFolder::new().with_parent(parent).build()));
        let params = serde_json::from_value(serde_json::json!({
            "name": "2026",
            "parent_id": parent,
            "color": "Blue",
        }))
        .unwrap();

        let Json(folder) = handler(tools)
            .create_folder(Parameters(params))
            .await
            .unwrap();

        assert_eq!(folder.parent_id, Some(parent));
    }

    #[tokio::test]
    async fn move_document_to_the_root() {
        let id = Uuid::now_v7();
        let mut tools = MockTools::new();
        tools
            .expect_move_document()
            .with(eq(id), eq(None))
            .times(1)
            .return_once(|_, _| Ok(()));

        handler(tools)
            .move_document(Parameters(MoveDocumentParams {
                id,
                folder_id: None,
            }))
            .await
            .unwrap();
    }

    #[test]
    fn only_move_to_bin_is_destructive() {
        let destructive: Vec<_> = McpHandler::tool_router()
            .list_all()
            .into_iter()
            .filter(|tool| {
                tool.annotations
                    .as_ref()
                    .and_then(|annotations| annotations.destructive_hint)
                    == Some(true)
            })
            .map(|tool| tool.name.to_string())
            .collect();

        assert_eq!(destructive, ["move_to_bin"]);
    }

    #[tokio::test]
    async fn move_to_bin_says_how_long_the_document_can_be_restored_for() {
        let id = Uuid::now_v7();
        let mut tools = MockTools::new();
        tools
            .expect_move_to_bin()
            .with(eq(id))
            .times(1)
            .return_once(|_| Ok(30));

        let answer = handler(tools)
            .move_to_bin(Parameters(DocumentParams { id }))
            .await
            .unwrap();

        assert!(answer.contains("restorable for 30 days"), "{answer}");
    }

    #[tokio::test]
    async fn list_bin_returns_each_document_with_its_dates() {
        let metadata = FakeMetadata::new().build();
        let id = metadata.id;
        let trashed = crate::domains::documents::FakeTrashedDocument::new()
            .with_metadata(metadata)
            .with_trashed_at(100)
            .with_deleted_at(200)
            .build();
        let mut tools = MockTools::new();
        tools
            .expect_bin()
            .times(1)
            .return_once(move || Ok(vec![trashed]));

        let Json(list) = handler(tools).list_bin().await.unwrap();

        assert_eq!(list.documents.len(), 1);
        assert_eq!(list.documents[0].document.id, id);
        assert_eq!(list.documents[0].trashed_at, 100);
        assert_eq!(list.documents[0].deleted_at, 200);
    }

    #[tokio::test]
    async fn restore_from_bin_restores_the_document() {
        let id = Uuid::now_v7();
        let mut tools = MockTools::new();
        tools
            .expect_restore_from_bin()
            .with(eq(id))
            .times(1)
            .return_once(|_| Ok(()));

        handler(tools)
            .restore_from_bin(Parameters(DocumentParams { id }))
            .await
            .unwrap();
    }
}
