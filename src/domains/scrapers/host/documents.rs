use std::sync::Arc;

use std::collections::BTreeMap;

use mlua::{Function, Lua, LuaSerdeExt as _, Table, Value};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::ErrorCode;

use super::super::stop::StopSignal;
use crate::domains::documents::{Attribute, Service as DocumentsService, UploadRequest};

/// `fyde.save_document(name, content, [fields])`: uploads `content` (raw
/// bytes, as returned by `fyde.http.download`'s `body`) directly through the
/// SDK's own [`DocumentsService::upload`] — unlike `demo-rust-fyde`, which
/// just writes to a local `--out-dir`, a document scraped here goes through
/// the same encrypted-upload path as a user-provided file, so it ends up
/// synced like any other document. `name` only needs to end in `.pdf` (the
/// only extension `upload` currently accepts); it's otherwise just a hint,
/// not the uploaded document's real identity (that's the id `upload`
/// returns) but it is its original name. The optional `fields` table lets a
/// script propose the name to show instead (`name`) and set the document's
/// attributes (`attributes`, keyed by name, each value tagged with its type
/// as it's serialized: `{ type = "date", value = "2026-01-31" }`,
/// `{ type = "amount", value = { minor_units = 215050, currency = "EUR" } }`):
/// one the account's definitions refuse fails the call) and the date the
/// document was issued on (`issued_on`, `"YYYY-MM-DD"`). Everything else
/// (its type and folder) is derived from the document, within `folder_id`
/// if it's set (the one the user picked when installing the script: see
/// [`UploadRequest::within_folder_id`]): any other key is ignored. A
/// document whose content is already saved locally is silently skipped, not
/// an error, so re-running a scraper doesn't fail on what it already
/// fetched. `on_saved` is called for each document actually saved.
pub(super) fn save_document_fn(
    lua: &Lua,
    documents: Arc<dyn DocumentsService>,
    scraper_name: &str,
    folder_id: Option<Uuid>,
    on_saved: Option<Arc<dyn Fn() + Send + Sync>>,
    runtime: Handle,
    stop: StopSignal,
) -> mlua::Result<Function> {
    let scraper_name = scraper_name.to_string();

    lua.create_function(
        move |lua, (name, content, fields): (String, Value, Option<Table>)| {
            let bytes = match &content {
                Value::String(s) => s.as_bytes(),
                other => {
                    return Err(mlua::Error::external(format!(
                        "fyde.save_document expected a string of bytes, got {}",
                        other.type_name()
                    )));
                }
            };

            let leaf = name.rsplit(['/', '\\']).next().unwrap_or(&name);
            let mut request = UploadRequest::from_raw(sanitize_path_segment(leaf), bytes.to_vec());
            request.within_folder_id = folder_id;
            if let Some(fields) = fields {
                apply_upload_fields(lua, &mut request, &fields)?;
            }

            // Stopping gives up on an upload under way: it may wait minutes
            // for the embedding model's download. One given up on while
            // publishing may still have been published.
            //
            // A scraper re-run typically finds documents it already saved:
            // that's not a failure, just nothing to do.
            let id = match stop.block_on(&runtime, documents.upload(request))? {
                Ok(id) => id,
                Err(err) if err.code() == ErrorCode::DuplicateDocument => {
                    tracing::debug!(
                        target: "fyde::scrapers",
                        scraper = %scraper_name,
                        name,
                        "document already saved, skipping: {err}"
                    );
                    return Ok(());
                }
                Err(err) => return Err(mlua::Error::external(err)),
            };
            if let Some(on_saved) = &on_saved {
                on_saved();
            }

            tracing::debug!(
                target: "fyde::scrapers",
                scraper = %scraper_name,
                document = %id,
                name,
                "document uploaded"
            );

            Ok(())
        },
    )
}

/// Applies the name, attributes and issue date a script gave in
/// `fyde.save_document`'s third argument onto `request`, if it did.
fn apply_upload_fields(lua: &Lua, request: &mut UploadRequest, fields: &Table) -> mlua::Result<()> {
    if let Some(name) = fields.get::<Option<String>>("name")? {
        request.name = Some(name);
    }
    if let Some(issued_on) = fields.get::<Option<String>>("issued_on")? {
        request.issued_on = Some(issued_on);
    }
    if let Some(attributes) = fields.get::<Option<Table>>("attributes")? {
        request.attributes = lua
            .from_value::<BTreeMap<String, Attribute>>(Value::Table(attributes))
            .map_err(|err| {
                mlua::Error::external(format!(
                    "fyde.save_document's attributes must map names to {{ type = ..., value = ... }}: {err}"
                ))
            })?;
    }

    Ok(())
}

