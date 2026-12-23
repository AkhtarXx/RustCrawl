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

use futures::StreamExt;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json, Response};
use firecrawl_types::error::ErrorCode;
use firecrawl_types::net::redact_url;
use firecrawl_types::options::ValidationIssue;
use firecrawl_types::{Config, ScrapeFailure};
use uuid::Uuid;

use crate::request_context::{
  Caller, RequestContext, RequestFacts, current, request_context, scope,
};
use crate::responses::ErrorResponse;
use crate::state::{AppState, TEAM_ID};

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

/// The core auth identity resolved from configuration and request headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreAuth {
  pub caller: Caller,
  /// True when the request presented the configured `TEST_API_KEY`; false
  /// for open/public self-host requests.
  pub authenticated: bool,
}

/// Resolves the core auth identity. When `TEST_API_KEY` is configured the
/// request must carry `Authorization: Bearer <key>`; refusals keep the
/// original bodies ("Unauthorized: Token missing" / "Unauthorized: Invalid
/// token"). When no key is configured every request is admitted under the
/// self-hosted `bypass` team, like the original's `openAuth()`.
pub fn resolve_core_auth(config: &Config, headers: &HeaderMap) -> Result<CoreAuth, ApiError> {
  let Some(expected) = config
    .test_api_key
    .as_deref()
    .filter(|key| !key.trim().is_empty())
  else {
    return Ok(CoreAuth {
      caller: Caller {
        team_id: TEAM_ID.to_string(),
      },
      authenticated: false,
    });
  };
  match bearer_token(headers) {
    None => Err(ApiError::Plain {
      status: StatusCode::UNAUTHORIZED,
      message: "Unauthorized: Token missing".to_string(),
    }),
    Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(CoreAuth {
      caller: Caller {
        team_id: TEAM_ID.to_string(),
      },
      authenticated: true,
    }),
    Some(_) => Err(ApiError::Plain {
      status: StatusCode::UNAUTHORIZED,
      message: "Unauthorized: Invalid token".to_string(),
    }),
  }
}

/// The v2 auth check. When `TEST_API_KEY` is configured the request must
/// carry `Authorization: Bearer <key>`; refusals keep the original bodies
/// ("Unauthorized: Token missing" / "Unauthorized: Invalid token"). When no
/// key is configured every request is admitted under team `"bypass"`, like
/// the original's `openAuth()` and the local server's keyless routes.
pub fn check_auth(config: &Config, headers: &HeaderMap) -> Result<(), ApiError> {
  resolve_core_auth(config, headers).map(|_| ())
}

