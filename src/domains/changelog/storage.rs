use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use uuid::Uuid;

use crate::Result;

use super::models::{LoggedEntry, Writer};

/// Tracks the SDK's progress through the server's changelog (see
/// [`super::storage_settings::LocalCursorStorage`]): the cursor, so
/// the consume job ([`super::Service::start_consume_job`]) can resume from
/// where it left off across restarts instead of requiring the caller to
/// track an id itself; the last seq applied from each writer, so a replayed
/// event is recognised (see [`super::models::Stamp`]); the index of
/// consumed entries compaction plans from; and this device's own writer.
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

    /// The seq of the last event applied from `writer_id` (see
    /// [`Self::mark_applied`]), or `None` if none was.
    async fn last_seq(&self, writer_id: Uuid) -> Result<Option<u64>>;

    /// Records, in one transaction, that `entry` was applied as
    /// `writer_id`'s event `seq` (which [`Self::last_seq`] then returns)
    /// and adds it to the index [`Self::list_entries`] reads.
    async fn mark_applied(&self, entry: &LoggedEntry, writer_id: Uuid, seq: u64) -> Result<()>;

    /// Adds `entry`, skipped as a replay, to the index
    /// [`Self::list_entries`] reads, leaving its writer's last seq as it is.
    async fn mark_replayed(&self, entry: &LoggedEntry) -> Result<()>;

    /// Every entry recorded by [`Self::mark_applied`] or
    /// [`Self::mark_replayed`] and not removed since, in the order the
    /// server sent them (by id).
    async fn list_entries(&self) -> Result<Vec<LoggedEntry>>;

    /// Removes the entries `ids` from the index (ignoring unknown ones).
    async fn delete_entries(&self, ids: &[Uuid]) -> Result<()>;

    /// This device's writer, as [`Self::save_writer`] last saved it, or
    /// `None` before it ever published an event.
    async fn get_writer(&self) -> Result<Option<Writer>>;

    /// Persists `writer`.
    async fn save_writer(&self, writer: Writer) -> Result<()>;
}
