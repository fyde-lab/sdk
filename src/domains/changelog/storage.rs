use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use uuid::Uuid;

use crate::Result;

use super::models::LoggedEntry;

/// Tracks the SDK's progress through the server's changelog (see
/// [`super::storage_settings::LocalCursorStorage`]): the cursor, so
/// the consume job ([`super::Service::start_consume_job`]) can resume from
/// where it left off across restarts instead of requiring the caller to
/// track an id itself; the last seq applied from each session, so a
/// replayed event is recognised (see [`super::models::Stamp`]); the index of
/// consumed entries compaction plans from; and this device's session id
/// and the last seq it handed out.
#[cfg_attr(test, automock)]
#[async_trait]
pub(crate) trait CursorStorage: Send + Sync {
    /// Returns the last cursor persisted by [`Self::save_cursor`], or
    /// [`Uuid::nil`] if the changelog has never been consumed — the id
    /// the consume job passes to `ConsumeSince` to mean "from the
    /// beginning".
    async fn get_cursor(&self) -> Result<Uuid>;

    /// Persists `id` as the cursor the consume job's next pass resumes
    /// from.
    async fn save_cursor(&self, id: Uuid) -> Result<()>;

    /// The seq of the last event applied from session `session_id` (see
    /// [`Self::mark_applied`]), or `None` if none was.
    async fn last_seq(&self, session_id: Uuid) -> Result<Option<u64>>;

    /// Records, in one transaction, that `entry` was applied as session
    /// `session_id`'s event `seq` (which [`Self::last_seq`] then returns)
    /// and adds it to the index [`Self::list_entries`] reads.
    async fn mark_applied(&self, entry: &LoggedEntry, session_id: Uuid, seq: u64) -> Result<()>;

    /// Adds `entry`, skipped as a replay, to the index
    /// [`Self::list_entries`] reads, leaving its session's last seq as it
    /// is.
    async fn mark_replayed(&self, entry: &LoggedEntry) -> Result<()>;

    /// Every entry recorded by [`Self::mark_applied`] or
    /// [`Self::mark_replayed`] and not removed since, in the order the
    /// server sent them (by id).
    async fn list_entries(&self) -> Result<Vec<LoggedEntry>>;

    /// Removes the entries `ids` from the index (ignoring unknown ones).
    async fn delete_entries(&self, ids: &[Uuid]) -> Result<()>;

    /// The last seq this device handed out to an event it publishes, as
    /// [`Self::save_last_sent_seq`] last saved it, or 0 before its first.
    /// Local state is wiped with the session it numbers events of, so a
    /// new session starts from 0 again.
    async fn last_sent_seq(&self) -> Result<u64>;

    /// Persists `seq` as the last seq this device handed out.
    async fn save_last_sent_seq(&self, seq: u64) -> Result<()>;
    /// The id of this device's session, as `users` saved it when the
    /// session opened, or `None` if it didn't (a session opened before it
    /// saved one).
    async fn session_id(&self) -> Result<Option<Uuid>>;
}
