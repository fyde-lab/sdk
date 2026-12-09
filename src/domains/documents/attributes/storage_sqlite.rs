use std::str::FromStr as _;

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::{ErrorContext as _, Result};

use super::storage::Storage;
use super::{AttributeDefinition, AttributeType};

/// A [`Storage`] backed by the SDK's local SQLite database (the
/// `custom_attributes` table).
pub(crate) struct SqliteStorage {
    pool: SqlitePool,
}

impl SqliteStorage {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Storage for SqliteStorage {
    async fn list_custom(&self) -> Result<Vec<AttributeDefinition>> {
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT name, type, description FROM custom_attributes ORDER BY name")
                .fetch_all(&self.pool)
                .await
                .context("failed to list custom attributes from local database")?;

        rows.into_iter()
            .map(|(name, r#type, description)| {
                let r#type = AttributeType::from_str(&r#type).with_context(|| {
                    format!("failed to read the type of custom attribute {name:?}")
                })?;
                Ok(AttributeDefinition {
                    name,
                    r#type,
                    description,
                    is_default: false,
                })
            })
            .collect()
    }

    async fn save_custom(&self, definition: &AttributeDefinition) -> Result<()> {
        sqlx::query(
            "INSERT INTO custom_attributes (name, type, description) VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET
                 type = excluded.type,
                 description = excluded.description",
        )
        .bind(&definition.name)
        .bind(definition.r#type.as_str())
        .bind(&definition.description)
        .execute(&self.pool)
        .await
        .with_context(|| {
            format!(
                "failed to save custom attribute {:?} to local database",
                definition.name
            )
        })?;

        Ok(())
    }

    async fn delete_custom(&self, name: &str) -> Result<()> {
        sqlx::query("DELETE FROM custom_attributes WHERE name = ?1")
            .bind(name)
            .execute(&self.pool)
            .await
            .with_context(|| {
                format!("failed to delete custom attribute {name:?} from local database")
            })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::SqlitePoolOptions;

    use super::*;
    use crate::domains::documents::attributes::FakeAttributeDefinition;

    async fn setup() -> SqliteStorage {
        // A single connection, so all queries in a test hit the same
        // in-memory database rather than each getting its own.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();

        sqlx::migrate!().run(&pool).await.unwrap();

        SqliteStorage::new(pool)
    }

    #[tokio::test]
    async fn list_custom_is_empty_until_one_is_saved() {
        let storage = setup().await;

        assert!(storage.list_custom().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn saved_definitions_are_listed_by_name() {
        let storage = setup().await;
        let warranty = FakeAttributeDefinition::new()
            .with_name("warranty_end")
            .with_type(AttributeType::Date)
            .with_description("When the warranty ends")
            .build();
        let mileage = FakeAttributeDefinition::new()
            .with_name("mileage")
            .with_type(AttributeType::Integer)
            .build();

        storage.save_custom(&warranty).await.unwrap();
        storage.save_custom(&mileage).await.unwrap();

        assert_eq!(
            storage.list_custom().await.unwrap(),
            vec![mileage, warranty]
        );
    }

    #[tokio::test]
    async fn save_custom_replaces_the_definition_under_the_same_name() {
        let storage = setup().await;
        let before = FakeAttributeDefinition::new()
            .with_name("warranty_end")
            .with_type(AttributeType::String)
            .build();
        let after = FakeAttributeDefinition::new()
            .with_name("warranty_end")
            .with_type(AttributeType::Date)
            .with_description("When the warranty ends")
            .build();

        storage.save_custom(&before).await.unwrap();
        storage.save_custom(&after).await.unwrap();

        assert_eq!(storage.list_custom().await.unwrap(), vec![after]);
    }

    #[tokio::test]
    async fn delete_custom_deletes_only_that_name_and_ignores_an_unknown_one() {
        let storage = setup().await;
        let kept = FakeAttributeDefinition::new().with_name("mileage").build();
        storage
            .save_custom(
                &FakeAttributeDefinition::new()
                    .with_name("warranty_end")
                    .build(),
            )
            .await
            .unwrap();
        storage.save_custom(&kept).await.unwrap();

        storage.delete_custom("warranty_end").await.unwrap();
        storage.delete_custom("never_defined").await.unwrap();

        assert_eq!(storage.list_custom().await.unwrap(), vec![kept]);
    }

    #[tokio::test]
    async fn list_custom_fails_with_context_on_an_unknown_type() {
        let storage = setup().await;
        // Bypasses the table's CHECK, as a row written by a newer SDK with
        // another type would.
        sqlx::query("PRAGMA ignore_check_constraints = ON")
            .execute(&storage.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO custom_attributes (name, type, description) VALUES ('odd', 'money', '')",
        )
        .execute(&storage.pool)
        .await
        .unwrap();

        let err = storage.list_custom().await.unwrap_err();

        assert!(err.has_context());
    }
}
