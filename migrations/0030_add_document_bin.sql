-- The bin: a document there (`trashed_at` set, in Unix seconds, from the
-- `DocumentTrashed` event's id) is left out of every listing, search, facet
-- and similarity, until it's restored or deleted for good once it has been
-- there longer than the account's retention.
ALTER TABLE documents ADD COLUMN trashed_at INTEGER;

CREATE INDEX documents_trashed_at ON documents (trashed_at) WHERE trashed_at IS NOT NULL;

-- How many days documents stay in the bin (`BinRetentionChanged`): at most
-- one row, none until the account changes it from the default.
CREATE TABLE bin_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    retention_days INTEGER NOT NULL
);
