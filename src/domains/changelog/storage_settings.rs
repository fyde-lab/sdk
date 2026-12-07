use std::sync::Arc;

use async_trait::async_trait;
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use crate::domains::settings::Service as SettingsService;
use crate::domains::users::SESSION_ID_SETTING;
use crate::{Error, ErrorContext as _, ErrorKind, Result};

use super::models::{EventType, LoggedEntry};
use super::storage::CursorStorage;

/// The key under which the changelog consumption cursor is persisted in
/// the SDK's local settings store.
const CURSOR_KEY: &str = "changelog_cursor_id";

/// The key under which the last seq this device handed out to an event it
/// publishes is persisted in the SDK's local settings store.
const LAST_SENT_SEQ_KEY: &str = "changelog_last_sent_seq";

/// A [`CursorStorage`] keeping the cursor in the SDK's local settings store
/// (as its canonical UUID string representation), as well as the last seq
/// this device handed out (and reading its session id, which `users`
/// saves there), and each session's last applied seq and the
/// index of consumed entries in the local database's `changelog_sessions`
/// and `changelog_entries` tables.
pub(crate) struct LocalCursorStorage {
    settings: Arc<dyn SettingsService>,
    pool: SqlitePool,
}

impl LocalCursorStorage {
    pub(crate) fn new(settings: Arc<dyn SettingsService>, pool: SqlitePool) -> Self {
        Self { settings, pool }
    }
}

#[async_trait]
impl CursorStorage for LocalCursorStorage {
    async fn get_cursor(&self) -> Result<Uuid> {
        let value = self
            .settings
            .get(CURSOR_KEY)
            .await
            .context("failed to fetch changelog cursor from local settings")?;

        match value {
            Some(value) => Uuid::parse_str(&value).with_context(|| {
                format!("invalid changelog cursor {value:?} stored in local settings")
            }),
            None => Ok(Uuid::nil()),
        }
    }

    async fn save_cursor(&self, id: Uuid) -> Result<()> {
        self.settings
            .set(CURSOR_KEY, &id.to_string())
            .await
            .with_context(|| format!("failed to save changelog cursor {id} to local settings"))
    }

    async fn last_seq(&self, session_id: Uuid) -> Result<Option<u64>> {
        let seq: Option<i64> =
            sqlx::query_scalar("SELECT last_seq FROM changelog_sessions WHERE session_id = ?1")
                .bind(session_id.to_string())
                .fetch_optional(&self.pool)
                .await
                .with_context(|| {
                    format!("failed to read session {session_id}'s last applied seq locally")
                })?;

        Ok(seq.map(|seq| seq as u64))
    }

    async fn mark_applied(&self, entry: &LoggedEntry, session_id: Uuid, seq: u64) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("failed to begin recording an applied changelog event")?;
        sqlx::query(
            "INSERT INTO changelog_sessions (session_id, last_seq) VALUES (?1, ?2) \
             ON CONFLICT (session_id) DO UPDATE SET last_seq = excluded.last_seq",
        )
        .bind(session_id.to_string())
        .bind(seq as i64)
        .execute(&mut *transaction)
        .await
        .with_context(|| {
            format!("failed to save session {session_id}'s last applied seq locally")
        })?;
        insert_entry(&mut transaction, entry).await?;
        transaction
            .commit()
            .await
            .with_context(|| format!("failed to record changelog event {} as applied", entry.id))
    }

    async fn mark_replayed(&self, entry: &LoggedEntry) -> Result<()> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("failed to acquire a local database connection")?;
        insert_entry(&mut connection, entry).await
    }

    async fn list_entries(&self) -> Result<Vec<LoggedEntry>> {
        let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
            "SELECT id, subject_id, event_type, replay FROM changelog_entries ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .context("failed to list the consumed changelog entries")?;

        rows.into_iter()
            .map(|(id, subject_id, event_type, replay)| {
                Ok(LoggedEntry {
                    id: Uuid::parse_str(&id)
                        .with_context(|| format!("invalid changelog entry id {id:?}"))?,
                    subject_id: Uuid::parse_str(&subject_id).with_context(|| {
                        format!("invalid subject id {subject_id:?} of changelog entry {id}")
                    })?,
                    event_type: EventType::from_name(&event_type)
                        .ok_or_else(|| {
                            Error::from(ErrorKind::InvalidChangelogEvent(format!(
                                "unknown event type {event_type:?}"
                            )))
                        })
                        .with_context(|| format!("invalid changelog entry {id} stored locally"))?,
                    replay,
                })
            })
            .collect()
    }

    async fn delete_entries(&self, ids: &[Uuid]) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("failed to begin removing pruned changelog entries")?;
        for id in ids {
            sqlx::query("DELETE FROM changelog_entries WHERE id = ?1")
                .bind(id.to_string())
                .execute(&mut *transaction)
                .await
                .with_context(|| format!("failed to remove changelog entry {id} locally"))?;
        }
        transaction
            .commit()
            .await
            .context("failed to remove pruned changelog entries locally")
    }

    async fn last_sent_seq(&self) -> Result<u64> {
        let value =
            self.settings.get(LAST_SENT_SEQ_KEY).await.context(
                "failed to fetch this device's last sent changelog seq from local settings",
            )?;

        match value {
            Some(value) => value.parse().with_context(|| {
                format!("invalid last sent changelog seq {value:?} stored in local settings")
            }),
            None => Ok(0),
        }
    }

    async fn save_last_sent_seq(&self, seq: u64) -> Result<()> {
        self.settings
            .set(LAST_SENT_SEQ_KEY, &seq.to_string())
            .await
            .with_context(|| {
                format!(
                    "failed to save this device's last sent changelog seq {seq} to local settings"
                )
            })
    }

    async fn session_id(&self) -> Result<Option<Uuid>> {
        let value = self
            .settings
            .get(SESSION_ID_SETTING)
            .await
            .context("failed to fetch this device's session id from local settings")?;

        value
            .map(|value| {
                Uuid::parse_str(&value).with_context(|| {
                    format!("invalid session id {value:?} stored in local settings")
                })
            })
            .transpose()
    }
}

