use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;
use serde::Serialize;
use uuid::Uuid;

use crate::{ErrorCode, ErrorContext as _, ErrorKind, Result};

use super::attributes::{Attribute, check_values, is_calendar_date};
use super::{
    DEFAULT_BIN_RETENTION_DAYS, Document, Metadata, SearchFacets, SearchFilters, SearchQuery,
    Service, SimilarDocument, SyncProgress, Thumbnail, TrashedDocument, UploadRequest,
    UploadSource,
};

/// A [`Service`] implementation for standalone/dev use (see
/// [`crate::init_dev_scrapers`]): instead of encrypting and uploading
/// through the changelog, [`Self::upload`] just writes the content as plain
/// bytes under `out_dir/scraper_name` (alongside a [`DevMetadata`] JSON file
/// with the same name, `.json` extension), the way `demo-rust-fyde` wrote
/// scraped documents straight to `--out-dir` — scoped to a subfolder per
/// scraper here so documents from different scrapers never collide or mix
/// together under the same `out_dir`. There is no local cache and no server
/// connection, so every other [`Service`] method is a no-op — nothing in
/// the scraper flow (`fyde.save_document` → [`Service::upload`] only) calls
/// them. Its attributes and issue date are still checked as far as they can
/// be without the account's definitions (see [`check_values`]), so a script
/// setting one that could never be valid fails here as it would in the app.
pub(crate) struct DevDocumentsClient {
    out_dir: PathBuf,
    scraper_name: String,
}

impl DevDocumentsClient {
    pub(crate) fn new(out_dir: PathBuf, scraper_name: impl Into<String>) -> Self {
        Self {
            out_dir,
            scraper_name: scraper_name.into(),
        }
    }
}

#[async_trait]
impl Service for DevDocumentsClient {
    async fn upload(&self, request: UploadRequest) -> Result<Uuid> {
        let id = Uuid::new_v4();
        check_values(&request.attributes).context("invalid scraped document attributes")?;
        if let Some(issued_on) = &request.issued_on
            && !is_calendar_date(issued_on)
        {
            return Err(ErrorKind::InvalidAttribute(format!(
                "the scraped document's issue date {issued_on:?} isn't a YYYY-MM-DD calendar date"
            ))
            .into());
        }

        let (name, content) = match request.source {
            UploadSource::Path(path) => {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string();
                let content = tokio::fs::read(&path)
                    .await
                    .with_context(|| format!("reading scraped document at {}", path.display()))?;
                (name, content)
            }
            UploadSource::Raw { name, content } => (name, content),
        };
        let metadata = DevMetadata {
            id,
            original_name: &name,
            name: request.name.as_deref(),
            issued_on: request.issued_on.as_deref(),
            attributes: &request.attributes,
        };
        let metadata = serde_json::to_vec_pretty(&metadata)
            .with_context(|| format!("serializing metadata for scraped document {name}"))?;

        let dir = self.out_dir.join(&self.scraper_name);
        let dest = dir.join(&name);
        let metadata_dest = dest.with_extension("json");

        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("creating documents directory {}", dir.display()))?;
        tokio::fs::write(&dest, &content)
            .await
            .with_context(|| format!("writing scraped document to {}", dest.display()))?;
        tokio::fs::write(&metadata_dest, &metadata)
            .await
            .with_context(|| {
                format!(
                    "writing scraped document metadata to {}",
                    metadata_dest.display()
                )
            })?;

        tracing::debug!(
            target: "fyde::scrapers",
            document = %id,
            path = %dest.display(),
            "document saved locally (dev)"
        );

        Ok(id)
    }

    async fn get(&self, _id: Uuid) -> Result<Option<Document>> {
        Ok(None)
    }

    async fn thumbnail(&self, _id: Uuid) -> Result<Option<Thumbnail>> {
        Ok(None)
    }

    async fn list(&self, _offset: i64, _limit: i64) -> Result<Vec<Metadata>> {
        Ok(Vec::new())
    }

    async fn search(&self, _query: SearchQuery) -> Result<Vec<Metadata>> {
        Ok(Vec::new())
    }

    async fn search_facets(&self, _text: &str, _filters: &SearchFilters) -> Result<SearchFacets> {
        Ok(SearchFacets::default())
    }

    async fn similar(
        &self,
        _id: Uuid,
        _min_confidence: f32,
        _limit: i64,
    ) -> Result<Vec<SimilarDocument>> {
        Ok(Vec::new())
    }

    async fn update_metadata(&self, _metadata: Metadata) -> Result<()> {
        Ok(())
    }

    async fn move_document(&self, _id: Uuid, _folder_id: Option<Uuid>) -> Result<()> {
        Ok(())
    }

    async fn trash(&self, _id: Uuid) -> Result<()> {
        Ok(())
    }

    async fn restore(&self, _id: Uuid) -> Result<()> {
        Ok(())
    }

    async fn list_bin(&self) -> Result<Vec<TrashedDocument>> {
        Ok(Vec::new())
    }

    async fn delete_permanently(&self, _id: Uuid) -> Result<()> {
        Ok(())
    }

    async fn empty_bin(&self) -> Result<u32> {
        Ok(0)
    }

    async fn bin_retention(&self) -> Result<u16> {
        Ok(DEFAULT_BIN_RETENTION_DAYS)
    }

    async fn set_bin_retention(&self, _days: u16) -> Result<()> {
        Ok(())
    }

    async fn start_sync(&self) -> Result<()> {
        Ok(())
    }

    fn stop_sync(&self) {}

    fn sync_progress(&self) -> SyncProgress {
        SyncProgress::default()
    }

    fn indexing_model_error(&self) -> Option<ErrorCode> {
        None
    }
}

