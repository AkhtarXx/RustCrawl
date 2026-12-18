//! Model Context Protocol over Streamable HTTP (`/mcp`).
//!
//! The stdio server (`rustxng mcp`) serves one client per process. This module
//! mounts the same tools at `/mcp` on the HTTP listener so a remote agent can
//! reach them, with the session handling the protocol requires.
//!
//! Exposure is opt-in: `mcp.http = true` in the settings, because an MCP
//! endpoint hands an agent the same fetch capability as `read_page` and a
//! public instance should decide that deliberately. The endpoint still
//! validates destinations and honours robots.txt, and it is mounted on the
//! same listener as the rest of the API.

use axum::Router;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rmcp::transport::StreamableHttpService;
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use sha2::{Digest, Sha256};

use super::AppState;
use super::limiter::ClientAddr;
use crate::mcp::McpServer;

/// Path the MCP endpoint is mounted at.
pub const PATH: &str = "/mcp";

/// Build the router that serves MCP over Streamable HTTP.
///
/// `allowed_hosts` is the deployment's own authority list: the transport
/// refuses a `Host` header it was not told about, which is what keeps a
/// locally bound instance safe from DNS rebinding. An empty list keeps the
/// transport default (loopback only). `auth_token`, when set, additionally
/// requires `Authorization: Bearer <token>` on every request — the
/// endpoint hands a remote agent the same fetch capability as `read_page`,
/// so a public deployment must not answer anonymously.
pub fn router(state: AppState) -> Router {
    let settings = &state.searcher.settings;
    let mut config = StreamableHttpServerConfig::default();
    if !settings.mcp.allowed_hosts.is_empty() {
        config = config.with_allowed_hosts(settings.mcp.allowed_hosts.clone());
    }
    let searcher = state.searcher.clone();
    let service = StreamableHttpService::new(
        move || McpServer::new(searcher.clone()).map_err(std::io::Error::other),
        std::sync::Arc::new(LocalSessionManager::default()),
        config,
    );
    Router::new()
        .nest_service(PATH, service)
        .layer(axum::middleware::from_fn_with_state(state, protect))
}

/// Constant-time check so a wrong key's length or prefix leaks nothing through
/// response timing.
fn token_matches(header: &str, expected: &str) -> bool {
    let given = Sha256::digest(header.as_bytes());
    let want = Sha256::digest(format!("Bearer {expected}").as_bytes());
    given
        .iter()
        .zip(want.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

async fn protect(
    State(state): State<AppState>,
    peer: ClientAddr,
    request: Request,
    next: Next,
) -> Response {
    let response = if let Some(response) = super::handlers::limiter_response(
        &state,
        "json",
        state.limiter.check(peer.0, request.headers(), "json"),
    ) {
        response
    } else {
        let token = &state.settings().mcp.auth_token;
        let authorised = token.is_empty()
            || request
                .headers()
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| token_matches(value, token));
        if authorised {
            next.run(request).await
        } else {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                "Authorization: Bearer <token> is required",
            )
                .into_response()
        }
    };
    state
        .searcher
        .metrics
        .record_status(response.status().as_u16());
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use tower::ServiceExt as _;

    use crate::aggregator::Searcher;
    use crate::settings::{LimiterSettings, Settings};

    #[test]
    fn the_endpoint_path_is_stable() {
        assert_eq!(PATH, "/mcp");
    }

    #[test]
    fn the_bearer_check_accepts_only_the_exact_token() {
        assert!(token_matches("Bearer s3cret", "s3cret"));
        assert!(!token_matches("Bearer s3cre", "s3cret"));
        assert!(!token_matches("Bearer s3cret ", "s3cret"));
        assert!(!token_matches("bearer s3cret", "s3cret"));
        assert!(!token_matches("s3cret", "s3cret"));
        assert!(!token_matches("", "s3cret"));
        assert!(!token_matches(&"x".repeat(4096), "s3cret"));
    }

    fn test_settings() -> Settings {
        let mut settings = Settings::defaults();
        settings.search.wikipedia_index_path.clear();
        settings.search.local_index_path.clear();
        settings.engines.clear();
        settings.server.secret_key = "mcp-test".into();
        settings.mcp.http = true;
        settings
    }

    fn test_app(settings: Settings) -> (Router, AppState) {
        let searcher = Searcher::new(settings).unwrap();
        let state = AppState::new(searcher);
        (crate::web::router(state.clone()), state)
    }

    async fn initialize(app: &Router) -> Response {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }
        });
        app.clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(PATH)
                    .header("host", "127.0.0.1:29483")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn mcp_requests_are_rate_limited_and_counted() {
        let mut settings = test_settings();
        settings.server.limiter = LimiterSettings::Enabled(true);
        settings.server.limiter_max = 1;
        settings.server.limiter_window = 60;
        let (app, state) = test_app(settings);
        let before = state.searcher.metrics.snapshot();

        let first = initialize(&app).await;
        assert!(first.status().is_success(), "{}", first.status());
        let after_first = state.searcher.metrics.snapshot();
        assert_eq!(after_first.response_2xx, before.response_2xx + 1);

        let second = initialize(&app).await;
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        let after_second = state.searcher.metrics.snapshot();
        assert_eq!(after_second.response_4xx, before.response_4xx + 1);
        assert_eq!(state.limiter.stats().blocked, 1);
    }

    #[tokio::test]
    async fn mcp_auth_rejection_is_counted() {
        let mut settings = test_settings();
        settings.mcp.auth_token = "s3cret".into();
        let (app, state) = test_app(settings);
        let before = state.searcher.metrics.snapshot();
        let response = initialize(&app).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            state.searcher.metrics.snapshot().response_4xx,
            before.response_4xx + 1
        );
    }
}
