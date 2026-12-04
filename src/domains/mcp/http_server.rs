//! Serves the local MCP server's tools (`tools.rs`) over MCP's Streamable
//! HTTP transport, on `127.0.0.1` only, to requests carrying its bearer
//! token. `rmcp` refuses a `Host` other than `127.0.0.1:<port>` or
//! `localhost:<port>` (DNS rebinding) and any `Origin` (a web page's
//! request: MCP clients send none).

use std::net::Ipv4Addr;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use subtle::ConstantTimeEq as _;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::tools::McpHandler;
use super::{Runner, RunningServer, Tools};
use crate::{ErrorContext as _, ErrorKind, Result};

/// The path MCP clients post to.
const MCP_PATH: &str = "/mcp";

/// The largest request body accepted: a document's base64 upload, up to
/// the largest the changelog takes (`changelog::MAX_EVENT_BYTES`, 4 MiB),
/// plus the JSON around it.
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

/// The [`Runner`] serving [`Tools`] over HTTP with `axum` and `rmcp`.
pub(super) struct HttpRunner {
    tools: Arc<dyn Tools>,
}

impl HttpRunner {
    pub(super) fn new(tools: Arc<dyn Tools>) -> Self {
        Self { tools }
    }
}

#[async_trait]
impl Runner for HttpRunner {
    async fn start(&self, port: u16, token: Zeroizing<String>) -> Result<RunningServer> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|source| ErrorKind::McpServerPortUnavailable { port, source })
            .with_context(|| format!("failed to listen on 127.0.0.1:{port}"))?;
        let port = listener
            .local_addr()
            .context("failed to read the local MCP server's address")?
            .port();
        let stop = CancellationToken::new();
        let app = router(self.tools.clone(), port, token, stop.child_token());
        let shutdown = stop.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
            {
                tracing::warn!("the local MCP server failed: {err}");
            }
        });
        Ok(RunningServer::new(port, stop, Some(task)))
    }
}

/// The MCP endpoint at [`MCP_PATH`], behind [`authorize`], for a server
/// listening on `port`, whose sessions end once `stop` is cancelled.
fn router(
    tools: Arc<dyn Tools>,
    port: u16,
    token: Zeroizing<String>,
    stop: CancellationToken,
) -> axum::Router {
    let handler = McpHandler::new(tools);
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts([format!("127.0.0.1:{port}"), format!("localhost:{port}")])
        .enforce_origin_validation()
        .with_max_request_body_bytes(MAX_REQUEST_BYTES)
        .with_cancellation_token(stop);
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let token = Arc::new(token);
    axum::Router::new()
        .nest_service(MCP_PATH, service)
        .layer(axum::middleware::from_fn(move |request, next| {
            let token = token.clone();
            async move { authorize(&token, request, next).await }
        }))
}

