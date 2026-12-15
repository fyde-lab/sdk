//! The connection to the script store (fyde-lab/store), where the SDK lists
//! and fetches scripts and their icons ([`crate::ClientConfig::store_url`]).
//! Its `/api/v1/` reads are unauthenticated JSON (icons are their own
//! bytes), so this only builds URLs and checks answers: what they mean is
//! the `scripts` and `icons` domains' business.

use std::time::Duration;

use reqwest::Url;

use crate::{ErrorContext as _, ErrorKind, Result};

/// How long a store request may take, from connecting to the last byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A handle on the script store: its base URL and the `reqwest` client every
/// request goes through. Cheap to clone (the client is shared).
#[derive(Clone)]
pub(crate) struct Store {
    client: reqwest::Client,
    /// Always ends with `/`, so joining a relative path keeps any path the
    /// store is served under.
    base: Url,
}

impl Store {
    /// A store at `url`, an `http://` or `https://` base URL (e.g.
    /// `https://store.fyde.fr`), possibly with a path the store is served
    /// under. Connects to nothing yet.
    pub(crate) fn new(url: &str) -> Result<Self> {
        let mut base = Url::parse(url)
            .map_err(|err| ErrorKind::InvalidEndpoint(format!("invalid store url: {err}")))?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host().is_none()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(ErrorKind::InvalidEndpoint(format!(
                "invalid store url {url:?}: expected an http:// or https:// base url"
            ))
            .into());
        }
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let client = super::http::client_builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(ErrorKind::Store)
            .context("failed to build the store's http client")?;
        Ok(Self { client, base })
    }

    /// `path` (relative, e.g. `api/v1/scripts`) under the store's base URL.
    pub(crate) fn url(&self, path: &str) -> Result<Url> {
        self.base
            .join(path)
            .map_err(|err| {
                ErrorKind::InvalidEndpoint(format!("invalid store path {path:?}: {err}"))
            })
            .context("failed to build a store url")
    }

    /// GETs `url`, failing unless the store answers with a success status.
    pub(crate) async fn get(&self, url: Url) -> Result<reqwest::Response> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| ErrorKind::Store(err.without_url()))
            .context("failed to reach the store")?;
        let status = response.status();
        if !status.is_success() {
            return Err(ErrorKind::StoreStatus(status.as_u16()).into());
        }
        Ok(response)
    }

    /// GETs `url` and decodes its JSON body.
    pub(crate) async fn get_json<T: serde::de::DeserializeOwned>(&self, url: Url) -> Result<T> {
        self.get(url)
            .await?
            .json()
            .await
            .map_err(|err| ErrorKind::Store(err.without_url()))
            .context("failed to read the store's answer")
    }

    /// GETs `url` and returns its body.
    pub(crate) async fn get_bytes(&self, url: Url) -> Result<Vec<u8>> {
        self.get(url)
            .await?
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|err| ErrorKind::Store(err.without_url()))
            .context("failed to read the store's answer")
    }
}

/// A local HTTP server standing in for the store in adapter tests: answers
/// each GET path in `routes` with its status, content type and body, and
/// anything else with a 404.
#[cfg(test)]
pub(crate) async fn fake_store(routes: Vec<(&'static str, u16, &'static str, Vec<u8>)>) -> Store {
    use axum::body::Body;
    use axum::http::{Request, Response, StatusCode, header};

    let routes = std::sync::Arc::new(routes);
    let app = axum::Router::new().fallback(move |request: Request<Body>| {
        let routes = routes.clone();
        async move {
            let path = request.uri().path().to_string();
            match routes.iter().find(|(route, ..)| *route == path) {
                Some((_, status, content_type, body)) => Response::builder()
                    .status(*status)
                    .header(header::CONTENT_TYPE, *content_type)
                    .body(Body::from(body.clone()))
                    .unwrap(),
                None => Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::empty())
                    .unwrap(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Store::new(&format!("http://{address}")).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    #[test]
    fn new_accepts_http_and_https_base_urls_only() {
        Store::new("http://127.0.0.1:40060").unwrap();
        Store::new("https://store.example").unwrap();

        for url in [
            "",
            "store.example",
            "ftp://store.example",
            "https://store.example/?a=b",
            "https://store.example/#top",
        ] {
            assert_eq!(
                Store::new(url).err().map(|err| err.code()),
                Some(ErrorCode::InvalidServerUrl),
                "{url:?}"
            );
        }
    }

    #[test]
    fn url_joins_under_the_base_path() {
        assert_eq!(
            Store::new("https://example.com/store")
                .unwrap()
                .url("api/v1/scripts")
                .unwrap()
                .as_str(),
            "https://example.com/store/api/v1/scripts"
        );
        assert_eq!(
            Store::new("https://example.com")
                .unwrap()
                .url("api/v1/scripts")
                .unwrap()
                .as_str(),
            "https://example.com/api/v1/scripts"
        );
    }

    #[tokio::test]
    async fn get_fails_on_an_error_status() {
        let store = fake_store(vec![("/gone", 404, "text/plain", Vec::new())]).await;

        let err = store.get(store.url("gone").unwrap()).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::NotFoundOnServer);
    }

    #[tokio::test]
    async fn get_fails_as_unreachable_without_a_store() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let store = Store::new(&format!("http://127.0.0.1:{port}")).unwrap();

        let err = store.get(store.url("x").unwrap()).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::ServerUnreachable);
    }
}
