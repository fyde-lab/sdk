-- The documents cached on this device, in plaintext.
--
-- SQLite stores a row's columns in declaration order, a large value spilling
-- onto a chain of overflow pages, so reading a column declared after a large
-- one walks that whole chain. Every metadata column thus comes first, then
-- `transcript` (long, but read with the metadata), then `thumbnail`, and the
-- document itself, `content`, last: searching, sorting and counting
-- documents never read their files.
CREATE TABLE IF NOT EXISTS documents (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    -- The file name as originally uploaded, distinct from `name` (which can
    -- be renamed later).
    original_name TEXT NOT NULL DEFAULT '',
    content_type TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    -- Hex-encoded SHA-256 checksum of the document's content, computed on
    -- upload and decrypted back out of its encrypted metadata on download.
    checksum TEXT NOT NULL DEFAULT '',
    type TEXT NOT NULL DEFAULT '',
    -- NULL for a document at the root, in "À classer".
    folder_id TEXT,
    -- JSON-encoded map of a document's unstructured, typed attributes (see
    -- `Metadata::attributes`), since SQLite has no native map type.
    attributes TEXT NOT NULL DEFAULT '{}',
    -- The language the document is written in (`Metadata::language`, an
    -- ISO 639-1 code guessed from its transcript at upload), NULL when it
    -- couldn't be told.
    language TEXT,
    -- The date the document was issued on (`Metadata::issued_on`, an ISO
    -- 8601 `YYYY-MM-DD` date, so it sorts chronologically as plain text),
    -- NULL when it isn't known.
    issued_on TEXT,
    -- When it went to the bin, in Unix seconds (from the `DocumentTrashed`
    -- event's id), or NULL outside it. A document in the bin is left out of
    -- every listing, search, facet and similarity until it's restored, or
    -- deleted for good once it has been there longer than the account's
    -- retention (`bin_retention_days` in `settings`).
    trashed_at INTEGER,
    -- Plaintext transcript of the document's text, extracted on upload and
    -- decrypted back out of its encrypted metadata on download.
    transcript TEXT NOT NULL DEFAULT '',
    -- The document's first-page thumbnail, drawn in the background once it's
    -- cached: NULL until then, empty when its first page couldn't be drawn,
    -- else a PNG. Plaintext-derived like `content`, and wiped with its row.
    -- When the way thumbnails are drawn changes, a migration resets the
    -- column to NULL so every one is drawn again.
    thumbnail BLOB,
    -- Last: see above.
    content BLOB NOT NULL
);

-- Lets `upload` and the changelog consume job look a document up by the
-- checksum of its content, to detect one that's already cached locally.
CREATE INDEX IF NOT EXISTS documents_checksum ON documents (checksum);

CREATE INDEX IF NOT EXISTS documents_folder_id ON documents (folder_id);

-- Sorts and filters documents on the date they were issued on.
CREATE INDEX documents_issued_on ON documents (issued_on);

-- The documents still waiting for their thumbnail, newest first, without
-- scanning the table.
CREATE INDEX documents_without_thumbnail ON documents (created_at, id)
WHERE thumbnail IS NULL;

-- The documents in the bin, without scanning the table.
CREATE INDEX documents_trashed_at ON documents (trashed_at) WHERE trashed_at IS NOT NULL;
