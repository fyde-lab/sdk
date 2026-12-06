use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use uuid::Uuid;

use crate::Result;

use super::{Document, DocumentEmbeddings, FacetCount, Metadata, SearchFilters, SearchOrder};

/// A document field [`Storage::count_documents_by`] can count values of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FacetField {
    /// The folder a document is directly in: its id, or [`UNFILED`] for
    /// none.
    Folder,
    Type,
    ContentType,
}

/// The value [`Storage::count_documents_by`] counts documents with no
/// folder under, for [`FacetField::Folder`].
pub(crate) const UNFILED: &str = "unfiled";

/// The thumbnail stored for a cached document (see
/// [`Storage::get_thumbnail`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StoredThumbnail {
    /// None stored yet.
    Missing,
    /// The bytes last stored by [`Storage::set_thumbnail`].
    Stored(Vec<u8>),
}

/// Caches documents, unencrypted, locally, with their embeddings.
/// Implementations are injected into [`super::service::DocumentsClient`]
/// (to read cached documents back), [`super::service::DocumentIndexer`] (to
/// cache documents materialized from consumed events),
/// `changelog::ChangelogClient` (to spot duplicates and apply the bin's
/// events) and `folders`' `FolderApplier` (to move a deleted folder's
/// documents, or put them in the bin) at construction.
#[cfg_attr(test, automock)]
#[async_trait]
pub(crate) trait Storage: Send + Sync {
    /// Persists a document as-is, unencrypted, with `embeddings` as its
    /// embeddings: both or neither.
    async fn save_document(
        &self,
        document: &Document,
        embeddings: &DocumentEmbeddings,
    ) -> Result<()>;

    /// Fetches a document previously saved locally by [`Self::save_document`],
    /// or `None` if it doesn't exist.
    async fn get_document(&self, id: Uuid) -> Result<Option<Document>>;

    /// Returns the id of a document previously saved locally by
    /// [`Self::save_document`] whose content has the given hex-encoded
    /// SHA-256 `checksum`, or `None` if there's none.
    async fn find_document_by_checksum(&self, checksum: &str) -> Result<Option<Uuid>>;

    /// Lists the metadata of documents previously saved locally by
    /// [`Self::save_document`], ordered oldest first, skipping `offset` and
    /// returning at most `limit`. Never loads their content.
    async fn list_documents(&self, offset: i64, limit: i64) -> Result<Vec<Metadata>>;

