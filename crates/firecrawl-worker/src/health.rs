//! The worker's `/liveness` and `/metrics` endpoints, ported from
//! `apps/api/src/services/queue-worker.ts`.
//!
//! Ops endpoints bind to `WORKER_OPS_HOST` (default loopback `127.0.0.1`)
//! rather than the API `HOST`, so `HOST=0.0.0.0` in a container does not
//! expose metrics to the network. `WORKER_OPS_PORT` optionally overrides the
//! port, and `WORKER_OPS_TOKEN` requires `Authorization: Bearer <token>` on
//! `/metrics` (and on the reconciler's `/ready`). Liveness/readiness probe
//! results are cached briefly to keep repeated probes from hammering the
//! backend.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::WorkerState;

/// How long a worker liveness probe result is reused.
const LIVENESS_CACHE_TTL: Duration = Duration::from_secs(1);

/// Bind/auth settings for the worker and reconciler ops endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OpsEndpointConfig {
  /// `WORKER_OPS_HOST`, default `127.0.0.1`.
  pub host: String,
  /// `WORKER_OPS_PORT`, falling back to the role's existing port variable.
  pub port: Option<u16>,
  /// `WORKER_OPS_TOKEN`; when set, `/metrics` (and `/ready`) require it.
  pub token: Option<String>,
}

impl OpsEndpointConfig {
  pub(crate) fn from_env() -> Self {
    Self::from_lookup(|name| std::env::var(name).ok())
  }

