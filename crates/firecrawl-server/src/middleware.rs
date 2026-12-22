//! Request middleware and the error catcher, ported from
//! `apps/api/src/routes/shared.ts` (`authMiddleware`, `validateJobIdParam`,
//! `requestTimingMiddleware` and `wrap`) plus the
//! refusal shapes pinned by the original's tests
//! (`__tests__/snips/v2/auth-denied.test.ts`, `lib/admin-auth.ts`).
//!
//! The original's `wrap()` catches controller rejections and funnels them
//! through the express error middleware in `index.ts`, which renders the
//! `ErrorResponse` JSON. The Rust port uses the axum equivalent: handlers
//! return `Result<impl IntoResponse, ApiError>` and [`ApiError::into_response`]
//! is the one place an error becomes an HTTP response.

use std::time::Instant;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json, Response};
use firecrawl_types::error::ErrorCode;
use firecrawl_types::net::redact_url;
use firecrawl_types::{Config, ScrapeFailure};
use uuid::Uuid;

use crate::responses::ErrorResponse;
use crate::state::AppState;

// ---------------------------------------------------------------------------
// Bearer auth, ported from the original's fixed-key check plus the
// `bearerToken`/`secretsMatch` helpers in `lib/admin-auth.ts`.
// ---------------------------------------------------------------------------

/// Extracts the bearer token like `bearerToken` in `lib/admin-auth.ts`: the
/// `Authorization` header must start with `bearer ` (case-insensitive).
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
  let value = headers
    .get(header::AUTHORIZATION)
    .and_then(|value| value.to_str().ok())?;
  match value.get(0..7) {
    Some(prefix) if prefix.eq_ignore_ascii_case("bearer ") => value.get(7..),
    _ => None,
  }
}

/// Constant-time byte comparison, ported from `constant_time_eq` in
/// `apps/local/src/serve.rs` (the original uses `crypto.timingSafeEqual`).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
  if a.len() != b.len() {
    return false;
  }
  a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `secretsMatch` from `lib/admin-auth.ts`: a missing or empty expected secret
/// never matches.
pub fn secrets_match(provided: Option<&str>, expected: Option<&str>) -> bool {
  match (provided, expected) {
    (Some(provided), Some(expected)) => {
      let trimmed = expected.trim();
      !trimmed.is_empty() && constant_time_eq(provided.as_bytes(), trimmed.as_bytes())
    }
    _ => false,
  }
}

/// The v2 auth check. When `TEST_API_KEY` is configured the request must
/// carry `Authorization: Bearer <key>`; refusals keep the original bodies
/// ("Unauthorized: Token missing" / "Unauthorized: Invalid token"). When no
/// key is configured every request is admitted under team `"bypass"`, like
/// the original's `openAuth()` and the local server's keyless routes.
pub fn check_auth(config: &Config, headers: &HeaderMap) -> Result<(), ApiError> {
  let Some(expected) = config
    .test_api_key
    .as_deref()
    .filter(|key| !key.trim().is_empty())
  else {
    return Ok(());
  };
  match bearer_token(headers) {
    None => Err(ApiError::Plain {
      status: StatusCode::UNAUTHORIZED,
      message: "Unauthorized: Token missing".to_string(),
    }),
    Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
    Some(_) => Err(ApiError::Plain {
      status: StatusCode::UNAUTHORIZED,
      message: "Unauthorized: Invalid token".to_string(),
    }),
  }
}

/// The main Redis connection manager (`REDIS_URL`), shared by the
/// idempotency key claim and admin health/status reads.
static MAIN_REDIS: tokio::sync::OnceCell<Option<redis::aio::ConnectionManager>> =
  tokio::sync::OnceCell::const_new();

pub async fn main_redis(config: &Config) -> Option<&'static redis::aio::ConnectionManager> {
  MAIN_REDIS
    .get_or_init(|| async {
      let url = config.redis_url.as_deref()?;
      match open_redis(url).await {
        Ok(manager) => Some(manager),
        Err(error) => {
          tracing::warn!(%error, url = redact_url(url), "main Redis unavailable");
          None
        }
      }
    })
    .await
    .as_ref()
}

const REDIS_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn open_redis(url: &str) -> Result<redis::aio::ConnectionManager, redis::RedisError> {
  // A request is waiting for this, so do not sit through every reconnect try.
  match tokio::time::timeout(REDIS_OPEN_TIMEOUT, firecrawl_queue::connect_redis(url)).await {
    Ok(connected) => connected,
    Err(_) => Err(redis::RedisError::from(std::io::Error::from(
      std::io::ErrorKind::TimedOut,
    ))),
  }
}

