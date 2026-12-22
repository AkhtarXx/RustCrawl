//! The browser service, a drop-in for `apps/playwright-service-ts`: same
//! routes, bodies and environment variables, driving Chrome from Rust.

use std::sync::Arc;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use firecrawl_scrape::browser_service::{BrowserError, BrowserRequest, BrowserService};
use firecrawl_services::{env_number, init_tracing, serve};
use firecrawl_types::Config;
use firecrawl_types::net::redact_url;
use serde_json::json;

#[tokio::main]
async fn main() {
  init_tracing();
  let block_media = std::env::var("BLOCK_MEDIA").is_ok_and(|v| v.eq_ignore_ascii_case("true"));
  let max_pages = env_number("MAX_CONCURRENT_PAGES", 10);
  let service = match BrowserService::new(&Config::from_env(), max_pages, block_media) {
    Ok(service) => Arc::new(service),
    Err(error) => {
      tracing::error!(error, "Failed to start server");
      std::process::exit(1);
    }
  };
  // The first request should not pay for starting Chrome.
  if let Err(error) = service.check_health().await {
    tracing::error!(error, "Failed to start the browser");
    std::process::exit(1);
  }
  let router = Router::new()
    .route("/health", get(health))
    .route("/scrape", post(scrape))
    .with_state(Arc::clone(&service));
  let served = serve(router, env_number("PORT", 3003)).await;
  service.shutdown().await;
  if let Err(error) = served {
    tracing::error!(%error, "Server stopped");
    std::process::exit(1);
  }
}

async fn health(State(service): State<Arc<BrowserService>>) -> Response {
  match service.check_health().await {
    Ok(()) => Json(json!({
      "status": "healthy",
      "maxConcurrentPages": service.max_pages(),
      "activePages": service.active_pages(),
      "capabilities": service.capabilities(),
    }))
    .into_response(),
    Err(error) => {
      tracing::error!(error, "Health check failed");
      let body = json!({ "status": "unhealthy", "error": error });
      (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
    }
  }
}

async fn scrape(
  State(service): State<Arc<BrowserService>>,
  body: Result<Json<BrowserRequest>, JsonRejection>,
) -> Response {
  let request = match body {
    Ok(Json(request)) => request,
    Err(rejection) => return error(StatusCode::BAD_REQUEST, &rejection.body_text()),
  };
  let url = redact_url(request.url.as_deref().unwrap_or_default());
  match service.scrape(&request).await {
    Ok(page) => {
      tracing::info!(url, status = page.page_status_code, "Scrape finished");
      Json(page).into_response()
    }
    Err(BrowserError::BadRequest(message)) => error(StatusCode::BAD_REQUEST, message),
    Err(BrowserError::Capacity) => (
      [(axum::http::header::RETRY_AFTER, "1")],
      error(
        StatusCode::SERVICE_UNAVAILABLE,
        "The browser queue is at capacity.",
      ),
    )
      .into_response(),
    Err(BrowserError::Timeout) => error(
      StatusCode::GATEWAY_TIMEOUT,
      "The browser did not finish in time.",
    ),
    Err(BrowserError::Failed(reason)) => {
      tracing::error!(url, reason, "Scrape error");
      error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "An error occurred while fetching the page.",
      )
    }
    Err(BrowserError::Action(reason)) => {
      tracing::warn!(url, reason, "Browser action failed");
      (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
          "error": "Action(s) failed to complete.",
          "code": "BROWSER_ACTION_FAILED",
        })),
      )
        .into_response()
    }
  }
}

fn error(status: StatusCode, message: &str) -> Response {
  (status, Json(json!({ "error": message }))).into_response()
}