  pub(crate) fn from_lookup<F>(lookup: F) -> Self
  where
    F: Fn(&str) -> Option<String>,
  {
    let get = |name: &str| {
      lookup(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    };
    Self {
      host: get("WORKER_OPS_HOST").unwrap_or_else(|| "127.0.0.1".to_string()),
      port: get("WORKER_OPS_PORT").and_then(|value| value.parse::<u16>().ok()),
      token: get("WORKER_OPS_TOKEN"),
    }
  }

  pub(crate) fn port_for(&self, fallback: u16) -> u16 {
    self.port.unwrap_or(fallback)
  }

  pub(crate) fn bind_address(&self, fallback_port: u16) -> (String, u16) {
    (self.host.clone(), self.port_for(fallback_port))
  }
}

/// Whether `host` only accepts loopback connections.
pub(crate) fn ops_host_is_loopback(host: &str) -> bool {
  host.eq_ignore_ascii_case("localhost")
    || host
      .trim_matches(|character| character == '[' || character == ']')
      .parse::<std::net::IpAddr>()
      .is_ok_and(|address| address.is_loopback())
}

/// Logs a warning when ops endpoints are exposed beyond loopback without a
/// token.
pub(crate) fn warn_if_ops_exposed(host: &str, token: Option<&str>) {
  if !ops_host_is_loopback(host) && token.map(str::trim).is_none_or(str::is_empty) {
    tracing::warn!(
      host,
      "Worker ops endpoints are bound to a non-loopback address without WORKER_OPS_TOKEN"
    );
  }
}

/// Extracts a bearer token from `Authorization`.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
  let value = headers
    .get(header::AUTHORIZATION)
    .and_then(|value| value.to_str().ok())?;
  match value.get(0..7) {
    Some(prefix) if prefix.eq_ignore_ascii_case("bearer ") => value.get(7..),
    _ => None,
  }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
  if a.len() != b.len() {
    return false;
  }
  a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Enforces `WORKER_OPS_TOKEN` when configured. `/health` and `/liveness` stay
/// unauthenticated and cheap; `/metrics` and the reconciler's `/ready` call
/// this before doing backend work.
pub(crate) fn authorize_ops(
  headers: &HeaderMap,
  expected: Option<&str>,
) -> Result<(), (StatusCode, &'static str)> {
  let Some(expected) = expected.map(str::trim).filter(|value| !value.is_empty()) else {
    return Ok(());
  };
  match bearer_token(headers) {
    Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
    _ => Err((StatusCode::UNAUTHORIZED, "Unauthorized")),
  }
}

struct LivenessServerState {
  worker: Arc<WorkerState>,
  token: Option<String>,
  cache: tokio::sync::Mutex<Option<(Instant, bool)>>,
}

/// Serves until the worker shuts down. A port that cannot be bound is logged
/// and the worker keeps processing jobs, like the original.
pub(crate) async fn serve(state: Arc<WorkerState>) {
  let ops = OpsEndpointConfig::from_env();
  warn_if_ops_exposed(&ops.host, ops.token.as_deref());
  let address = ops.bind_address(state.config.worker_port);
  let state = Arc::new(LivenessServerState {
    worker: state,
    token: ops.token,
    cache: tokio::sync::Mutex::new(None),
  });
  let router = Router::new()
    .route("/health", get(liveness))
    .route("/liveness", get(liveness))
    .route("/metrics", get(metrics_handler))
    .with_state(state);
  match tokio::net::TcpListener::bind(&address).await {
    Ok(listener) => {
      tracing::info!(host = %address.0, port = address.1, "Liveness endpoint is running");
      if let Err(error) = axum::serve(listener, router).await {
        tracing::error!(%error, "Liveness endpoint stopped");
      }
    }
    Err(error) => tracing::error!(%error, port = address.1, "Failed to start liveness endpoint"),
  }
}

/// Healthy while the worker can reach its queue's Redis. The result is cached
/// for [`LIVENESS_CACHE_TTL`] so frequent probes do not each run a Redis scan.
async fn liveness(State(state): State<Arc<LivenessServerState>>) -> (StatusCode, &'static str) {
  let mut cache = state.cache.lock().await;
  if let Some((checked_at, ok)) = *cache
    && checked_at.elapsed() < LIVENESS_CACHE_TTL
  {
    return if ok {
      (StatusCode::OK, "ok")
    } else {
      (StatusCode::SERVICE_UNAVAILABLE, "redis unreachable")
    };
  }
  let ok = match state.worker.store.active_crawls().await {
    Ok(_) => true,
    Err(error) => {
      tracing::warn!(%error, "Liveness check failed");
      false
    }
  };
  *cache = Some((Instant::now(), ok));
  if ok {
    (StatusCode::OK, "ok")
  } else {
    (StatusCode::SERVICE_UNAVAILABLE, "redis unreachable")
  }
}

async fn metrics_handler(
  State(state): State<Arc<LivenessServerState>>,
  headers: HeaderMap,
) -> Response {
  if let Err((status, message)) = authorize_ops(&headers, state.token.as_deref()) {
    return (status, message).into_response();
  }
  (
    [(
      header::CONTENT_TYPE,
      "text/plain; version=0.0.4; charset=utf-8",
    )],
    firecrawl_telemetry::render_prometheus(),
  )
    .into_response()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ops_config_defaults_to_loopback_and_reads_overrides() {
    let defaults = OpsEndpointConfig::from_lookup(|_| None::<String>);
    assert_eq!(defaults.host, "127.0.0.1");
    assert_eq!(defaults.port, None);
    assert_eq!(defaults.token, None);
    assert_eq!(defaults.bind_address(3005), ("127.0.0.1".to_string(), 3005));

    let configured = OpsEndpointConfig::from_lookup(|name| match name {
      "WORKER_OPS_HOST" => Some(" 0.0.0.0 ".to_string()),
      "WORKER_OPS_PORT" => Some("9090".to_string()),
      "WORKER_OPS_TOKEN" => Some(" ops-secret ".to_string()),
      _ => None,
    });
    assert_eq!(configured.host, "0.0.0.0");
    assert_eq!(configured.port, Some(9090));
    assert_eq!(configured.token.as_deref(), Some("ops-secret"));
    assert_eq!(configured.bind_address(3005), ("0.0.0.0".to_string(), 9090));
    assert!(ops_host_is_loopback("127.0.0.1"));
    assert!(ops_host_is_loopback("localhost"));
    assert!(ops_host_is_loopback("::1"));
    assert!(!ops_host_is_loopback("0.0.0.0"));
  }

  #[test]
  fn ops_token_auth_requires_a_matching_bearer() {
    let mut headers = HeaderMap::new();
    assert!(authorize_ops(&headers, None).is_ok());
    assert!(authorize_ops(&headers, Some("  ")).is_ok());
    assert_eq!(
      authorize_ops(&headers, Some("secret")).err(),
      Some((StatusCode::UNAUTHORIZED, "Unauthorized"))
    );
    headers.insert(
      header::AUTHORIZATION,
      axum::http::HeaderValue::from_static("Bearer wrong"),
    );
    assert!(authorize_ops(&headers, Some("secret")).is_err());
    headers.insert(
      header::AUTHORIZATION,
      axum::http::HeaderValue::from_static("Bearer secret"),
    );
    assert!(authorize_ops(&headers, Some("secret")).is_ok());
    headers.insert(
      header::AUTHORIZATION,
      axum::http::HeaderValue::from_static("bearer secret"),
    );
    assert!(authorize_ops(&headers, Some("secret")).is_ok());
  }
}
