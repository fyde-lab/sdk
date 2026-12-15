use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use uuid::Uuid;

use crate::tools::store::Store;
use crate::{ErrorContext as _, Result};

use super::Icon;

/// The script store's icons (`/api/v1/icons/{id}`, the image's own bytes).
/// Knows nothing beyond building the domain [`Icon`]. Abstracted as a trait
/// so callers can be tested against [`MockStoreClient`] instead of a live
/// store.
#[cfg_attr(test, automock)]
#[async_trait]
pub(super) trait StoreClient: Send + Sync {
    /// Fetches the icon matching `id`.
    async fn fetch_icon(&self, id: Uuid) -> Result<Icon>;
}

/// The production [`StoreClient`], over HTTP.
pub(super) struct HttpStoreClient {
    store: Store,
}

impl HttpStoreClient {
    pub(super) fn new(store: Store) -> Self {
        Self { store }
    }
}

#[async_trait]
impl StoreClient for HttpStoreClient {
    async fn fetch_icon(&self, id: Uuid) -> Result<Icon> {
        let content = self
            .store
            .get_bytes(self.store.url(&format!("api/v1/icons/{id}"))?)
            .await
            .with_context(|| format!("failed to fetch icon {id} from the store"))?;
        Ok(Icon { id, content })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;
    use crate::tools::store::fake_store;

    #[tokio::test]
    async fn fetch_icon_reads_the_image() {
        let store = fake_store(vec![(
            "/api/v1/icons/0193a0b4-7c3e-7f00-8000-0000000000ff",
            200,
            "image/png",
            b"\x89PNG fake".to_vec(),
        )])
        .await;
        let id: Uuid = "0193a0b4-7c3e-7f00-8000-0000000000ff".parse().unwrap();

        let icon = HttpStoreClient::new(store).fetch_icon(id).await.unwrap();

        assert_eq!(icon.id(), id);
        assert_eq!(icon.content(), b"\x89PNG fake");
    }

    #[tokio::test]
    async fn fetch_icon_fails_for_an_icon_the_store_lacks() {
        let store = fake_store(Vec::new()).await;

        let err = HttpStoreClient::new(store)
            .fetch_icon(Uuid::now_v7())
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::NotFoundOnServer);
    }
}