// ---------------------------------------------------------------------------
// The auth middleware itself. Self-hosted upstream limits nothing (`openAuth`
// and `noLimits` in `service/defaults.ts`), so neither does this.
// ---------------------------------------------------------------------------

/// The auth middleware of the v2 routes.
pub async fn auth_mw(
  State(state): State<std::sync::Arc<AppState>>,
  req: Request,
  next: Next,
) -> Response {
  if let Err(error) = check_auth(&state.config, req.headers()) {
    tracing::warn!(
      method = %req.method(),
      path = req.uri().path(),
      "Auth denied"
    );
    return error.into_response();
  }
  next.run(req).await
}

/// Admin key middleware, ported from `adminAuth` in `lib/admin-auth.ts`:
/// `Authorization: Bearer` must match `BULL_AUTH_KEY` (or
/// `BULL_AUTH_KEY_PREVIOUS` during a key rotation) or the request gets the
/// original's 401 body.
pub async fn admin_auth_mw(
  State(state): State<std::sync::Arc<AppState>>,
  req: Request,
  next: Next,
) -> Response {
  let provided = bearer_token(req.headers());
  let matched = secrets_match(provided, state.config.bull_auth_key.as_deref())
    || secrets_match(provided, state.config.bull_auth_key_previous.as_deref());
  if !matched {
    return ApiError::Plain {
      status: StatusCode::UNAUTHORIZED,
      message: "Unauthorized".to_string(),
    }
    .into_response();
  }
  next.run(req).await
}

/// Response extension set by [`scrape_failure_response`] for a `SiteError`
/// whose browser error code is a proxy failure — the port of
/// `markErrorForMetrics` in `http-metrics.ts` (which tags the response so the
/// timing middleware can label it `SCRAPE_SITE_ERROR_PROXY`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProxySiteError;

/// The `route` label for a request, ported from `getMatchedRoutePattern` in
/// `http-metrics.ts`: the matched route template, with axum's `{param}`
/// spelling normalized to the original's Express `:param` labels. Requests
/// that matched no route share the single `unmatched` label.
fn http_route_label(matched: Option<&str>) -> String {
  let Some(matched) = matched else {
    return "unmatched".to_string();
  };
  matched
    .split('/')
    .map(|segment| {
      segment
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .map_or_else(|| segment.to_string(), |name| format!(":{name}"))
    })
    .collect::<Vec<_>>()
    .join("/")
}

/// `getErrorMetricCode`'s body inspection: the non-empty `code` field of the
/// JSON error envelope, if the body carries one.
fn body_error_code(body: &[u8]) -> Option<String> {
  let value: serde_json::Value = serde_json::from_slice(body).ok()?;
  value
    .get("code")
    .and_then(serde_json::Value::as_str)
    .filter(|code| !code.is_empty())
    .map(str::to_string)
}

/// Error responses are generated JSON envelopes; this bound only protects the
/// middleware from buffering an unexpectedly huge body.
const MAX_METRIC_ERROR_BODY_BYTES: usize = 1024 * 1024;

/// Request timing middleware, ported from
/// `requestTimingMiddleware("v2")` in `routes/shared.ts`. Records the
/// `http_request_duration_seconds` histogram for every response and, for
/// status 400+, the `http_request_errors_total` counter with the bounded
/// `code` label from the response body (or the proxy-site-error marker). The
/// original only logs successful responses (error paths log themselves); the
/// port keeps that behavior and logs the same fields.
pub async fn request_timing(req: Request, next: Next) -> Response {
  let start = Instant::now();
  let method = req.method().clone();
  let path = req.uri().path().to_string();
  // The route pattern, never the raw path: ids would make every request its
  // own time series.
  let route = http_route_label(
    req
      .extensions()
      .get::<axum::extract::MatchedPath>()
      .map(|route| route.as_str()),
  );
  let mut response = next.run(req).await;
  let status = response.status().as_u16();
  let mut error_code = None;
  if status >= 400 {
    let proxy_site_error = response.extensions().get::<ProxySiteError>().is_some();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_METRIC_ERROR_BODY_BYTES)
      .await
      .unwrap_or_default();
    let body_code = body_error_code(&bytes);
    error_code = Some(firecrawl_telemetry::error_metric_code(
      proxy_site_error,
      body_code.as_deref(),
    ));
    response = Response::from_parts(parts, axum::body::Body::from(bytes));
  }
  firecrawl_telemetry::record_http_request(
    "v2",
    method.as_str(),
    &route,
    status,
    start.elapsed().as_secs_f64(),
    error_code.as_deref(),
  );
  if status < 400 {
    let request_time_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(
      version = "v2",
      method = %method,
      path = %path,
      status_code = status,
      request_time_ms,
      "v2 request completed"
    );
  }
  response
}

