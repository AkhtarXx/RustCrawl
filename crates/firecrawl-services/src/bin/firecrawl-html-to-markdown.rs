//! The HTML to Markdown service, a drop-in for `apps/go-html-to-md-service`.
//! The API and worker do not need it: they convert in-process with the same
//! code. It exists for other programs that call the Go service's HTTP API.

use std::time::Instant;

use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::rejection::BytesRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use firecrawl_scrape::markdown::convert_html;
use firecrawl_services::{env_number, init_tracing, serve};
use serde::Deserialize;
use serde_json::json;

const MAX_REQUEST_SIZE: usize = 150 * 1024 * 1024;

#[derive(Deserialize)]
struct ConvertRequest {
  #[serde(default)]
  html: String,
}

#[tokio::main]
async fn main() {
  init_tracing();
  if let Err(error) = serve(router(), env_number("PORT", 8080)).await {
    tracing::error!(%error, "Server stopped");
    std::process::exit(1);
  }
}

fn router() -> Router {
  Router::new()
    .route("/", get(index))
    .route("/health", get(health))
    .route("/convert", post(convert))
    .layer(DefaultBodyLimit::max(MAX_REQUEST_SIZE))
}

async fn index() -> Response {
  Json(json!({
    "service": "HTML to Markdown Converter",
    "version": "1.0.0",
    "description": "A service for converting HTML content to Markdown format",
    "endpoints": [
      "GET  /health - Health check endpoint",
      "POST /convert - Convert HTML to Markdown",
    ],
  }))
  .into_response()
}

async fn health() -> Response {
  Json(json!({
    "status": "healthy",
    "timestamp": chrono::Utc::now(),
    "service": "html-to-markdown",
  }))
  .into_response()
}

async fn convert(headers: HeaderMap, body: Result<Bytes, BytesRejection>) -> Response {
  let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
  // Nothing about a zero-data-retention request may reach the log.
  let zero_retention =
    header("x-zero-data-retention").is_some_and(|value| value.eq_ignore_ascii_case("true"));
  let request_id = header("x-request-id")
    .filter(|_| !zero_retention)
    .unwrap_or_default();

  let body = match body {
    Ok(body) => body,
    Err(rejection) => {
      return error(
        StatusCode::BAD_REQUEST,
        "Failed to read request body",
        &rejection.body_text(),
      );
    }
  };
  let request: ConvertRequest = match serde_json::from_slice(&body) {
    Ok(request) => request,
    Err(reason) => {
      return error(
        StatusCode::BAD_REQUEST,
        "Invalid JSON in request body",
        &reason.to_string(),
      );
    }
  };
  if request.html.is_empty() {
    return error(
      StatusCode::BAD_REQUEST,
      "HTML field is required",
      "The 'html' field cannot be empty",
    );
  }

  let started = Instant::now();
  let input_size = request.html.len();
  // A large page takes a while; health checks must still be answered.
  let converted = tokio::task::spawn_blocking(move || convert_html(&request.html)).await;
  let markdown = match converted {
    Ok(Ok(markdown)) => markdown,
    Ok(Err(reason)) => return conversion_failed(&reason.to_string()),
    Err(reason) => return conversion_failed(&reason.to_string()),
  };
  if !zero_retention {
    tracing::info!(
      request_id,
      duration_ms = started.elapsed().as_millis(),
      input_size,
      output_size = markdown.len(),
      "HTML to Markdown conversion completed"
    );
  }
  Json(json!({ "markdown": markdown, "success": true })).into_response()
}

fn conversion_failed(details: &str) -> Response {
  error(
    StatusCode::INTERNAL_SERVER_ERROR,
    "Failed to convert HTML to Markdown",
    details,
  )
}

fn error(status: StatusCode, message: &str, details: &str) -> Response {
  let body = json!({ "error": message, "details": details, "success": false });
  (status, Json(body)).into_response()
}
