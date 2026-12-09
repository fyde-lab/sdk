use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;

use crate::Result;

use super::AttributeDefinition;

/// Persists the user's own attribute definitions locally (the
/// `custom_attributes` table), as the changelog's consume job materializes
/// them. Only stores: every rule lives in `service.rs`.
#[cfg_attr(test, automock)]
#[async_trait]
pub(crate) trait Storage: Send + Sync {
    /// Every definition of the user's own, by name.
    async fn list_custom(&self) -> Result<Vec<AttributeDefinition>>;

    /// Saves `definition`, replacing the one saved under its name, if any.
    async fn save_custom(&self, definition: &AttributeDefinition) -> Result<()>;

    /// Deletes the definition saved under `name` (a no-op if there's none).
    async fn delete_custom(&self, name: &str) -> Result<()>;
}
