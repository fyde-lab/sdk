-- The bin: a document there (`trashed_at` set, in Unix seconds, from the
-- `DocumentTrashed` event's id) is left out of every listing, search, facet
-- and similarity, until it's restored or deleted for good once it has been
-- there longer than the account's retention (`bin_retention_days` in
-- `settings`).
ALTER TABLE documents ADD COLUMN trashed_at INTEGER;

CREATE INDEX documents_trashed_at ON documents (trashed_at) WHERE trashed_at IS NOT NULL;