/// Passes `request` on only if it carries `token` as its bearer token,
/// compared in constant time, and answers 401 otherwise.
async fn authorize(token: &str, request: Request, next: Next) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match presented {
        Some(presented) if bool::from(presented.as_bytes().ct_eq(token.as_bytes())) => {
            next.run(request).await
        }
        _ => {
            tracing::warn!("the local MCP server refused a request without its token");
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use mockall::predicate::eq;
    use serde_json::{Value, json};

    use super::super::{FakeDocumentPage, MockTools};
    use super::*;
    use crate::ErrorCode;
    use crate::domains::documents::FakeMetadata;

    const TOKEN: &str = "0123456789abcdef";

    async fn start(tools: MockTools) -> RunningServer {
        HttpRunner::new(Arc::new(tools))
            .start(0, Zeroizing::new(TOKEN.into()))
            .await
            .unwrap()
    }

    fn client() -> reqwest::Client {
        crate::tools::http::client_builder().build().unwrap()
    }

    fn post(server: &RunningServer, body: &Value) -> reqwest::RequestBuilder {
        client()
            .post(format!("http://127.0.0.1:{}{MCP_PATH}", server.port()))
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(body)
    }

    fn initialize() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            },
        })
    }

    /// The JSON-RPC message a response carries, as JSON or as the last
    /// `data:` event of a stream.
    async fn message(response: reqwest::Response) -> Value {
        let body = response.text().await.unwrap();
        let json = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .rfind(|data| !data.is_empty())
            .unwrap_or(&body);
        serde_json::from_str(json).unwrap_or_else(|err| panic!("{err}: {body}"))
    }

    /// Opens an MCP session on `server`, returning its id.
    async fn open_session(server: &RunningServer) -> String {
        let response = post(server, &initialize())
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let session = response
            .headers()
            .get("mcp-session-id")
            .expect("a session id")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            message(response).await["result"]["serverInfo"]["name"],
            "fyde"
        );
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let response = post(server, &initialized)
            .bearer_auth(TOKEN)
            .header("mcp-session-id", &session)
            .header("mcp-protocol-version", "2025-06-18")
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        session
    }

    async fn call(server: &RunningServer, session: &str, method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params });
        let response = post(server, &request)
            .bearer_auth(TOKEN)
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", "2025-06-18")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        message(response).await
    }

    #[tokio::test]
    async fn it_serves_tools_to_a_client_with_the_token() {
        let metadata = FakeMetadata::new().with_name("EDF bill").build();
        let mut tools = MockTools::new();
        tools
            .expect_search()
            .withf(|search| search.text == "edf")
            .times(1)
            .return_once(move |_| {
                Ok(FakeDocumentPage::new()
                    .with_documents(vec![metadata])
                    .build())
            });
        let server = start(tools).await;
        let session = open_session(&server).await;

        let listed = call(&server, &session, "tools/list", json!({})).await;
        let called = call(
            &server,
            &session,
            "tools/call",
            json!({ "name": "search_documents", "arguments": { "text": "edf" } }),
        )
        .await;

        let names: Vec<_> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"search_documents"), "{names:?}");
        assert_eq!(
            called["result"]["structuredContent"]["documents"][0]["name"],
            "EDF bill"
        );
    }

    #[tokio::test]
    async fn it_refuses_a_request_without_the_token() {
        let server = start(MockTools::new()).await;

        let response = post(&server, &initialize()).send().await.unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
    }

    #[tokio::test]
    async fn it_refuses_a_wrong_token() {
        let server = start(MockTools::new()).await;

        for token in [
            "0123456789abcdee",
            "0123456789abcdef0",
            "",
            TOKEN.get(..8).unwrap(),
        ] {
            let response = post(&server, &initialize())
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{token:?}");
        }
        let basic = post(&server, &initialize())
            .header(header::AUTHORIZATION, format!("Basic {TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(basic.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn it_refuses_a_rebound_host() {
        let server = start(MockTools::new()).await;

        for host in [
            "evil.example".to_string(),
            format!("evil.example:{}", server.port()),
            format!("127.0.0.1:{}", server.port() ^ 1),
        ] {
            let response = post(&server, &initialize())
                .bearer_auth(TOKEN)
                .header(header::HOST, &host)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{host}");
        }
    }

    #[tokio::test]
    async fn it_accepts_localhost_as_the_host() {
        let server = start(MockTools::new()).await;

        let response = post(&server, &initialize())
            .bearer_auth(TOKEN)
            .header(header::HOST, format!("localhost:{}", server.port()))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn it_refuses_a_web_page() {
        let server = start(MockTools::new()).await;

        for origin in [
            "https://evil.example".to_string(),
            format!("http://127.0.0.1:{}", server.port()),
        ] {
            let response = post(&server, &initialize())
                .bearer_auth(TOKEN)
                .header(header::ORIGIN, &origin)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin}");
        }
    }

    #[tokio::test]
    async fn start_fails_on_a_port_taken() {
        let taken = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();

        let err = HttpRunner::new(Arc::new(MockTools::new()))
            .start(port, Zeroizing::new(TOKEN.into()))
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::McpServerPortUnavailable);
    }

    #[tokio::test]
    async fn stop_frees_the_port() {
        let server = start(MockTools::new()).await;
        let port = server.port();
        let session = open_session(&server).await;
        assert!(!session.is_empty());

        server.stop().await;

        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    }

    #[tokio::test]
    async fn search_documents_reaches_the_tools_with_its_arguments() {
        let mut tools = MockTools::new();
        tools
            .expect_search()
            .with(eq(super::super::DocumentSearch {
                text: "impots".into(),
                limit: Some(3),
                ..Default::default()
            }))
            .times(1)
            .return_once(|_| Ok(FakeDocumentPage::new().build()));
        let server = start(tools).await;
        let session = open_session(&server).await;

        let called = call(
            &server,
            &session,
            "tools/call",
            json!({ "name": "search_documents", "arguments": { "text": "impots", "limit": 3 } }),
        )
        .await;

        assert_ne!(called["result"]["isError"], true, "{called}");
    }
}