/// The request's distributed trace / request id: the trimmed `x-request-id`
/// header (bounded to 128 characters) or a fresh UUIDv7.
pub fn request_trace_id(headers: &HeaderMap) -> String {
  headers
    .get("x-request-id")
    .and_then(|value| value.to_str().ok())
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .map(|value| value.chars().take(128).collect::<String>())
    .unwrap_or_else(|| Uuid::now_v7().to_string())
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

/// The auth middleware of the v2 routes. On success it resolves the core
/// auth identity and makes sure the handler runs inside a [`RequestContext`]
/// carrying that caller (unless the service HTTP layer already resolved a
/// service-contributed caller), the request trace id and shared request state.
pub async fn auth_mw(
  State(state): State<std::sync::Arc<AppState>>,
  mut req: Request,
  next: Next,
) -> Response {
  let core_auth = match resolve_core_auth(&state.config, req.headers()) {
    Ok(auth) => auth,
    Err(error) => {
      tracing::warn!(
        method = %req.method(),
        path = req.uri().path(),
        "Auth denied"
      );
      return error.into_response();
    }
  };
  let service_caller = req.extensions().get::<Caller>().cloned();
  let trace_id = request_trace_id(req.headers());
  let mut ctx = current()
    .or_else(|| req.extensions().get::<RequestContext>().cloned())
    .unwrap_or_else(|| {
      request_context(RequestFacts {
        team_id: core_auth.caller.team_id.clone(),
        trace_id: Some(trace_id.clone()),
        request_id: Some(trace_id.clone()),
        ..RequestFacts::default()
      })
    });
  if service_caller.is_none() {
    ctx = ctx.with_team(&core_auth.caller.team_id);
    req.extensions_mut().insert(core_auth.caller.clone());
  }
  if ctx.trace_id.is_empty() {
    ctx.trace_id = trace_id.clone();
  }
  if ctx.request_id.is_none() {
    ctx.request_id = Some(trace_id);
  }
  if ctx.owner.is_empty() {
    ctx.owner = ctx.team_id.clone();
  }
  req.extensions_mut().insert(ctx.clone());
  scope(ctx, next.run(req)).await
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

/// Reads up to `MAX_METRIC_ERROR_BODY_BYTES` of an error response to extract
/// its metric code, while always returning a body that preserves the complete
/// original response. Bodies over the cap (or that error mid-stream) are
/// re-streamed from the buffered prefix plus the remaining chunks instead of
/// being replaced with an empty body.
async fn inspect_error_body(body: axum::body::Body) -> (Option<String>, axum::body::Body) {
  use axum::body::Bytes;
  let mut stream = Box::pin(body.into_data_stream());
  let mut prefix: Vec<u8> = Vec::new();
  let mut overflow: Option<Bytes> = None;
  let mut failure: Option<axum::Error> = None;
  while let Some(chunk) = stream.next().await {
    match chunk {
      Ok(chunk) => {
        if prefix.len().saturating_add(chunk.len()) <= MAX_METRIC_ERROR_BODY_BYTES {
          prefix.extend_from_slice(&chunk);
        } else {
          overflow = Some(chunk);
          break;
        }
      }
      Err(error) => {
        failure = Some(error);
        break;
      }
    }
  }
  let body_code = body_error_code(&prefix);
  if let Some(error) = failure {
    let head = futures::stream::once(async move { Ok::<Bytes, axum::Error>(Bytes::from(prefix)) });
    let tail = futures::stream::once(async move { Err::<Bytes, axum::Error>(error) });
    return (body_code, axum::body::Body::from_stream(head.chain(tail)));
  }
  let Some(chunk) = overflow else {
    return (body_code, axum::body::Body::from(prefix));
  };
  let head = futures::stream::once(async move { Ok::<Bytes, axum::Error>(Bytes::from(prefix)) });
  let pending = futures::stream::once(async move { Ok::<Bytes, axum::Error>(chunk) });
  (
    body_code,
    axum::body::Body::from_stream(head.chain(pending).chain(stream)),
  )
}

/// Bounded HTTP-method label for metrics: arbitrary extension methods must not
/// create unbounded time series.
fn http_method_label(method: &axum::http::Method) -> &'static str {
  match method.as_str() {
    "GET" => "GET",
    "POST" => "POST",
    "PUT" => "PUT",
    "DELETE" => "DELETE",
    "PATCH" => "PATCH",
    "HEAD" => "HEAD",
    "OPTIONS" => "OPTIONS",
    _ => "other",
  }
}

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
  let matched = req
    .extensions()
    .get::<axum::extract::MatchedPath>()
    .map(|route| route.as_str());
  // The v2 timing middleware is mounted at the `/v2` prefix upstream, so
  // unmatched `/v2/...` requests that fall through to the top-level 404
  // handler still record a sample (labeled `unmatched`), while routes outside
  // `/v2` never do. Matched v2 routes and contributed `/v2` routes are
  // recorded once here, outside the v2 router, so there is no double count.
  let v2_scoped = match matched {
    Some(route) => route == "/v2" || route.starts_with("/v2/"),
    None => path == "/v2" || path.starts_with("/v2/"),
  };
  if !v2_scoped {
    return next.run(req).await;
  }
  // The route pattern, never the raw path: ids would make every request its
  // own time series.
  let mut route = http_route_label(matched);
  let mut response = next.run(req).await;
  let status = response.status().as_u16();
  // Wrong-method hits never reach a route handler upstream; the terminal
  // not-found handler marks them unmatched.
  if status == 405 {
    route = "unmatched".to_string();
  }
  let mut error_code = None;
  if status >= 400 {
    let proxy_site_error = response.extensions().get::<ProxySiteError>().is_some();
    let (parts, body) = response.into_parts();
    let (body_code, body) = inspect_error_body(body).await;
    error_code = Some(firecrawl_telemetry::error_metric_code(
      proxy_site_error,
      body_code.as_deref(),
    ));
    response = Response::from_parts(parts, body);
  }
  firecrawl_telemetry::record_http_request(
    "v2",
    http_method_label(&method),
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
  /// 400 `BAD_REQUEST` with the aggregated zod-style issues in `details`,
  /// rendered by `validationErrorHandler` (`lib/validation-error-handler.ts`).
  Validation { issues: Vec<ValidationIssue> },
  /// 400 with no `code`, `error: "Invalid request body"` and the zod issues in
  /// `details`: the `/v2/search` route's `onParseError` and controller
  /// `ZodError` catch (`routes/v2.ts`, `controllers/v2/search.ts`).
  InvalidRequestBody { issues: Vec<ValidationIssue> },
  /// 429 `{success:false, error}` for `QueueFullError` (`lib/queue-full-error.ts`).
  QueueFull { message: String },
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
  /// The same `{success:false, code, error}` shape with a runtime-provided
  /// code, used by replaceable service modules (upload drivers).
  CodedDynamic {
    status: StatusCode,
    code: String,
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

impl From<firecrawl_queue::QueueFullError> for ApiError {
  fn from(error: firecrawl_queue::QueueFullError) -> Self {
    Self::QueueFull {
      message: error.message(),
    }
  }
}

impl From<firecrawl_queue::QueueError> for ApiError {
  fn from(error: firecrawl_queue::QueueError) -> Self {
    match error {
      firecrawl_queue::QueueError::QueueFull(error) => Self::from(error),
      other => Self::Internal {
        message: other.to_string(),
      },
    }
  }
}

/// `validationErrorHandler`'s message choice for an aggregated issue list:
/// unknown keys get the strict-body sentence, a leading `custom` issue uses
/// its own message, and everything else is the generic `"Bad Request"`.
pub fn validation_error_message(issues: &[ValidationIssue]) -> String {
  if issues.iter().any(|issue| issue.code == "unrecognized_keys") {
    "Unrecognized key in body -- please review the v2 API documentation for request body changes"
      .to_string()
  } else if issues.first().is_some_and(|issue| issue.code == "custom") {
    issues
      .first()
      .map(|issue| issue.message.clone())
      .unwrap_or_default()
  } else {
    "Bad Request".to_string()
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
      Self::Validation { issues } => {
        if issues
          .iter()
          .any(|issue| issue.message == "URL uses unsupported protocol")
        {
          tracing::warn!("Unsupported protocol error");
        }
        let error = validation_error_message(issues);
        (
          StatusCode::BAD_REQUEST,
          Json(ErrorResponse {
            code: Some("BAD_REQUEST".to_string()),
            error,
            details: serde_json::to_value(issues).ok(),
            ..ErrorResponse::plain(String::new())
          }),
        )
          .into_response()
      }
      Self::InvalidRequestBody { issues } => (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse {
          error: "Invalid request body".to_string(),
          details: serde_json::to_value(issues).ok(),
          ..ErrorResponse::plain(String::new())
        }),
      )
        .into_response(),
      Self::QueueFull { message } => (
        StatusCode::TOO_MANY_REQUESTS,
        Json(ErrorResponse::plain(message.clone())),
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
      Self::CodedDynamic {
        status,
        code,
        message,
      } => (
        *status,
        Json(ErrorResponse {
          code: Some(code.clone()),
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
    if let Some(retry_after) = failure.retry_after_seconds()
      && let Ok(value) = retry_after.to_string().parse()
    {
      response.headers_mut().insert(header::RETRY_AFTER, value);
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
/// `keys` are refused, so a misspelled option is not silently ignored. Every
/// unknown key is aggregated into the `details` issues array.
pub fn parse_strict<T: serde::de::DeserializeOwned>(
  body: serde_json::Value,
  keys: &[&[&str]],
) -> Result<T, ApiError> {
  let mut issues = check_keys(&body, keys, vec![]);
  if let Some(scrape_options) = body.get("scrapeOptions") {
    issues.extend(check_keys(
      scrape_options,
      &[firecrawl_types::ScrapeOptions::KEYS],
      vec![serde_json::Value::String("scrapeOptions".to_string())],
    ));
  }
  if !issues.is_empty() {
    return Err(ApiError::Validation { issues });
  }
  serde_json::from_value(body).map_err(|error| ApiError::Validation {
    issues: vec![ValidationIssue::custom(vec![], error.to_string())],
  })
}

fn check_keys(
  value: &serde_json::Value,
  keys: &[&[&str]],
  path: Vec<serde_json::Value>,
) -> Vec<ValidationIssue> {
  let unknown: Vec<String> = value
    .as_object()
    .into_iter()
    .flat_map(|fields| fields.keys())
    .filter(|key| !keys.iter().any(|known| known.contains(&key.as_str())))
    .cloned()
    .collect();
  if unknown.is_empty() {
    Vec::new()
  } else {
    vec![ValidationIssue::unrecognized_keys(path, unknown)]
  }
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
    let refused = parse(serde_json::json!({ "url": "x", "maxDepth": 1, "bogus": true }));
    match refused {
      Err(ApiError::Validation { issues }) => {
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].code, "unrecognized_keys");
        assert_eq!(issues[0].path, Vec::<serde_json::Value>::new());
        assert_eq!(
          issues[0].keys.as_deref(),
          Some(&["maxDepth".to_string(), "bogus".to_string()][..])
        );
        assert_eq!(
          validation_error_message(&issues),
          "Unrecognized key in body -- please review the v2 API documentation for request body changes"
        );
      }
      other => panic!("expected validation issues, got {other:?}"),
    }
    match parse(serde_json::json!({ "url": "x", "scrapeOptions": { "formatz": [] } })) {
      Err(ApiError::Validation { issues }) => {
        assert_eq!(issues[0].code, "unrecognized_keys");
        assert_eq!(issues[0].path, vec![serde_json::json!("scrapeOptions")]);
      }
      other => panic!("expected nested validation issues, got {other:?}"),
    }
  }

  async fn response_json(response: Response) -> serde_json::Value {
    let (parts, body) = response.into_parts();
    drop(parts);
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
      .await
      .ok()
      .unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or_default()
  }

  #[tokio::test]
  async fn validation_aggregates_multiple_nested_field_paths_in_order() {
    let body = serde_json::json!({
      "url": "https://example.com",
      "timeout": 500,
      "waitFor": "123",
      "viewport": { "width": 100, "height": 5000, "extra": 1 },
      "formats": [
        "markdown",
        "markdown",
        { "type": "screenshot", "quality": 0, "fullPage": true, "selector": "#x" },
        { "type": "network", "urls": ["ftp://bad"] },
        { "type": "unknown" }
      ],
      "actions": [
        { "type": "wait", "milliseconds": 10, "selector": "#x" },
        { "type": "scroll", "maxScrolls": 0 }
      ],
      "proxy": "stealth",
      "checkPromptInjection": "yes",
      "mystery": true
    });
    let issues = firecrawl_types::options::validate_scrape_request_wire(&body);
    let paths: Vec<Vec<serde_json::Value>> =
      issues.iter().map(|issue| issue.path.clone()).collect();
    assert_eq!(
      paths,
      vec![
        vec![
          serde_json::json!("formats"),
          serde_json::json!(2),
          serde_json::json!("quality")
        ],
        vec![
          serde_json::json!("formats"),
          serde_json::json!(2),
          serde_json::json!("selector")
        ],
        vec![
          serde_json::json!("formats"),
          serde_json::json!(3),
          serde_json::json!("urls"),
          serde_json::json!(0)
        ],
        vec![
          serde_json::json!("formats"),
          serde_json::json!(4),
          serde_json::json!("type")
        ],
        vec![serde_json::json!("formats")],
        vec![serde_json::json!("timeout")],
        vec![serde_json::json!("waitFor")],
        vec![serde_json::json!("viewport")],
        vec![serde_json::json!("viewport"), serde_json::json!("width")],
        vec![serde_json::json!("viewport"), serde_json::json!("height")],
        vec![serde_json::json!("actions"), serde_json::json!(0)],
        vec![
          serde_json::json!("actions"),
          serde_json::json!(1),
          serde_json::json!("maxScrolls")
        ],
        vec![serde_json::json!("proxy")],
        vec![serde_json::json!("checkPromptInjection")],
        vec![]
      ]
    );
    assert!(issues.iter().any(|issue| issue.code == "unrecognized_keys"
      && issue.keys.as_deref() == Some(&["mystery".to_string()][..])));
    assert!(
      issues
        .iter()
        .any(|issue| issue.path == vec![serde_json::json!("timeout")] && issue.code == "too_small")
    );
    assert!(issues.iter().any(|issue| {
      issue
        .message
        .contains("You may only specify one markdown format")
    }));

    let response = ApiError::Validation {
      issues: issues.clone(),
    }
    .into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = response_json(response).await;
    assert_eq!(json["success"], serde_json::json!(false));
    assert_eq!(json["code"], serde_json::json!("BAD_REQUEST"));
    assert_eq!(
      json["error"],
      serde_json::json!(
        "Unrecognized key in body -- please review the v2 API documentation for request body changes"
      )
    );
    assert_eq!(
      json["details"],
      serde_json::to_value(&issues).expect("issues serialize")
    );
  }

  #[tokio::test]
  async fn validation_uses_format_issue_for_unsupported_protocol_and_custom_issue_message() {
    let issues = firecrawl_types::options::validate_scrape_request_wire(
      &serde_json::json!({ "url": "ftp://secret.example/private", "timeout": 1000 }),
    );
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "invalid_format");
    assert_eq!(issues[0].message, "URL uses unsupported protocol");
    assert_eq!(issues[0].path, vec![serde_json::json!("url")]);
    let response = ApiError::Validation { issues }.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = response_json(response).await;
    assert_eq!(json["code"], serde_json::json!("BAD_REQUEST"));
    assert_eq!(json["error"], serde_json::json!("Bad Request"));
    assert_eq!(
      json["details"],
      serde_json::json!([{ "code": "invalid_format", "path": ["url"], "message": "URL uses unsupported protocol" }])
    );

    let response = ApiError::Validation {
      issues: vec![ValidationIssue::custom(
        vec![serde_json::json!("url")],
        "Custom URL error",
      )],
    }
    .into_response();
    let json = response_json(response).await;
    assert_eq!(json["error"], serde_json::json!("Custom URL error"));
  }

  #[tokio::test]
  async fn queue_full_renders_429_plain_envelope() {
    let error = firecrawl_queue::QueueFullError::new(10, 10);
    let message = error.message();
    let response = ApiError::from(error.clone()).into_response();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let json = response_json(response).await;
    assert_eq!(
      json,
      serde_json::json!({ "success": false, "error": message })
    );
    assert!(json.get("code").is_none());
    let via_queue_error = ApiError::from(firecrawl_queue::QueueError::QueueFull(error));
    let response = via_queue_error.into_response();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
      response_json(response).await,
      serde_json::json!({ "success": false, "error": message })
    );
  }

  #[tokio::test]
  async fn scrape_failure_fixtures_match_public_envelopes() {
    use firecrawl_types::error::{ErrorCode, ScrapeRetryLimitReason, ScrapeRetryStats};
    let stats = ScrapeRetryStats::default();
    let cases: Vec<(ScrapeFailure, u16, Option<serde_json::Value>)> = vec![
      (ScrapeFailure::CapacityExceeded, 503, None),
      (ScrapeFailure::UpstreamConnection, 502, None),
      (ScrapeFailure::Timeout { processing: None }, 408, None),
      (ScrapeFailure::ConcurrencyQueueTimeout, 408, None),
      (
        ScrapeFailure::Unknown {
          inner: "boom".to_string(),
        },
        500,
        None,
      ),
      (ScrapeFailure::MapTimeout, 408, None),
      (
        ScrapeFailure::MapFailed {
          message: "Map failed".to_string(),
        },
        500,
        None,
      ),
      (ScrapeFailure::RacedRedirect, 500, None),
      (
        ScrapeFailure::Sitemap {
          message: "Sitemap failed".to_string(),
          cause: None,
        },
        500,
        None,
      ),
      (
        ScrapeFailure::CrawlDenial {
          reason: "Blocked by robots.txt".to_string(),
          robots_blocked_url: Some("https://example.com/private".to_string()),
        },
        500,
        None,
      ),
      (ScrapeFailure::UnsupportedSite, 403, None),
      (
        ScrapeFailure::MarkdownNotAvailable {
          message: "markdown missing".to_string(),
        },
        422,
        None,
      ),
      (
        ScrapeFailure::ActionsNotSupported {
          message: "actions unsupported".to_string(),
        },
        400,
        None,
      ),
      (
        ScrapeFailure::NoEnginesLeft {
          engines: "fetch".to_string(),
        },
        500,
        None,
      ),
      (ScrapeFailure::ssl(false, false), 500, None),
      (ScrapeFailure::site("ERR_TIMED_OUT"), 500, None),
      (ScrapeFailure::ProxySelection, 500, None),
      (ScrapeFailure::SiteRestriction, 500, None),
      (
        ScrapeFailure::Action {
          error_code: "E1".to_string(),
        },
        500,
        None,
      ),
      (
        ScrapeFailure::unsupported_file("File exceeds size limit: 10MB"),
        422,
        None,
      ),
      (
        ScrapeFailure::unsupported_file("application/zip"),
        500,
        None,
      ),
      (ScrapeFailure::PdfAntibot, 500, None),
      (ScrapeFailure::PdfFetchProxy, 500, None),
      (ScrapeFailure::pdf_insufficient_time(100, 60_000), 500, None),
      (
        ScrapeFailure::DnsResolution {
          hostname: "gone.example".to_string(),
        },
        200,
        None,
      ),
      (ScrapeFailure::NoCachedData, 404, None),
      (ScrapeFailure::LockdownMiss, 404, None),
      (
        ScrapeFailure::ZdrViolation {
          feature: "screenshot".to_string(),
        },
        500,
        None,
      ),
      (
        ScrapeFailure::PdfOcrRequired {
          pdf_kind: "scanned".to_string(),
        },
        500,
        None,
      ),
      (ScrapeFailure::PdfPrefetchFailed, 500, None),
      (ScrapeFailure::DocumentAntibot, 500, None),
      (ScrapeFailure::DocumentFetchProxy, 500, None),
      (ScrapeFailure::DocumentPrefetchFailed, 500, None),
      (
        ScrapeFailure::AgentIndexOnly,
        403,
        Some(serde_json::json!({
          "sponsor_status": "pending",
          "login_url": "https://firecrawl.dev/signin"
        })),
      ),
      (
        ScrapeFailure::PromptInjectionDetected { message: None },
        403,
        None,
      ),
      (ScrapeFailure::PaywalledContent { message: None }, 403, None),
      (
        ScrapeFailure::JsonContentTooLarge { message: None },
        400,
        None,
      ),
      (ScrapeFailure::JobCancelled, 500, None),
      (
        ScrapeFailure::ScrapeRetryLimit {
          reason: ScrapeRetryLimitReason::Global,
          stats,
        },
        500,
        None,
      ),
      (
        ScrapeFailure::BadRequest {
          message: "bad".to_string(),
        },
        400,
        None,
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataNotFound,
          message: "missing".to_string(),
        },
        404,
        None,
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataUnsupportedUrl,
          message: "unsupported".to_string(),
        },
        400,
        None,
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataNotEnabled,
          message: "disabled".to_string(),
        },
        403,
        None,
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataEnrichmentNotEnabled,
          message: "enrichment".to_string(),
        },
        403,
        None,
      ),
      (
        ScrapeFailure::LlmNotConfigured {
          message: "llm missing".to_string(),
        },
        400,
        None,
      ),
      (
        ScrapeFailure::UsOnlyUnavailable {
          message: "us only".to_string(),
        },
        403,
        None,
      ),
      (
        ScrapeFailure::SearchModeUnavailable { message: None },
        503,
        None,
      ),
      (
        ScrapeFailure::ReservedCapacityUnavailable { message: None },
        403,
        None,
      ),
    ];
    for (failure, expected_status, extra_fields) in cases {
      let expected_code = failure.code().map(|code| code.as_str().to_string());
      let expected_message = failure.message();
      let response = scrape_failure_response(&failure, None);
      assert_eq!(
        response.status().as_u16(),
        expected_status,
        "{failure:?} status"
      );
      if matches!(failure, ScrapeFailure::SearchModeUnavailable { .. }) {
        assert_eq!(
          response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
          Some("60")
        );
      }
      let json = response_json(response).await;
      assert_eq!(json["success"], serde_json::json!(false), "{failure:?}");
      assert_eq!(
        json["code"],
        serde_json::json!(expected_code),
        "{failure:?}"
      );
      assert_eq!(
        json["error"],
        serde_json::json!(expected_message),
        "{failure:?}"
      );
      if let Some(extra) = extra_fields {
        for (key, value) in extra.as_object().expect("extra object") {
          assert_eq!(json.get(key), Some(value), "{failure:?} field {key}");
        }
      }
    }
  }

  #[tokio::test]
  async fn escaped_control_signals_and_invalid_json_render_unknown_error_envelopes() {
    let response = scrape_failure_response(
      &ScrapeFailure::AddFeature {
        feature_flags: vec!["stealth".to_string()],
      },
      Some("job-1".to_string()),
    );
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let json = response_json(response).await;
    assert_eq!(json["success"], serde_json::json!(false));
    assert_eq!(json["code"], serde_json::json!("UNKNOWN_ERROR"));
    assert_eq!(json["jobId"], serde_json::json!("job-1"));
    assert!(
      json["error"]
        .as_str()
        .is_some_and(|message| message.starts_with("An error occurred. Please check your logs"))
    );

    let response = ApiError::InvalidJson.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
      response_json(response).await,
      serde_json::json!({
        "success": false,
        "code": "BAD_REQUEST_INVALID_JSON",
        "error": "Bad request, malformed JSON"
      })
    );

    let response = ApiError::Internal {
      message: error_contact("err-1"),
    }
    .into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
      response_json(response).await,
      serde_json::json!({
        "success": false,
        "code": "UNKNOWN_ERROR",
        "error": "An error occurred. Please check your logs for more details. Error ID: err-1"
      })
    );
  }

  #[tokio::test]
  async fn timeout_processing_details_use_camel_case_public_fields() {
    use firecrawl_types::error::{JobProcessingStatus, TimeoutProcessing, TimeoutProcessingState};
    let processing = TimeoutProcessing {
      state: TimeoutProcessingState::ProcessingContinues,
      document_pages: Some(700),
      job_status: JobProcessingStatus::Running,
      estimated_remaining_seconds: 840,
      retry_after_seconds: 600,
      may_exceed_processing_window: Some(true),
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
      Some("600")
    );
    let json = response_json(response).await;
    assert_eq!(
      json["details"],
      serde_json::json!({
        "state": "processing_continues",
        "documentPages": 700,
        "jobStatus": "running",
        "estimatedRemainingSeconds": 840,
        "retryAfterSeconds": 600,
        "mayExceedProcessingWindow": true
      })
    );
    assert!(
      json.get("retry_after_seconds").is_none(),
      "scrape.ts carries the retry hint in details and Retry-After, not the body"
    );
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

  async fn post_json(
    app: &axum::Router,
    uri: &str,
    body: serde_json::Value,
  ) -> (StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
      .method("POST")
      .uri(uri)
      .header(axum::http::header::CONTENT_TYPE, "application/json")
      .body(axum::body::Body::from(body.to_string()));
    let Ok(request) = request else {
      return (StatusCode::BAD_REQUEST, serde_json::Value::Null);
    };
    let response = match app.clone().oneshot(request).await {
      Ok(response) => response,
      Err(never) => match never {},
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
      .await
      .unwrap_or_default();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
  }

  fn detail_paths(body: &serde_json::Value) -> Vec<serde_json::Value> {
    body["details"]
      .as_array()
      .into_iter()
      .flatten()
      .map(|issue| issue["path"].clone())
      .collect()
  }

  /// Mounts the actual validation entrypoints used by the controllers behind
  /// `AppJson` + `ApiError`, exercising the public router/error-handler path
  /// without needing a Redis-backed `AppState`.
  fn validation_entry_app() -> axum::Router {
    use axum::routing::post;
    async fn scrape(AppJson(body): AppJson<serde_json::Value>) -> Result<StatusCode, ApiError> {
      crate::controllers::validate_scrape_wire(&body)?;
      Ok(StatusCode::OK)
    }
    async fn crawl(AppJson(body): AppJson<serde_json::Value>) -> Result<StatusCode, ApiError> {
      crate::controllers::validate_crawl_wire(&body)?;
      Ok(StatusCode::OK)
    }
    async fn batch(AppJson(body): AppJson<serde_json::Value>) -> Result<StatusCode, ApiError> {
      crate::controllers::validate_batch_scrape_wire(&body)?;
      Ok(StatusCode::OK)
    }
    async fn map(AppJson(body): AppJson<serde_json::Value>) -> Result<StatusCode, ApiError> {
      crate::controllers::validate_map_wire(&body)?;
      Ok(StatusCode::OK)
    }
    async fn search(AppJson(mut body): AppJson<serde_json::Value>) -> Result<StatusCode, ApiError> {
      crate::search::validate_search_wire(&mut body)?;
      Ok(StatusCode::OK)
    }
    axum::Router::new()
      .route("/v2/scrape", post(scrape))
      .route("/v2/crawl", post(crawl))
      .route("/v2/batch/scrape", post(batch))
      .route("/v2/map", post(map))
      .route("/v2/search", post(search))
  }

  #[tokio::test]
  async fn validation_entrypoints_aggregate_nested_paths_with_status_and_order() {
    let app = validation_entry_app();
    let cases = [
      (
        "/v2/crawl",
        serde_json::json!({
          "url": "ftp://example.com",
          "limit": "many",
          "scrapeOptions": {
            "formats": [
              { "type": "screenshot", "quality": 0 },
              "markdown",
              "markdown"
            ],
            "timeout": 500,
            "viewport": { "width": 300 }
          },
          "mystery": true
        }),
        vec![
          serde_json::json!(["limit"]),
          serde_json::json!(["url"]),
          serde_json::json!(["scrapeOptions", "formats", 0, "quality"]),
          serde_json::json!(["scrapeOptions", "formats"]),
          serde_json::json!(["scrapeOptions", "timeout"]),
          serde_json::json!(["scrapeOptions", "viewport", "height"]),
          serde_json::json!([]),
        ],
      ),
      (
        "/v2/batch/scrape",
        serde_json::json!({
          "urls": ["ftp://bad.example", 5],
          "appendToId": "nope",
          "ignoreInvalidURLs": false,
          "formats": [{ "type": "screenshot", "quality": 0 }],
          "timeout": 10,
          "mystery": true
        }),
        vec![
          serde_json::json!(["formats", 0, "quality"]),
          serde_json::json!(["timeout"]),
          serde_json::json!([]),
          serde_json::json!(["urls", 0]),
          serde_json::json!(["urls", 1]),
          serde_json::json!(["appendToId"]),
        ],
      ),
      (
        "/v2/map",
        serde_json::json!({
          "url": "https://example.com",
          "limit": 0,
          "location": { "country": "UK" },
          "headers": { "X-Test": 5 },
          "mystery": true
        }),
        vec![
          serde_json::json!(["limit"]),
          serde_json::json!(["location", "country"]),
          serde_json::json!(["headers", "X-Test"]),
          serde_json::json!([]),
        ],
      ),
    ];
    for (uri, body, expected_paths) in cases {
      let (status, first) = post_json(&app, uri, body.clone()).await;
      assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {first}");
      assert_eq!(first["success"], serde_json::json!(false), "{uri}");
      assert_eq!(first["code"], serde_json::json!("BAD_REQUEST"), "{uri}");
      assert_eq!(
        first["error"],
        serde_json::json!(
          "Unrecognized key in body -- please review the v2 API documentation for request body changes"
        ),
        "{uri}"
      );
      assert_eq!(detail_paths(&first), expected_paths, "{uri}: {first}");
      assert!(
        first["details"]
          .as_array()
          .is_some_and(
            |issues| issues.iter().all(|issue| issue.get("code").is_some()
              && issue.get("message").is_some()
              && issue.get("path").is_some())
          ),
        "{uri}: {first}"
      );
      let (second_status, second) = post_json(&app, uri, body).await;
      assert_eq!(second_status, StatusCode::BAD_REQUEST);
      assert_eq!(first, second, "{uri}: ordering must be deterministic");
    }

    // `/v2/search` uses its route-level `onParseError` envelope: no `code`
    // and `error: "Invalid request body"`, even when an unrecognized key is
    // present alongside other issues.
    let search_body = serde_json::json!({
      "query": 5,
      "limit": 101,
      "objective": "agent metadata is stripped",
      "clientModel": "agent metadata is stripped",
      "sources": ["web", { "type": "news", "tbs": "x" }, "bogus"],
      "scrapeOptions": {
        "formats": [{ "type": "screenshot", "quality": 0 }],
        "timeout": 10,
        "mystery": true
      },
      "mystery": true
    });
    let (status, first) = post_json(&app, "/v2/search", search_body.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{first}");
    assert_eq!(first["success"], serde_json::json!(false));
    assert!(first.get("code").is_none(), "{first}");
    assert_eq!(first["error"], serde_json::json!("Invalid request body"));
    assert_eq!(
      detail_paths(&first),
      vec![
        serde_json::json!(["query"]),
        serde_json::json!(["limit"]),
        serde_json::json!(["sources", 1]),
        serde_json::json!(["sources", 2]),
        serde_json::json!(["scrapeOptions", "formats", 0, "quality"]),
        serde_json::json!(["scrapeOptions", "timeout"]),
        serde_json::json!(["scrapeOptions"]),
        serde_json::json!([]),
      ]
    );
    let (second_status, second) = post_json(&app, "/v2/search", search_body).await;
    assert_eq!(second_status, StatusCode::BAD_REQUEST);
    assert_eq!(first, second, "search ordering must be deterministic");

    // No unrecognized key: the generic "Bad Request" message is used.
    let (status, body) = post_json(
      &app,
      "/v2/map",
      serde_json::json!({ "url": "https://example.com", "limit": 0 }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], serde_json::json!("Bad Request"));
    assert_eq!(detail_paths(&body), vec![serde_json::json!(["limit"])]);

    // Path-pattern regex syntax issues join the same aggregation with paths.
    let (status, body) = post_json(
      &app,
      "/v2/crawl",
      serde_json::json!({
        "url": "https://example.com",
        "includePaths": ["(?=bad)"]
      }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
      detail_paths(&body),
      vec![serde_json::json!(["includePaths"])]
    );
    assert!(
      body["details"][0]["message"]
        .as_str()
        .is_some_and(|message| message.starts_with("Invalid includePaths pattern"))
    );
    assert_eq!(
      body["error"], body["details"][0]["message"],
      "a leading custom issue message becomes the error"
    );

    // Valid bodies reach the 200 path on every entrypoint.
    for (uri, body) in [
      (
        "/v2/scrape",
        serde_json::json!({ "url": "https://example.com", "formats": ["markdown"] }),
      ),
      (
        "/v2/crawl",
        serde_json::json!({ "url": "https://example.com", "scrapeOptions": { "formats": ["markdown"] } }),
      ),
      (
        "/v2/batch/scrape",
        serde_json::json!({ "urls": ["https://example.com"], "formats": ["markdown"] }),
      ),
      (
        "/v2/map",
        serde_json::json!({ "url": "https://example.com", "location": { "country": "XK" } }),
      ),
      (
        "/v2/search",
        serde_json::json!({ "query": "rust", "sources": ["web"], "limit": 5 }),
      ),
    ] {
      let (status, response) = post_json(&app, uri, body).await;
      assert_eq!(status, StatusCode::OK, "{uri}: {response}");
    }
  }

  #[tokio::test]
  async fn replay_validation_regressions_match_original_envelopes() {
    let app = validation_entry_app();

    // Scheme-less host:port/path is normalized instead of rejected as an
    // unsupported protocol.
    let (status, body) = post_json(
      &app,
      "/v2/scrape",
      serde_json::json!({ "url": "127.0.0.1:8099/a" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Invalid URL / unsupported protocol / bad webhook URL are `invalid_format`
    // issues, so validationErrorHandler renders the generic "Bad Request".
    for (uri, payload, expected_message) in [
      (
        "/v2/scrape",
        serde_json::json!({ "url": "not a url" }),
        "Invalid URL",
      ),
      (
        "/v2/scrape",
        serde_json::json!({ "url": "ftp://example.com/x" }),
        "URL uses unsupported protocol",
      ),
      (
        "/v2/crawl",
        serde_json::json!({ "url": "https://example.com", "webhook": "nope" }),
        "Invalid URL",
      ),
    ] {
      let (status, body) = post_json(&app, uri, payload).await;
      assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
      assert_eq!(body["success"], serde_json::json!(false), "{uri}");
      assert_eq!(body["code"], serde_json::json!("BAD_REQUEST"), "{uri}");
      assert_eq!(body["error"], serde_json::json!("Bad Request"), "{uri}");
      assert_eq!(
        body["details"][0]["code"],
        serde_json::json!("invalid_format"),
        "{uri}: {body}"
      );
      assert_eq!(
        body["details"][0]["message"],
        serde_json::json!(expected_message),
        "{uri}: {body}"
      );
    }

    // `/v2/search` route parse errors have no `code` and use
    // `error: "Invalid request body"`.
    for payload in [
      serde_json::json!({ "query": "x", "limitt": 1 }),
      serde_json::json!({}),
    ] {
      let (status, body) = post_json(&app, "/v2/search", payload).await;
      assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
      assert_eq!(body["success"], serde_json::json!(false));
      assert!(body.get("code").is_none(), "{body}");
      assert_eq!(body["error"], serde_json::json!("Invalid request body"));
      assert!(
        body["details"]
          .as_array()
          .is_some_and(|issues| !issues.is_empty()),
        "{body}"
      );
    }

    // `ignoreInvalidURLs: true` selects the no-URL-validation schema so the
    // controller can partition invalid URLs; explicit `false` validates them.
    let (status, body) = post_json(
      &app,
      "/v2/batch/scrape",
      serde_json::json!({
        "urls": ["https://example.com/a", "nope nope"],
        "ignoreInvalidURLs": true
      }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post_json(
      &app,
      "/v2/batch/scrape",
      serde_json::json!({
        "urls": ["https://example.com/a", "nope nope"],
        "ignoreInvalidURLs": false
      }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], serde_json::json!("BAD_REQUEST"));
    assert_eq!(body["error"], serde_json::json!("Bad Request"));
  }

  #[tokio::test]
  async fn request_timing_preserves_error_bodies_larger_than_the_metric_cap() {
    use axum::middleware::from_fn;
    use axum::routing::get;
    use axum::{Router, response::IntoResponse};
    use tower::ServiceExt;

    let payload = format!(
      "{{\"success\":false,\"code\":\"BAD_REQUEST\",\"error\":\"{}\"}}",
      "x".repeat(MAX_METRIC_ERROR_BODY_BYTES + 128 * 1024)
    );
    let expected = payload.clone();
    let app = Router::new()
      .route(
        "/v2/__metrics_large_error",
        get(move || {
          let payload = payload.clone();
          async move { (StatusCode::BAD_REQUEST, payload).into_response() }
        }),
      )
      .layer(from_fn(request_timing));

    let before = metric_counter(
      &firecrawl_telemetry::render_prometheus(),
      "http_request_errors_total",
      "version=\"v2\",method=\"GET\",route=\"/v2/__metrics_large_error\",status=\"400\",code=\"none\"",
    );
    let request = axum::http::Request::builder()
      .method("GET")
      .uri("/v2/__metrics_large_error")
      .body(axum::body::Body::empty())
      .expect("request");
    let response = match app.oneshot(request).await {
      Ok(response) => response,
      Err(never) => match never {},
    };
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
      .await
      .expect("large error body should stream through");
    assert_eq!(bytes.len(), expected.len());
    assert_eq!(bytes.as_ref(), expected.as_bytes());
    let after = metric_counter(
      &firecrawl_telemetry::render_prometheus(),
      "http_request_errors_total",
      "version=\"v2\",method=\"GET\",route=\"/v2/__metrics_large_error\",status=\"400\",code=\"none\"",
    );
    assert_eq!(after - before, 1.0);
  }
}
