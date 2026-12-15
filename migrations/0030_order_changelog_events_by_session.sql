-- The seq of the last event applied from each session
-- (`changelog::storage::CursorStorage::last_seq`): each event carries its
-- session's id and sequence number, encrypted with it, and this is what
-- tells a replay apart.
CREATE TABLE IF NOT EXISTS changelog_sessions (
    session_id TEXT PRIMARY KEY NOT NULL,
    last_seq INTEGER NOT NULL
) WITHOUT ROWID;

-- Every changelog entry consumed and not pruned since: what compaction
-- tells dead entries apart by. `event_type` is `EventType::as_str`.
-- `replay` is 1 for an entry skipped as a replay.
CREATE TABLE IF NOT EXISTS changelog_entries (
    id TEXT PRIMARY KEY NOT NULL,
    subject_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    replay INTEGER NOT NULL
) WITHOUT ROWID;