/// Keeps `name`, the file name a script gave `fyde.save_document` (its last
/// path segment already), a plain file name for [`UploadRequest::from_raw`]:
/// no path separators, no null bytes, and never empty/`.`/`..`.
fn sanitize_path_segment(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .filter(|c| *c != '\0' && *c != '/' && *c != '\\')
        .collect();
    match sanitized.as_str() {
        "" | "." | ".." => "document".to_string(),
        _ => sanitized,
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::domains::documents::MockService as MockDocumentsService;

    #[test]
    fn sanitize_path_segment_strips_path_separators_and_null_bytes() {
        assert_eq!(sanitize_path_segment("a/b\\c\0d"), "abcd");
    }

    #[test]
    fn sanitize_path_segment_falls_back_to_document_for_empty_or_dot_segments() {
        assert_eq!(sanitize_path_segment(""), "document");
        assert_eq!(sanitize_path_segment("."), "document");
        assert_eq!(sanitize_path_segment(".."), "document");
    }

    // `mlua::Lua` isn't `Send` (no `send` feature enabled — see Cargo.toml),
    // so unlike `service.rs`'s production code path (which only ever builds
    // a `Lua` *inside* the `spawn_blocking` closure that owns it for its
    // whole lifetime, never moving an existing one across threads) these
    // tests can't move `lua` into a `spawn_blocking` closure. A dedicated,
    // single-threaded runtime lets `save_document_fn`'s `runtime.block_on`
    // calls work without needing `#[tokio::test]`'s own (potentially
    // reentrant) runtime context.
    #[test]
    fn save_document_uploads_the_raw_content_directly() {
        let id = Uuid::now_v7();
        let mut documents = MockDocumentsService::new();
        documents
            .expect_upload()
            .withf(|request| match &request.source {
                crate::domains::documents::UploadSource::Raw { name, content } => {
                    name == "january.pdf" && content == b"the pdf content"
                }
                crate::domains::documents::UploadSource::Path(_) => false,
            })
            .times(1)
            .returning(move |_| Ok(id));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        lua.load(r#"save_document("payslip/january.pdf", "the pdf content")"#)
            .exec()
            .unwrap();
    }

    #[test]
    fn save_document_files_the_document_within_the_installation_folder() {
        let folder_id = Uuid::now_v7();
        let mut documents = MockDocumentsService::new();
        documents
            .expect_upload()
            .withf(move |request| {
                request.within_folder_id == Some(folder_id) && request.folder_id.is_none()
            })
            .times(1)
            .returning(|_| Ok(Uuid::now_v7()));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            Some(folder_id),
            None,
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        // A script has no say in it.
        lua.load(r#"save_document("january.pdf", "the pdf content", { folder_id = "x" })"#)
            .exec()
            .unwrap();
    }

    #[test]
    fn save_document_applies_the_proposed_name_issue_date_and_attributes_and_ignores_any_other_field()
     {
        let id = Uuid::now_v7();
        let mut documents = MockDocumentsService::new();
        documents
            .expect_upload()
            .withf(|request| {
                *request
                    == UploadRequest {
                        name: Some("January payslip".to_string()),
                        issued_on: Some("2026-01-31".to_string()),
                        attributes: BTreeMap::from([
                            ("net_pay".to_string(), Attribute::Float(2150.5)),
                            (
                                "gross_pay".to_string(),
                                Attribute::Amount {
                                    minor_units: 280_000,
                                    currency: "EUR".to_string(),
                                },
                            ),
                        ]),
                        ..UploadRequest::from_raw("january.pdf", b"the pdf content".to_vec())
                    }
            })
            .times(1)
            .returning(move |_| Ok(id));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        lua.load(
            r#"save_document("january.pdf", "the pdf content", {
                name = "January payslip",
                issued_on = "2026-01-31",
                type = "payslip",
                category = "work",
                subcategory = "payslips",
                attributes = {
                    net_pay = { type = "float", value = 2150.5 },
                    gross_pay = { type = "amount", value = { minor_units = 280000, currency = "EUR" } },
                },
            })"#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn save_document_fails_on_attributes_not_tagged_with_their_type() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        // `MockDocumentsService` panics on any call: nothing is uploaded.
        let f = save_document_fn(
            &lua,
            Arc::new(MockDocumentsService::new()),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        let err = lua
            .load(
                r#"save_document("january.pdf", "the pdf content", {
                    attributes = { net_pay = 2150.5 },
                })"#,
            )
            .exec()
            .unwrap_err();

        assert!(err.to_string().contains("attributes"), "{err}");
    }

    #[test]
    fn save_document_does_nothing_and_succeeds_for_a_document_already_saved() {
        let mut documents = MockDocumentsService::new();
        documents
            .expect_upload()
            .times(1)
            .returning(|_| Err(crate::ErrorKind::DuplicateDocument(Uuid::now_v7()).into()));

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        lua.load(r#"save_document("january.pdf", "the pdf content")"#)
            .exec()
            .unwrap();
    }

    #[test]
    fn save_document_tells_on_saved_of_each_new_document_only() {
        let mut documents = MockDocumentsService::new();
        let mut uploads = 0;
        documents.expect_upload().times(3).returning(move |_| {
            uploads += 1;
            if uploads == 2 {
                Err(crate::ErrorKind::DuplicateDocument(Uuid::now_v7()).into())
            } else {
                Ok(Uuid::now_v7())
            }
        });
        let saved = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = saved.clone();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            Some(Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })),
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        lua.load(
            r#"
            save_document("a.pdf", "a")
            save_document("b.pdf", "b")
            save_document("c.pdf", "c")
        "#,
        )
        .exec()
        .unwrap();

        assert_eq!(saved.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn save_document_propagates_any_other_upload_error() {
        let mut documents = MockDocumentsService::new();
        documents.expect_upload().times(1).returning(|_| {
            Err(crate::ErrorKind::UnsupportedDocumentExtension("txt".into()).into())
        });

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        let result = lua
            .load(r#"save_document("january.pdf", "the pdf content")"#)
            .exec();

        assert!(result.is_err());
    }

    #[test]
    fn save_document_rejects_non_string_content() {
        let documents = MockDocumentsService::new();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            StopSignal::new(),
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        let result = lua.load(r#"save_document("a.pdf", {1, 2, 3})"#).exec();

        assert!(result.is_err());
    }

    #[test]
    fn save_document_never_starts_an_upload_once_stopped() {
        // Strict mock: an upload panics.
        let documents = MockDocumentsService::new();
        let stop = StopSignal::new();
        stop.stop();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            stop,
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        let err = lua
            .load(r#"save_document("a.pdf", "content")"#)
            .exec()
            .unwrap_err();

        assert_eq!(crate::Error::from(err).code(), ErrorCode::ScraperRunStopped);
    }

    #[test]
    fn save_document_gives_up_on_an_upload_under_way_when_stopped() {
        let stop = StopSignal::new();
        let documents = StoppingDocuments { stop: stop.clone() };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lua = Lua::new();
        let f = save_document_fn(
            &lua,
            Arc::new(documents),
            "didaxis",
            None,
            None,
            runtime.handle().clone(),
            stop,
        )
        .unwrap();
        lua.globals().set("save_document", f).unwrap();

        let err = lua
            .load(r#"save_document("a.pdf", "content")"#)
            .exec()
            .unwrap_err();

        assert_eq!(crate::Error::from(err).code(), ErrorCode::ScraperRunStopped);
    }

    /// A [`DocumentsService`] whose upload stops `stop`, then never
    /// finishes, as one waiting for the embedding model's download would.
    /// Every other method is unused, so left unimplemented.
    struct StoppingDocuments {
        stop: StopSignal,
    }

    #[async_trait::async_trait]
    impl DocumentsService for StoppingDocuments {
        async fn upload(&self, _request: UploadRequest) -> crate::Result<Uuid> {
            self.stop.stop();
            std::future::pending().await
        }

        async fn get(
            &self,
            _id: Uuid,
        ) -> crate::Result<Option<crate::domains::documents::Document>> {
            unimplemented!()
        }

        async fn thumbnail(
            &self,
            _id: Uuid,
        ) -> crate::Result<Option<crate::domains::documents::Thumbnail>> {
            unimplemented!()
        }

        async fn list(
            &self,
            _offset: i64,
            _limit: i64,
        ) -> crate::Result<Vec<crate::domains::documents::Metadata>> {
            unimplemented!()
        }

        async fn search(
            &self,
            _query: crate::domains::documents::SearchQuery,
        ) -> crate::Result<Vec<crate::domains::documents::Metadata>> {
            unimplemented!()
        }

        async fn search_facets(
            &self,
            _text: &str,
            _filters: &crate::domains::documents::SearchFilters,
        ) -> crate::Result<crate::domains::documents::SearchFacets> {
            unimplemented!()
        }

        async fn similar(
            &self,
            _id: Uuid,
            _min_confidence: f32,
            _limit: i64,
        ) -> crate::Result<Vec<crate::domains::documents::SimilarDocument>> {
            unimplemented!()
        }

        async fn update_metadata(
            &self,
            _metadata: crate::domains::documents::Metadata,
        ) -> crate::Result<()> {
            unimplemented!()
        }

        async fn move_document(&self, _id: Uuid, _folder_id: Option<Uuid>) -> crate::Result<()> {
            unimplemented!()
        }

        async fn trash(&self, _id: Uuid) -> crate::Result<()> {
            unimplemented!()
        }

        async fn restore(&self, _id: Uuid) -> crate::Result<()> {
            unimplemented!()
        }

        async fn list_bin(&self) -> crate::Result<Vec<crate::domains::documents::TrashedDocument>> {
            unimplemented!()
        }

        async fn delete_permanently(&self, _id: Uuid) -> crate::Result<()> {
            unimplemented!()
        }

        async fn empty_bin(&self) -> crate::Result<u32> {
            unimplemented!()
        }

        async fn bin_retention(&self) -> crate::Result<u16> {
            unimplemented!()
        }

        async fn set_bin_retention(&self, _days: u16) -> crate::Result<()> {
            unimplemented!()
        }

        async fn start_sync(&self) -> crate::Result<()> {
            unimplemented!()
        }

        fn stop_sync(&self) {
            unimplemented!()
        }

        fn indexing_model_error(&self) -> Option<ErrorCode> {
            unimplemented!()
        }

        fn sync_progress(&self) -> crate::SyncProgress {
            unimplemented!()
        }
    }
}
