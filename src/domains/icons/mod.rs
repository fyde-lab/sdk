mod models;
mod service;
mod storage;
mod storage_sqlite;
mod store_client;

use std::sync::Arc;

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::Result;
use crate::tools::store::Store;

#[cfg(test)]
pub(crate) use models::FakeIcon;
pub use models::Icon;

/// The images the application shows for other entities (e.g. a script's
/// icon in a listing), served by the script store (`tools::store`) under
/// their own id, which those entities carry instead of the image. An icon
/// never changes once created, so this service caches every icon it
/// fetches in the local database for good: an icon is only ever
/// downloaded once per device.
#[cfg_attr(test, automock)]
#[async_trait]
pub trait Service: Send + Sync {
    /// The icon matching `id`: from the local cache if it's there,
    /// otherwise fetched from the store and cached.
    async fn fetch_icon(&self, id: Uuid) -> Result<Icon>;
}

/// Initializes the icons service: fetches icons from `store` and caches
/// them in the local SQLite database (`pool`).
pub(crate) fn init(store: Store, pool: SqlitePool) -> Arc<dyn Service> {
    Arc::new(service::IconsClient::new(
        store_client::HttpStoreClient::new(store),
        storage_sqlite::SqliteStorage::new(pool),
    ))
}
