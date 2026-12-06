-- Events are no longer chained by the server or recognised by digest: the
-- server names the session that recorded each one, each carries that
-- session's sequence number, encrypted with it, and the last seq applied
-- from each session is what tells a replay apart.
DROP TABLE IF EXISTS applied_changelog_events;

-- The seq of the last event applied from each session
-- (`changelog::storage::CursorStorage::last_seq`).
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