/// Adds `entry` to the `changelog_entries` index on `connection`.
async fn insert_entry(connection: &mut SqliteConnection, entry: &LoggedEntry) -> Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO changelog_entries (id, subject_id, event_type, replay) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(entry.id.to_string())
    .bind(entry.subject_id.to_string())
    .bind(entry.event_type.as_str())
    .bind(entry.replay)
    .execute(connection)
    .await
    .with_context(|| format!("failed to index changelog entry {} locally", entry.id))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;

    use crate::domains::settings::MockService as MockSettingsService;

    use super::*;

    async fn storage(settings: MockSettingsService) -> LocalCursorStorage {
        // A single connection, so all queries in a test hit the same
        // in-memory database rather than each getting its own.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();

        LocalCursorStorage::new(Arc::new(settings), pool)
    }

    fn logged(id: Uuid, event_type: EventType, replay: bool) -> LoggedEntry {
        LoggedEntry {
            id,
            subject_id: Uuid::now_v7(),
            event_type,
            replay,
        }
    }

    #[tokio::test]
    async fn last_seq_is_none_for_a_session_never_applied() {
        let storage = storage(MockSettingsService::new()).await;

        assert_eq!(storage.last_seq(Uuid::now_v7()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn mark_applied_sets_only_that_sessions_last_seq_and_indexes_the_entry() {
        let storage = storage(MockSettingsService::new()).await;
        let (session, other_session) = (Uuid::now_v7(), Uuid::now_v7());
        let first = logged(Uuid::now_v7(), EventType::DocumentUploaded, false);
        let second = logged(Uuid::now_v7(), EventType::DocumentRenamed, false);

        storage.mark_applied(&first, session, 1).await.unwrap();
        storage.mark_applied(&second, session, 4).await.unwrap();

        assert_eq!(storage.last_seq(session).await.unwrap(), Some(4));
        assert_eq!(storage.last_seq(other_session).await.unwrap(), None);
        assert_eq!(storage.list_entries().await.unwrap(), vec![first, second]);
    }

    #[tokio::test]
    async fn mark_replayed_indexes_the_entry_without_moving_its_sessions_seq() {
        let storage = storage(MockSettingsService::new()).await;
        let session = Uuid::now_v7();
        let applied = logged(Uuid::now_v7(), EventType::FolderCreated, false);
        let replayed = logged(Uuid::now_v7(), EventType::FolderCreated, true);
        storage.mark_applied(&applied, session, 2).await.unwrap();

        storage.mark_replayed(&replayed).await.unwrap();

        assert_eq!(storage.last_seq(session).await.unwrap(), Some(2));
        assert_eq!(
            storage.list_entries().await.unwrap(),
            vec![applied, replayed]
        );
    }

    #[tokio::test]
    async fn list_entries_orders_them_by_id_and_delete_entries_removes_only_those_named() {
        let storage = storage(MockSettingsService::new()).await;
        let base = Uuid::now_v7().as_u128();
        let entries: Vec<_> = (0..3)
            .map(|offset| {
                logged(
                    Uuid::from_u128(base + offset),
                    EventType::DocumentMoved,
                    false,
                )
            })
            .collect();
        for entry in entries.iter().rev() {
            storage.mark_replayed(entry).await.unwrap();
        }
        assert_eq!(storage.list_entries().await.unwrap(), entries);

        storage
            .delete_entries(&[entries[0].id, entries[2].id, Uuid::now_v7()])
            .await
            .unwrap();

        assert_eq!(storage.list_entries().await.unwrap(), vec![entries[1]]);
    }

    #[tokio::test]
    async fn session_id_reads_the_one_users_saved() {
        let session_id = Uuid::now_v7();
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == SESSION_ID_SETTING)
            .returning(move |_| Ok(Some(session_id.to_string())));

        let storage = storage(settings).await;

        assert_eq!(storage.session_id().await.unwrap(), Some(session_id));
    }

    #[tokio::test]
    async fn session_id_is_none_when_never_saved() {
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == SESSION_ID_SETTING)
            .returning(|_| Ok(None));

        let storage = storage(settings).await;

        assert_eq!(storage.session_id().await.unwrap(), None);
    }

    #[tokio::test]
    async fn session_id_fails_with_context_on_a_malformed_value() {
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == SESSION_ID_SETTING)
            .returning(|_| Ok(Some("not-a-uuid".to_string())));

        let storage = storage(settings).await;

        assert!(storage.session_id().await.unwrap_err().has_context());
    }

    #[tokio::test]
    async fn last_sent_seq_is_zero_when_never_saved() {
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == LAST_SENT_SEQ_KEY)
            .returning(|_| Ok(None));

        let storage = storage(settings).await;

        assert_eq!(storage.last_sent_seq().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn save_last_sent_seq_then_last_sent_seq_reads_it_back() {
        let saved = Arc::new(std::sync::Mutex::new(None::<String>));
        let mut settings = MockSettingsService::new();
        let saving = saved.clone();
        settings
            .expect_set()
            .withf(|key, _| key == LAST_SENT_SEQ_KEY)
            .times(1)
            .returning(move |_, value| {
                *saving.lock().unwrap() = Some(value.to_string());
                Ok(())
            });
        let reading = saved.clone();
        settings
            .expect_get()
            .withf(|key| key == LAST_SENT_SEQ_KEY)
            .returning(move |_| Ok(reading.lock().unwrap().clone()));
        let storage = storage(settings).await;

        storage.save_last_sent_seq(12).await.unwrap();

        assert_eq!(storage.last_sent_seq().await.unwrap(), 12);
    }

    #[tokio::test]
    async fn last_sent_seq_fails_with_context_on_a_malformed_value() {
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .returning(|_| Ok(Some("not-a-seq".to_string())));
        let storage = storage(settings).await;

        let err = storage.last_sent_seq().await.unwrap_err();

        assert!(err.has_context(), "missing context: {err}");
    }

    #[tokio::test]
    async fn get_cursor_defaults_to_nil_when_never_saved() {
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == CURSOR_KEY)
            .returning(|_| Ok(None));

        let storage = storage(settings).await;

        assert_eq!(storage.get_cursor().await.unwrap(), Uuid::nil());
    }

    #[tokio::test]
    async fn save_cursor_then_get_cursor_returns_the_saved_value() {
        let id = Uuid::now_v7();

        let mut settings = MockSettingsService::new();
        let expected_value = id.to_string();
        settings
            .expect_set()
            .withf(move |key, value| key == CURSOR_KEY && value == expected_value)
            .times(1)
            .returning(|_, _| Ok(()));
        let returned_value = id.to_string();
        settings
            .expect_get()
            .withf(|key| key == CURSOR_KEY)
            .returning(move |_| Ok(Some(returned_value.clone())));

        let storage = storage(settings).await;

        storage.save_cursor(id).await.unwrap();

        assert_eq!(storage.get_cursor().await.unwrap(), id);
    }

    #[tokio::test]
    async fn save_cursor_overwrites_a_previously_saved_value() {
        let (first, second) = (Uuid::now_v7(), Uuid::now_v7());

        let mut settings = MockSettingsService::new();
        settings
            .expect_set()
            .withf(|key, _| key == CURSOR_KEY)
            .times(2)
            .returning(|_, _| Ok(()));
        let returned_value = second.to_string();
        settings
            .expect_get()
            .withf(|key| key == CURSOR_KEY)
            .returning(move |_| Ok(Some(returned_value.clone())));

        let storage = storage(settings).await;

        storage.save_cursor(first).await.unwrap();
        storage.save_cursor(second).await.unwrap();

        assert_eq!(storage.get_cursor().await.unwrap(), second);
    }

    #[tokio::test]
    async fn get_cursor_rejects_a_non_uuid_stored_value() {
        let mut settings = MockSettingsService::new();
        settings
            .expect_get()
            .withf(|key| key == CURSOR_KEY)
            .returning(|_| Ok(Some("not-a-uuid".to_string())));

        let storage = storage(settings).await;

        assert!(storage.get_cursor().await.is_err());
    }
}
