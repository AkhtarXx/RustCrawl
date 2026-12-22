//! The worker's `/liveness` and `/metrics` endpoints on `WORKER_PORT`, ported
//! from `apps/api/src/services/queue-worker.ts`.

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;

use crate::WorkerState;

/// Serves until the worker shuts down. A port that cannot be bound is logged
/// and the worker keeps processing jobs, like the original.
pub(crate) async fn serve(state: Arc<WorkerState>) {
  let address = (state.config.host.clone(), state.config.worker_port);
  let router = Router::new()
    .route("/health", get(liveness))
    .route("/liveness", get(liveness))
    .route(
      "/metrics",
      get(|| async { firecrawl_telemetry::render_prometheus() }),
    )
    .with_state(state);
  match tokio::net::TcpListener::bind(&address).await {
    Ok(listener) => {
      tracing::info!(port = address.1, "Liveness endpoint is running");
      if let Err(error) = axum::serve(listener, router).await {
        tracing::error!(%error, "Liveness endpoint stopped");
      }
    }
    Err(error) => tracing::error!(%error, port = address.1, "Failed to start liveness endpoint"),
  }
}

/// Healthy while the worker can reach its queue's Redis.
async fn liveness(State(state): State<Arc<WorkerState>>) -> (StatusCode, &'static str) {
  match state.store.active_crawls().await {
    Ok(_) => (StatusCode::OK, "ok"),
    Err(error) => {
      tracing::warn!(%error, "Liveness check failed");
      (StatusCode::SERVICE_UNAVAILABLE, "redis unreachable")
    }
  }
}