/// The metadata [`DevDocumentsClient::upload`] writes as JSON next to each
/// saved document: only what the caller set on the [`UploadRequest`], since
/// there is no parser (and so no transcript or classification) here.
/// Attributes are written as they're serialized everywhere else (`{"type":
/// "date", "value": "2026-01-31"}`).
#[derive(Debug, Serialize)]
struct DevMetadata<'a> {
    id: Uuid,
    original_name: &'a str,
    name: Option<&'a str>,
    issued_on: Option<&'a str>,
    attributes: &'a BTreeMap<String, Attribute>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upload_writes_raw_content_under_out_dir_scraper_name_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let client = DevDocumentsClient::new(out_dir.clone(), "didaxis");

        client
            .upload(UploadRequest::from_raw(
                "payslip.pdf",
                b"the pdf content".to_vec(),
            ))
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read(out_dir.join("didaxis").join("payslip.pdf"))
                .await
                .unwrap(),
            b"the pdf content"
        );
    }

    #[tokio::test]
    async fn upload_copies_the_file_at_path_under_out_dir_scraper_name_by_its_file_name() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let client = DevDocumentsClient::new(out_dir.clone(), "impots");

        let src_dir = tmp.path().join("src");
        tokio::fs::create_dir_all(&src_dir).await.unwrap();
        let src = src_dir.join("payslip.pdf");
        tokio::fs::write(&src, b"the pdf content").await.unwrap();

        client.upload(UploadRequest::from_path(&src)).await.unwrap();

        assert_eq!(
            tokio::fs::read(out_dir.join("impots").join("payslip.pdf"))
                .await
                .unwrap(),
            b"the pdf content"
        );
    }

    #[tokio::test]
    async fn upload_writes_the_request_metadata_as_json_next_to_the_document() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let client = DevDocumentsClient::new(out_dir.clone(), "didaxis");

        let mut request = UploadRequest::from_raw("payslip.pdf", b"the pdf content".to_vec());
        request.name = Some("Payslip January".to_string());
        let id = client.upload(request).await.unwrap();

        let json: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(out_dir.join("didaxis").join("payslip.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": id,
                "original_name": "payslip.pdf",
                "name": "Payslip January",
                "issued_on": null,
                "attributes": {},
            })
        );
    }

    #[tokio::test]
    async fn upload_writes_the_issue_date_and_attributes_given() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let client = DevDocumentsClient::new(out_dir.clone(), "didaxis");

        let mut request = UploadRequest::from_raw("payslip.pdf", b"the pdf content".to_vec());
        request.issued_on = Some("2026-01-31".to_string());
        request.attributes = BTreeMap::from([(
            "net_pay".to_string(),
            Attribute::Amount {
                minor_units: 215_050,
                currency: "EUR".to_string(),
            },
        )]);
        client.upload(request).await.unwrap();

        let json: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(out_dir.join("didaxis").join("payslip.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(json["issued_on"], "2026-01-31");
        assert_eq!(
            json["attributes"],
            serde_json::json!({
                "net_pay": {"type": "amount", "value": {"minor_units": 215050, "currency": "EUR"}},
            })
        );
    }

    #[tokio::test]
    async fn upload_refuses_an_issue_date_that_isnt_a_calendar_date_and_saves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let client = DevDocumentsClient::new(out_dir.clone(), "didaxis");

        let mut request = UploadRequest::from_raw("payslip.pdf", b"the pdf content".to_vec());
        request.issued_on = Some("31/01/2026".to_string());
        let err = client.upload(request).await.unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::InvalidAttribute, "{err}");
        assert!(!out_dir.join("didaxis").exists());
    }

    #[tokio::test]
    async fn upload_refuses_an_attribute_that_could_never_be_valid_and_saves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let client = DevDocumentsClient::new(out_dir.clone(), "didaxis");

        let mut request = UploadRequest::from_raw("payslip.pdf", b"the pdf content".to_vec());
        request.attributes =
            BTreeMap::from([("due_on".to_string(), Attribute::Date("soon".to_string()))]);
        let err = client.upload(request).await.unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::InvalidAttribute, "{err}");
        assert!(!out_dir.join("didaxis").exists());
    }
}