/// The idempotency-key claim, ported from `idempotencyMiddleware` in
/// `routes/shared.ts` plus `redisIdempotency` in `service/defaults.ts`: an
/// atomic `SET NX EX` scoped by team, 24h TTL. `Ok(false)` means the key was
/// already used.
pub async fn claim_idempotency(
  config: &Config,
  key: &str,
  team_id: &str,
) -> Result<bool, ApiError> {
  let Some(manager) = main_redis(config).await else {
    // The original propagates the missing Redis connection as a 500 through
    // the error middleware.
    return Err(ApiError::Internal {
      message: error_contact(&Uuid::now_v7().to_string()),
    });
  };
  let redis_key = format!("idempotency:{team_id}:{key}");
  let mut connection = manager.clone();
  let result: Option<String> = redis::cmd("SET")
    .arg(&redis_key)
    .arg("1")
    .arg("EX")
    .arg(24 * 60 * 60)
    .arg("NX")
    .query_async(&mut connection)
    .await
    .map_err(|error| {
      tracing::error!(%error, "idempotency claim failed");
      ApiError::Internal {
        message: error_contact(&Uuid::now_v7().to_string()),
      }
    })?;
  Ok(result.as_deref() == Some("OK"))
}

/// `validateJobIdParam` from `routes/shared.ts`. The original accepts any
/// UUID; this port requires the uuidv7 format every job id is created with
/// (see CONVENTIONS.md), keeping the original response body.
pub fn valid_job_id(raw: &str) -> Result<Uuid, ApiError> {
  match Uuid::parse_str(raw) {
    Ok(id) if id.get_version_num() == 7 => Ok(id),
    _ => Err(ApiError::Plain {
      status: StatusCode::BAD_REQUEST,
      message: "Invalid job ID format. Job ID must be a valid UUID.".to_string(),
    }),
  }
}

/// `logsMessages().errorContact(errorId)` from `service/defaults.ts` — the
/// self-host wording of the generic 500 message.
pub fn error_contact(error_id: &str) -> String {
  format!("An error occurred. Please check your logs for more details. Error ID: {error_id}")
}

// ---------------------------------------------------------------------------
// ApiError: the `wrap`-equivalent. One type, one `IntoResponse`.
// ---------------------------------------------------------------------------

/// Every failure a handler can produce, rendered into the original
/// `ErrorResponse` JSON by [`IntoResponse`].
#[derive(Debug)]
pub enum ApiError {
  /// A scrape-pipeline failure rendered with the status table of
  /// `controllers/v2/scrape.ts` (via `getErrorHttpResponse` plus the
  /// per-code cases).
  Scrape {
    failure: ScrapeFailure,
    job_id: Option<String>,
  },
  /// 400 with `code: "BAD_REQUEST"` (the zod failure shape of `index.ts`).
  BadRequest { message: String },
  /// 400 with `code: "BAD_REQUEST_INVALID_JSON"` (the body-parser
  /// `SyntaxError` branch of `index.ts`).
  InvalidJson,
  /// A plain `{success:false, error}` body at the given status, used where
  /// the original responds without a code (401/403/404/409, the job-id 400).
  Plain { status: StatusCode, message: String },
  /// A `{success:false, error, jobId}` body at the given status, used where
  /// the original responds without a code but names the job (the crawl
  /// prompt-failure and prompt-option 400s of `controllers/v2/crawl.ts`).
  PlainWithJob {
    status: StatusCode,
    message: String,
    job_id: String,
  },
  /// A `{success:false, code, error}` body at the given status, used by the
  /// parse endpoints whose bodies carry endpoint-specific codes
  /// (`PARSE_UNSUPPORTED_OPTIONS`, `UNSUPPORTED_FILE_TYPE`,
  /// `PARSE_UPLOAD_UNPARSED_LIMIT_REACHED`, `PARSE_UPLOAD_REF_SECRET_MISSING`,
  /// the storage-guard `NOT_FOUND` and the uploadRef `FORBIDDEN`).
  Coded {
    status: StatusCode,
    code: &'static str,
    message: String,
  },
  /// 500 with `code: "UNKNOWN_ERROR"` and the self-host contact message.
  Internal { message: String },
}

impl From<ScrapeFailure> for ApiError {
  fn from(failure: ScrapeFailure) -> Self {
    Self::Scrape {
      failure,
      job_id: None,
    }
  }
}