    /// Lists the metadata of documents previously saved locally by
    /// [`Self::save_document`] that match every one of `terms` (each as a case- and
    /// accent-insensitive prefix of a word in any searchable field — all of
    /// them when `terms` is empty) and every one of `filters`, in `order`,
    /// skipping `offset` and returning at most `limit`. Never loads their
    /// content.
    async fn search_documents(
        &self,
        terms: &[String],
        filters: &SearchFilters,
        order: SearchOrder,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<Metadata>>;

    /// Counts, per distinct non-empty value of `field`, how many documents
    /// [`Self::search_documents`] would match for `terms` and `filters`,
    /// most common first (ties by value). Each value is that field's
    /// canonical string form (e.g. [`super::DocumentType::as_str`]).
    async fn count_documents_by(
        &self,
        terms: &[String],
        filters: &SearchFilters,
        field: FacetField,
    ) -> Result<Vec<FacetCount<String>>>;

    /// The oldest and newest `created_at` among the documents
    /// [`Self::search_documents`] would match for `terms` and `filters`, or
    /// `None` if it would match none.
    async fn created_at_range(
        &self,
        terms: &[String],
        filters: &SearchFilters,
    ) -> Result<Option<(i64, i64)>>;

    /// The ids of the documents [`Self::search_documents`] would match for
    /// `terms` (at least one) and `filters`, best `bm25` match first (the
    /// order [`SearchOrder::Relevance`] lists them in), at most `limit`.
    async fn rank_by_terms(
        &self,
        terms: &[String],
        filters: &SearchFilters,
        limit: usize,
    ) -> Result<Vec<Uuid>>;

    /// The ids of the documents matching every one of `filters` that have
    /// embeddings from `model`, each with its best chunk's cosine similarity
    /// to `query`, most similar first (ties by id), at most `limit`.
    async fn rank_by_similarity(
        &self,
        query: &[f32],
        model: &str,
        filters: &SearchFilters,
        limit: usize,
    ) -> Result<Vec<(Uuid, f32)>>;

    /// One entry per document directly in one of `folders` that has
    /// embeddings from `model`: its folder, with its best chunk's cosine
    /// similarity to `query`, in no particular order. Never loads their
    /// content.
    async fn similarity_by_folder(
        &self,
        query: &[f32],
        model: &str,
        folders: &[Uuid],
    ) -> Result<Vec<(Uuid, f32)>>;

    /// The vectors of the document `id`'s chunks embedded by `model`, in
    /// chunk order: none if it has none from `model`, or doesn't exist.
    async fn get_embedding_vectors(&self, id: Uuid, model: &str) -> Result<Vec<Vec<f32>>>;

    /// The metadata of every document among `ids` previously saved locally
    /// by [`Self::save_document`], in no particular order, skipping ids with
    /// no document. Never loads their content.
    async fn get_metadatas(&self, ids: &[Uuid]) -> Result<Vec<Metadata>>;

    /// Like [`Self::count_documents_by`], over the documents among `ids`.
    async fn count_documents_among(
        &self,
        ids: &[Uuid],
        field: FacetField,
    ) -> Result<Vec<FacetCount<String>>>;

    /// Like [`Self::created_at_range`], over the documents among `ids`.
    async fn created_at_range_among(&self, ids: &[Uuid]) -> Result<Option<(i64, i64)>>;

    /// Fetches the metadata of a document previously saved locally by
    /// [`Self::save_document`], or `None` if it doesn't exist. Never loads
    /// its content.
    async fn get_metadata(&self, id: Uuid) -> Result<Option<Metadata>>;

    /// Replaces the metadata of the document `id`, leaving its content
    /// untouched, and its embeddings with `embeddings` when given: all or
    /// nothing. Does nothing if no document with `id` was previously saved
    /// locally and no `embeddings` are given (they'd have no document to
    /// belong to, so fail).
    async fn update_metadata(
        &self,
        id: Uuid,
        metadata: &Metadata,
        embeddings: Option<DocumentEmbeddings>,
    ) -> Result<()>;

    /// Deletes the document `id` previously saved locally by
    /// [`Self::save_document`], with its embeddings. Does nothing if there's
    /// none.
    async fn delete_document(&self, id: Uuid) -> Result<()>;

    /// Moves every document directly in one of `folders` to `to` (`None`
    /// for the root), locally only.
    async fn move_folder_documents(&self, folders: &[Uuid], to: Option<Uuid>) -> Result<()>;

    /// Puts every document directly in one of `folders` that isn't in the
    /// bin yet in it, as of `trashed_at` (Unix seconds), locally only.
    async fn trash_folder_documents(&self, folders: &[Uuid], trashed_at: i64) -> Result<()>;

    /// Puts the document `id` in the bin as of `trashed_at` (Unix seconds).
    /// Does nothing if there's none, or it's in the bin already (it keeps
    /// the time it went there).
    async fn trash_document(&self, id: Uuid, trashed_at: i64) -> Result<()>;

    /// Takes the document `id` out of the bin. Does nothing if there's none,
    /// or it isn't in the bin.
    async fn restore_document(&self, id: Uuid) -> Result<()>;

    /// The metadata of every document in the bin, each with the time it
    /// went there, most recently trashed first (ties by id). Never loads
    /// their content.
    async fn list_trashed(&self) -> Result<Vec<(Metadata, i64)>>;

    /// The ids of the documents that went to the bin at or before `cutoff`
    /// (Unix seconds), oldest first.
    async fn trashed_before(&self, cutoff: i64) -> Result<Vec<Uuid>>;

    /// How many days documents stay in the bin, as last set by
    /// [`Self::set_bin_retention`], or `None` if it never was.
    async fn bin_retention(&self) -> Result<Option<u16>>;

    /// Saves how many days documents stay in the bin.
    async fn set_bin_retention(&self, days: u16) -> Result<()>;

    /// The ids of at most `limit` documents previously saved locally by
    /// [`Self::save_document`] with no thumbnail stored by
    /// [`Self::set_thumbnail`] yet, newest first (ties by id).
    async fn documents_without_thumbnail(&self, limit: i64) -> Result<Vec<Uuid>>;

    /// Stores `thumbnail` as the document `id`'s, replacing any. Does
    /// nothing if no document `id` was previously saved locally.
    async fn set_thumbnail(&self, id: Uuid, thumbnail: &[u8]) -> Result<()>;

    /// The thumbnail stored for the document `id`, or `None` if no document
    /// `id` was previously saved locally. Never loads its content.
    async fn get_thumbnail(&self, id: Uuid) -> Result<Option<StoredThumbnail>>;
}
