-- Rebuilds `documents` with its large columns last: the document itself
-- (`content`) was its fourth column, before every column added since. SQLite
-- stores a row's columns in order, a large value spilling onto a chain of
-- overflow pages, so reading any column after `content` (`created_at`,
-- `type`, `folder_id`...) walked the whole file's chain. Searching, sorting
-- and counting documents thus read every matching document's file, which
-- made a search over a large vault take seconds. Now every metadata column
-- comes first, then `transcript` (long, but read with the metadata), then
-- `thumbnail`, then `content`.
--
-- SQLite can't reorder columns, hence a new table. Dropping `documents`
-- deletes its rows first, which cascades to `document_embeddings` (foreign
-- keys are on, and can't be turned off inside the migration's transaction),
-- so the embeddings are set aside and put back. That implicit delete fires
-- no trigger, so `documents_fts` and `documents_fts_rowid_map` (keyed by
-- document id) are kept as they are.
CREATE TABLE documents_new (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    original_name TEXT NOT NULL DEFAULT '',
    content_type TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    -- Hex-encoded SHA-256 checksum of the document's content, computed on
    -- upload and decrypted back out of its encrypted metadata on download.
    checksum TEXT NOT NULL DEFAULT '',
    type TEXT NOT NULL DEFAULT '',
    -- NULL for a document at the root, in "À classer".
    folder_id TEXT,
    attributes TEXT NOT NULL DEFAULT '{}',
    -- Plaintext transcript of the document's text, extracted on upload and
    -- decrypted back out of its encrypted metadata on download.
    transcript TEXT NOT NULL DEFAULT '',
    -- See `0026_add_thumbnail_to_documents`.
    thumbnail BLOB,
    -- Last: see above.
    content BLOB NOT NULL
);

INSERT INTO documents_new (
    id, name, original_name, content_type, created_at, checksum, type,
    folder_id, attributes, transcript, thumbnail, content
)
SELECT
    id, name, original_name, content_type, created_at, checksum, type,
    folder_id, attributes, transcript, thumbnail, content
FROM documents;

CREATE TEMP TABLE saved_document_embeddings AS SELECT * FROM document_embeddings;

DROP TABLE documents;
ALTER TABLE documents_new RENAME TO documents;

INSERT INTO document_embeddings (document_id, chunk, start, "end", model, vector)
SELECT document_id, chunk, start, "end", model, vector FROM saved_document_embeddings;
DROP TABLE saved_document_embeddings;

-- Dropped with the old table: as in `0016`, `0023` and `0026`.
CREATE INDEX documents_checksum ON documents (checksum);
CREATE INDEX documents_folder_id ON documents (folder_id);
CREATE INDEX documents_without_thumbnail ON documents (created_at, id)
WHERE thumbnail IS NULL;

-- Dropped with the old table: as in `0023` and `0026`.
CREATE TRIGGER documents_fts_after_insert AFTER INSERT ON documents BEGIN
    INSERT INTO documents_fts_rowid_map (document_id) VALUES (new.id);
    INSERT INTO documents_fts (rowid, name, original_name, transcript, type)
    VALUES (
        (SELECT rowid FROM documents_fts_rowid_map WHERE document_id = new.id),
        new.name, new.original_name, new.transcript, new.type
    );
END;

CREATE TRIGGER documents_fts_after_update
AFTER UPDATE OF name, original_name, transcript, type ON documents BEGIN
    UPDATE documents_fts
    SET name = new.name,
        original_name = new.original_name,
        transcript = new.transcript,
        type = new.type
    WHERE rowid = (SELECT rowid FROM documents_fts_rowid_map WHERE document_id = old.id);
END;

CREATE TRIGGER documents_fts_after_delete AFTER DELETE ON documents BEGIN
    DELETE FROM documents_fts
    WHERE rowid = (SELECT rowid FROM documents_fts_rowid_map WHERE document_id = old.id);
    DELETE FROM documents_fts_rowid_map WHERE document_id = old.id;
END;