impl From<JsonRejection> for ApiError {
  fn from(rejection: JsonRejection) -> Self {
    // The original distinguishes malformed JSON (body-parser SyntaxError ->
    // BAD_REQUEST_INVALID_JSON) from other body problems (zod -> BAD_REQUEST).
    if matches!(rejection, JsonRejection::JsonSyntaxError(_)) {
      Self::InvalidJson
    } else if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
      Self::Plain {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        message: "Request body is too large".to_string(),
      }
    } else {
      Self::BadRequest {
        message: rejection.body_text(),
      }
    }
  }
}

impl IntoResponse for ApiError {
  fn into_response(self) -> Response {
    match &self {
      Self::Scrape { failure, job_id } => scrape_failure_response(failure, job_id.clone()),
      Self::BadRequest { message } => (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse {
          code: Some("BAD_REQUEST".to_string()),
          error: message.clone(),
          ..ErrorResponse::plain(String::new())
        }),
      )
        .into_response(),
      Self::InvalidJson => (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse {
          code: Some("BAD_REQUEST_INVALID_JSON".to_string()),
          error: "Bad request, malformed JSON".to_string(),
          ..ErrorResponse::plain(String::new())
        }),
      )
        .into_response(),
      Self::Plain { status, message } => {
        (*status, Json(ErrorResponse::plain(message.clone()))).into_response()
      }
      Self::PlainWithJob {
        status,
        message,
        job_id,
      } => (
        *status,
        Json(ErrorResponse {
          error: message.clone(),
          job_id: Some(job_id.clone()),
          ..ErrorResponse::plain(String::new())
        }),
      )
        .into_response(),
      Self::Coded {
        status,
        code,
        message,
      } => (
        *status,
        Json(ErrorResponse {
          code: Some(code.to_string()),
          error: message.clone(),
          ..ErrorResponse::plain(String::new())
        }),
      )
        .into_response(),
      Self::Internal { message } => (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
          code: Some("UNKNOWN_ERROR".to_string()),
          error: message.clone(),
          ..ErrorResponse::plain(String::new())
        }),
      )
        .into_response(),
    }
  }
}

/// Renders a [`ScrapeFailure`] exactly like the error paths of
/// `controllers/v2/scrape.ts`: `getErrorHttpResponse` (the `httpStatus` each
/// error class declares, plus its extra response fields) first, then the
/// per-code table (DNS -> 200, actions-not-supported -> 400, unsupported site
/// and prompt injection -> 403, JSON too large -> 400, timeouts -> 408 with
/// the large-PDF `details` and `Retry-After`), then 408/500. Non-transportable
/// failures (control signals that escaped the pipeline) render as the
/// original's `UNKNOWN_ERROR` + contact message.
pub fn scrape_failure_response(failure: &ScrapeFailure, job_id: Option<String>) -> Response {
  let message = failure.message();
  let code = failure.code().map(|code| code.as_str().to_string());

  if let Some(status) = failure.http_status() {
    let mut body = ErrorResponse {
      code: code.clone(),
      error: message,
      job_id: job_id.clone(),
      ..ErrorResponse::plain(String::new())
    };
    // `httpResponseFields` of the original error classes: the agent index
    // refusal carries its sponsor status and login URL.
    if matches!(failure, ScrapeFailure::AgentIndexOnly) {
      body.sponsor_status = Some("pending".to_string());
      body.login_url = Some("https://firecrawl.dev/signin".to_string());
    }
    let mut response = render_status(status, body);
    mark_proxy_site_error(failure, &mut response);
    if matches!(failure, ScrapeFailure::CapacityExceeded) {
      response.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("1"),
      );
    }
    return response;
  }

  if code.is_none() {
    let error_id = Uuid::now_v7().to_string();
    tracing::error!(error_id, ?job_id, ?failure, "Scrape failed unexpectedly");
    return (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(ErrorResponse {
        code: Some("UNKNOWN_ERROR".to_string()),
        error: error_contact(&error_id),
        job_id,
        ..ErrorResponse::plain(String::new())
      }),
    )
      .into_response();
  }

  let status: u16 = match failure.code() {
    Some(ErrorCode::ScrapeDnsResolutionError) => 200,
    Some(ErrorCode::ScrapeMarkdownNotAvailable) => 422,
    Some(ErrorCode::ScrapeActionsNotSupported) => 400,
    Some(ErrorCode::UnsupportedSite) => 403,
    Some(ErrorCode::ScrapePromptInjectionDetected) => 403,
    Some(ErrorCode::ScrapeJsonContentTooLarge) => 400,
    Some(ErrorCode::ScrapeTimeout | ErrorCode::ConcurrencyQueueTimeout) => 408,
    Some(ErrorCode::MapTimeout) => 408,
    _ => 500,
  };

  // Large-PDF timeouts that keep processing server-side carry structured
  // retry guidance: `details` plus a standard Retry-After header.
  let (details, retry_after) = match failure {
    ScrapeFailure::Timeout {
      processing: Some(processing),
    } => (
      serde_json::to_value(processing).ok(),
      Some(processing.retry_after_seconds),
    ),
    _ => (None, None),
  };

  let body = ErrorResponse {
    code,
    error: message,
    details,
    retry_after_seconds: retry_after,
    job_id,
    ..ErrorResponse::plain(String::new())
  };
  let mut response = render_status(status, body);
  mark_proxy_site_error(failure, &mut response);
  if let Some(retry_after) = retry_after
    && let Ok(value) = retry_after.to_string().parse()
  {
    response.headers_mut().insert(header::RETRY_AFTER, value);
  }
  response
}

