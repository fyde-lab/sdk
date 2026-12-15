use async_trait::async_trait;
use uuid::Uuid;

use crate::{ErrorContext as _, Result};

use super::storage::Storage;
use super::store_client::StoreClient;
use super::{Icon, Service};

/// The default [`Service`] implementation: a read-through cache in front of
/// the injected `store` client, keeping every icon it sees in `storage`.
/// Since an icon never changes once created, a cached icon is served as is,
/// never revalidated.
pub(super) struct IconsClient<S: Storage> {
    store: Box<dyn StoreClient>,
    storage: S,
}

impl<S: Storage> IconsClient<S> {
    pub(super) fn new(store: impl StoreClient + 'static, storage: S) -> Self {
        Self {
            store: Box::new(store),
            storage,
        }
    }
}

#[async_trait]
impl<S: Storage> Service for IconsClient<S> {
    async fn fetch_icon(&self, id: Uuid) -> Result<Icon> {
        if let Some(icon) = self
            .storage
            .get(id)
            .await
            .with_context(|| format!("failed to look up icon {id} in the cache"))?
        {
            return Ok(icon);
        }

        let icon = self
            .store
            .fetch_icon(id)
            .await
            .with_context(|| format!("failed to fetch icon {id} from the store"))?;
        self.storage
            .save(&icon)
            .await
            .with_context(|| format!("failed to cache fetched icon {id}"))?;

        Ok(icon)
    }
}

#[cfg(test)]
mod tests {
    use mockall::predicate::eq;

    use super::*;
    use crate::domains::icons::FakeIcon;
    use crate::domains::icons::storage::MockStorage;
    use crate::domains::icons::store_client::MockStoreClient;

    #[tokio::test]
    async fn fetch_icon_serves_a_cached_icon_without_asking_the_store() {
        let icon = FakeIcon::new().build();
        let mut storage = MockStorage::new();
        let cached = icon.clone();
        storage
            .expect_get()
            .with(eq(icon.id()))
            .times(1)
            .return_once(move |_| Ok(Some(cached)));
        // No expectation on the store mock: any call panics.

        let fetched = IconsClient::new(MockStoreClient::new(), storage)
            .fetch_icon(icon.id())
            .await
            .unwrap();

        assert_eq!(fetched, icon);
    }

    #[tokio::test]
    async fn fetch_icon_fetches_and_caches_an_icon_missing_from_the_cache() {
        let icon = FakeIcon::new().build();
        let mut storage = MockStorage::new();
        storage
            .expect_get()
            .with(eq(icon.id()))
            .times(1)
            .return_once(|_| Ok(None));
        let cached = icon.clone();
        storage
            .expect_save()
            .withf(move |saved| *saved == cached)
            .times(1)
            .returning(|_| Ok(()));
        let mut store = MockStoreClient::new();
        let returned = icon.clone();
        store
            .expect_fetch_icon()
            .with(eq(icon.id()))
            .times(1)
            .return_once(move |_| Ok(returned));

        let fetched = IconsClient::new(store, storage)
            .fetch_icon(icon.id())
            .await
            .unwrap();

        assert_eq!(fetched, icon);
    }

    #[tokio::test]
    async fn fetch_icon_caches_nothing_when_the_store_fails() {
        let id = Uuid::new_v4();
        let mut storage = MockStorage::new();
        storage.expect_get().times(1).return_once(|_| Ok(None));
        storage.expect_save().never();
        let mut store = MockStoreClient::new();
        store
            .expect_fetch_icon()
            .times(1)
            .return_once(|_| Err(crate::ErrorKind::InvalidResponse("boom".to_string()).into()));

        let result = IconsClient::new(store, storage).fetch_icon(id).await;

        assert!(result.is_err());
    }
}