/// Marks a `SiteError` whose browser error code is a proxy failure so the
/// request-timing middleware labels its error counter
/// `SCRAPE_SITE_ERROR_PROXY`, matching `markErrorForMetrics` in
/// `http-metrics.ts` / `isProxyErrorCode` in `scraper/scrapeURL/error.ts`.
fn mark_proxy_site_error(failure: &ScrapeFailure, response: &mut Response) {
  if let ScrapeFailure::Site { error_code, .. } = failure
    && matches!(
      error_code.as_str(),
      "ERR_TUNNEL_CONNECTION_FAILED" | "ERR_PROXY_CONNECTION_FAILED"
    )
  {
    response.extensions_mut().insert(ProxySiteError);
  }
}

/// A `u16` status rendered with the JSON body; unknown statuses degrade to
/// 500 like the original's fallback.
fn render_status(status: u16, body: ErrorResponse) -> Response {
  match StatusCode::from_u16(status) {
    Ok(status) => (status, Json(body)).into_response(),
    Err(_) => (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(ErrorResponse {
        code: Some("UNKNOWN_ERROR".to_string()),
        error: body.error,
        job_id: body.job_id,
        ..ErrorResponse::plain(String::new())
      }),
    )
      .into_response(),
  }
}

/// A JSON body extractor whose rejections render as the original's
/// `ErrorResponse` instead of axum's plain-text rejections — the Rust
/// equivalent of `index.ts`'s body-parser/zod error handling. Based on the
/// `AppJson` pattern from the axum error-handling example.
#[derive(Debug)]
pub struct AppJson<T>(pub T);

impl<S, T> axum::extract::FromRequest<S> for AppJson<T>
where
  S: Send + Sync,
  T: serde::de::DeserializeOwned,
{
  type Rejection = ApiError;

  async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
    let Json(value) = Json::<T>::from_request(req, state)
      .await
      .map_err(ApiError::from)?;
    Ok(AppJson(value))
  }
}

/// Parses a request body whose schema is strict in the original: keys outside
/// `keys` are refused, so a misspelled option is not silently ignored.
pub fn parse_strict<T: serde::de::DeserializeOwned>(
  body: serde_json::Value,
  keys: &[&[&str]],
) -> Result<T, ApiError> {
  check_keys(&body, keys)?;
  if let Some(scrape_options) = body.get("scrapeOptions") {
    check_keys(scrape_options, &[firecrawl_types::ScrapeOptions::KEYS])?;
  }
  serde_json::from_value(body).map_err(|_| ApiError::BadRequest {
    message: "Bad Request".to_string(),
  })
}

fn check_keys(value: &serde_json::Value, keys: &[&[&str]]) -> Result<(), ApiError> {
  let unknown: Vec<&str> = value
    .as_object()
    .into_iter()
    .flat_map(|fields| fields.keys())
    .map(String::as_str)
    .filter(|key| !keys.iter().any(|known| known.contains(key)))
    .collect();
  if unknown.is_empty() {
    return Ok(());
  }
  Err(ApiError::BadRequest {
    message:
      "Unrecognized key in body -- please review the v2 API documentation for request body changes"
        .to_string(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use axum::http::header::HeaderName;

  fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
      let name = HeaderName::from_bytes(name.as_bytes()).ok();
      let value = value.parse().ok();
      if let (Some(name), Some(value)) = (name, value) {
        map.insert(name, value);
      }
    }
    map
  }

  #[test]
  fn strict_bodies_refuse_unknown_keys_at_both_levels() {
    let keys: &[&[&str]] = &[&["url", "scrapeOptions"]];
    let parse = |body| parse_strict::<serde_json::Value>(body, keys);
    assert!(parse(serde_json::json!({ "url": "x", "scrapeOptions": { "waitFor": 1 } })).is_ok());
    let refused = parse(serde_json::json!({ "url": "x", "maxDepth": 1 }));
    assert!(
      matches!(refused, Err(ApiError::BadRequest { message }) if message.starts_with("Unrecognized key in body"))
    );
    assert!(parse(serde_json::json!({ "url": "x", "scrapeOptions": { "formatz": [] } })).is_err());
  }

  #[test]
  fn bearer_token_accepts_case_insensitive_scheme() {
    assert_eq!(
      bearer_token(&headers(&[("authorization", "Bearer abc")])),
      Some("abc")
    );
    assert_eq!(
      bearer_token(&headers(&[("authorization", "bearer abc")])),
      Some("abc")
    );
    assert_eq!(bearer_token(&headers(&[("authorization", "Bearer")])), None);
    assert_eq!(bearer_token(&headers(&[])), None);
    assert_eq!(
      bearer_token(&headers(&[("authorization", "Basic abc")])),
      None
    );
  }

  fn config_with_key(key: Option<&str>) -> Config {
    let mut config = Config::from_env();
    config.test_api_key = key.map(str::to_string);
    config.redis_rate_limit_url = None;
    config
  }

  #[test]
  fn missing_test_key_refuses_with_unauthorized() {
    let error = match check_auth(&config_with_key(None), &headers(&[])) {
      Err(error) => error,
      Ok(()) => return,
    };
    assert!(matches!(
      &error,
      ApiError::Plain { message, .. } if message == "Unauthorized"
    ));
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
  }

  #[test]
  fn wrong_token_gets_invalid_token_body() {
    let error = match check_auth(
      &config_with_key(Some("secret")),
      &headers(&[("authorization", "Bearer nope")]),
    ) {
      Err(error) => error,
      Ok(()) => return,
    };
    assert!(matches!(
      error,
      ApiError::Plain { message, .. } if message == "Unauthorized: Invalid token"
    ));
  }

  #[test]
  fn missing_token_gets_token_missing_body() {
    let error = match check_auth(&config_with_key(Some("secret")), &headers(&[])) {
      Err(error) => error,
      Ok(()) => return,
    };
    assert!(matches!(
      error,
      ApiError::Plain { message, .. } if message == "Unauthorized: Token missing"
    ));
  }

  #[test]
  fn matching_token_passes() {
    assert!(
      check_auth(
        &config_with_key(Some("secret")),
        &headers(&[("authorization", "Bearer secret")])
      )
      .is_ok()
    );
  }

  #[test]
  fn admin_secrets_match_rejects_empty_and_wrong() {
    assert!(secrets_match(Some("k"), Some("k")));
    assert!(!secrets_match(Some("k"), Some("x")));
    assert!(!secrets_match(Some("k"), Some(" ")));
    assert!(!secrets_match(Some("k"), None));
    assert!(!secrets_match(None, Some("k")));
  }

  #[test]
  fn job_id_validation_requires_uuid_v7() {
    let ok = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3";
    assert!(valid_job_id(ok).is_ok());
    let v4 = "c0ffee00-1234-4000-8000-00000000000f";
    assert!(valid_job_id(v4).is_err());
    assert!(valid_job_id("nope").is_err());
    let error = match valid_job_id("nope") {
      Err(error) => error,
      Ok(_) => return,
    };
    assert!(matches!(
      error,
      ApiError::Plain { status, message }
        if status == StatusCode::BAD_REQUEST
          && message == "Invalid job ID format. Job ID must be a valid UUID."
    ));
  }

  #[tokio::test]
  async fn plain_with_job_body_names_the_job() {
    let error = ApiError::PlainWithJob {
      status: StatusCode::BAD_REQUEST,
      message: "Failed to process natural language prompt. Please try rephrasing or use explicit crawler options.".to_string(),
      job_id: "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3".to_string(),
    };
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let (parts, body) = response.into_parts();
    drop(parts);
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
      .await
      .ok()
      .unwrap_or_default();
    let parsed: serde_json::Value = serde_json::from_slice(bytes.as_ref())
      .ok()
      .unwrap_or_default();
    assert_eq!(
      parsed,
      serde_json::json!({
        "success": false,
        "error": "Failed to process natural language prompt. Please try rephrasing or use explicit crawler options.",
        "jobId": "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3",
      })
    );
  }

  #[tokio::test]
  async fn coded_body_renders_code_and_message() {
    let error = ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "UNSUPPORTED_FILE_TYPE",
      message: "Unsupported upload type. Supported file extensions: .pdf".to_string(),
    };
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let (parts, body) = response.into_parts();
    drop(parts);
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
      .await
      .ok()
      .unwrap_or_default();
    let parsed: serde_json::Value = serde_json::from_slice(bytes.as_ref())
      .ok()
      .unwrap_or_default();
    assert_eq!(
      parsed,
      serde_json::json!({
        "success": false,
        "code": "UNSUPPORTED_FILE_TYPE",
        "error": "Unsupported upload type. Supported file extensions: .pdf",
      })
    );
  }

  #[test]
  fn scrape_failure_statuses_follow_the_original_table() {
    let dns = ScrapeFailure::DnsResolution {
      hostname: "gone.example".to_string(),
    };
    let response = scrape_failure_response(&dns, None);
    assert_eq!(response.status(), StatusCode::OK);

    let unsupported = ScrapeFailure::UnsupportedSite;
    assert_eq!(
      scrape_failure_response(&unsupported, None).status(),
      StatusCode::FORBIDDEN
    );

    let timeout = ScrapeFailure::Timeout { processing: None };
    assert_eq!(
      scrape_failure_response(&timeout, None).status(),
      StatusCode::REQUEST_TIMEOUT
    );

    let bad_request = ScrapeFailure::BadRequest {
      message: "nope".to_string(),
    };
    let response = scrape_failure_response(&bad_request, Some("job".to_string()));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
  }

  #[test]
  fn timeout_processing_adds_details_and_retry_after() {
    let processing = firecrawl_types::error::TimeoutProcessing {
      state: firecrawl_types::error::TimeoutProcessingState::ProcessingContinues,
      document_pages: Some(900),
      job_status: firecrawl_types::error::JobProcessingStatus::Running,
      estimated_remaining_seconds: 30,
      retry_after_seconds: 30,
      may_exceed_processing_window: None,
    };
    let failure = ScrapeFailure::Timeout {
      processing: Some(processing),
    };
    let response = scrape_failure_response(&failure, None);
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(
      response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()),
      Some("30")
    );
  }

  #[test]
  fn http_route_label_normalizes_axum_params_and_unmatched() {
    assert_eq!(
      http_route_label(Some("/v2/crawl/{jobId}")),
      "/v2/crawl/:jobId"
    );
    assert_eq!(
      http_route_label(Some("/v2/parse/upload/{uploadId}")),
      "/v2/parse/upload/:uploadId"
    );
    assert_eq!(http_route_label(Some("/v2/scrape")), "/v2/scrape");
    assert_eq!(http_route_label(None), "unmatched");
  }

  fn metric_sample(text: &str, series: &str) -> f64 {
    let prefix = format!("{series} ");
    text
      .lines()
      .find_map(|line| line.strip_prefix(&prefix))
      .and_then(|value| value.trim().parse::<f64>().ok())
      .unwrap_or(0.0)
  }

  fn metric_counter(text: &str, name: &str, labels: &str) -> f64 {
    metric_sample(text, &format!("{name}{{{labels}}}"))
  }

  async fn send(app: &axum::Router, method: &str, uri: &str) -> (StatusCode, axum::body::Bytes) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
      .method(method)
      .uri(uri)
      .body(axum::body::Body::empty());
    let Ok(request) = request else {
      return (StatusCode::BAD_REQUEST, axum::body::Bytes::new());
    };
    let response = match app.clone().oneshot(request).await {
      Ok(response) => response,
      Err(never) => match never {},
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
      .await
      .unwrap_or_default();
    (status, bytes)
  }

  #[tokio::test]
  async fn request_timing_records_success_and_rejection_metrics() {
    use axum::middleware::from_fn;
    use axum::routing::{get, post};
    use axum::{Json, Router};

    let app = Router::new()
      .route(
        "/v2/__metrics_ok",
        post(|| async { Json(serde_json::json!({"success": true, "data": {"markdown": "ok"}})) }),
      )
      .route(
        "/v2/__metrics/{jobId}",
        get(|| async {
          (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"success": false, "code": "BAD_REQUEST", "error": "bad"})),
          )
        }),
      )
      .route(
        "/v2/__metrics_coded/{jobId}",
        get(|| async {
          (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(
              serde_json::json!({"success": false, "code": "SCRAPE_TIMEOUT", "error": "timed out"}),
            ),
          )
        }),
      )
      .route(
        "/v2/__metrics_plain",
        post(|| async {
          (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"success": false, "error": "Unauthorized"})),
          )
        }),
      )
      .route(
        "/v2/__metrics_unknown_code",
        get(|| async {
          (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"success": false, "code": "NOT_FOUND", "error": "no"})),
          )
        }),
      )
      .route(
        "/v2/__metrics_proxy",
        get(|| async {
          scrape_failure_response(&ScrapeFailure::site("ERR_PROXY_CONNECTION_FAILED"), None)
        }),
      )
      .route(
        "/v2/__metrics_site",
        get(|| async { scrape_failure_response(&ScrapeFailure::site("ERR_TIMED_OUT"), None) }),
      )
      .layer(from_fn(request_timing));

    // Success traffic: histogram increments for status 200, no error counter.
    let before = firecrawl_telemetry::render_prometheus();
    let labels_200 = "version=\"v2\",method=\"POST\",route=\"/v2/__metrics_ok\",status=\"200\"";
    let before_count = metric_sample(
      &before,
      &format!("http_request_duration_seconds_count{{{labels_200}}}"),
    );
    let before_errors_200 = metric_counter(
      &before,
      "http_request_errors_total",
      "version=\"v2\",method=\"POST\",route=\"/v2/__metrics_ok\",status=\"200\",code=\"none\"",
    );
    let (status, body) = send(&app, "POST", "/v2/__metrics_ok").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    assert_eq!(parsed["data"]["markdown"], "ok");
    let after = firecrawl_telemetry::render_prometheus();
    let after_count = metric_sample(
      &after,
      &format!("http_request_duration_seconds_count{{{labels_200}}}"),
    );
    assert_eq!(after_count - before_count, 1.0);
    assert_eq!(
      metric_sample(
        &after,
        &format!("http_request_duration_seconds_bucket{{{labels_200},le=\"60\"}}")
      ) - metric_sample(
        &before,
        &format!("http_request_duration_seconds_bucket{{{labels_200},le=\"60\"}}")
      ),
      1.0
    );
    assert_eq!(
      metric_counter(
        &after,
        "http_request_errors_total",
        "version=\"v2\",method=\"POST\",route=\"/v2/__metrics_ok\",status=\"200\",code=\"none\""
      ),
      before_errors_200
    );

    // Rejection traffic: bounded code label, route template normalized from
    // axum's `{jobId}` to the original's `:jobId`, response body preserved.
    let cases: [(&str, &str, &str, &str, u16, &str, &str); 6] = [
      (
        "GET",
        "/v2/__metrics/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3",
        "/v2/__metrics/:jobId",
        "GET",
        400,
        "BAD_REQUEST",
        "BAD_REQUEST",
      ),
      (
        "GET",
        "/v2/__metrics_coded/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3",
        "/v2/__metrics_coded/:jobId",
        "GET",
        500,
        "SCRAPE_TIMEOUT",
        "SCRAPE_TIMEOUT",
      ),
      (
        "POST",
        "/v2/__metrics_plain",
        "/v2/__metrics_plain",
        "POST",
        401,
        "none",
        "Unauthorized",
      ),
      (
        "GET",
        "/v2/__metrics_unknown_code",
        "/v2/__metrics_unknown_code",
        "GET",
        404,
        "other",
        "NOT_FOUND",
      ),
      (
        "GET",
        "/v2/__metrics_proxy",
        "/v2/__metrics_proxy",
        "GET",
        500,
        "SCRAPE_SITE_ERROR_PROXY",
        "SCRAPE_SITE_ERROR",
      ),
      (
        "GET",
        "/v2/__metrics_site",
        "/v2/__metrics_site",
        "GET",
        500,
        "SCRAPE_SITE_ERROR",
        "SCRAPE_SITE_ERROR",
      ),
    ];
    for (method, uri, route, metric_method, status, expected_code, body_marker) in cases {
      let error_labels = format!(
        "version=\"v2\",method=\"{metric_method}\",route=\"{route}\",status=\"{status}\",code=\"{expected_code}\""
      );
      let before = metric_counter(
        &firecrawl_telemetry::render_prometheus(),
        "http_request_errors_total",
        &error_labels,
      );
      let (response_status, bytes) = send(&app, method, uri).await;
      assert_eq!(response_status.as_u16(), status, "{uri}");
      let body_text = String::from_utf8_lossy(&bytes);
      assert!(body_text.contains(body_marker), "{uri}: {body_text}");
      let after_text = firecrawl_telemetry::render_prometheus();
      let after = metric_counter(&after_text, "http_request_errors_total", &error_labels);
      assert_eq!(after - before, 1.0, "error counter delta for {uri}");
      let hist_labels =
        format!("version=\"v2\",method=\"{metric_method}\",route=\"{route}\",status=\"{status}\"");
      assert!(
        metric_sample(
          &after_text,
          &format!("http_request_duration_seconds_count{{{hist_labels}}}")
        ) >= 1.0,
        "histogram missing for {uri}"
      );
    }
  }
}
