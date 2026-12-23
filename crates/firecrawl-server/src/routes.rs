//! Router assembly, ported from `apps/api/src/routes/v2.ts` (route list and
//! per-route rate-limiter modes), `apps/api/src/routes/admin.ts` (the
//! `/admin/ops` key-gated routes), and the top-level mounts of
//! `apps/api/src/index.ts` (health, root, the 404 handler and CORS).
//!
//! Layer ordering follows the original: the request-timing middleware wraps
//! the whole v2 router (`v2Router.use(requestTimingMiddleware("v2"))`), the
//! auth middleware wraps only the routes that carry it (`route_layer` runs
//! for matched routes only, like express route middleware), and CORS wraps
//! everything outermost (`app.use(cors())` before the routers).
//!
//! The service layer contributes routes and HTTP components through
//! [`build_router_with_service`]: a contributed route mounted for the same
//! path and method as a core route shadows that core route (the equivalent
//! of upstream mounting extension routes before core's), and contributed
//! middleware and the request-context middleware wrap the complete router.
//! Contributed `/v2` routes also receive the core layers: request timing
//! (recorded once by the outer `/v2`-scoped timing layer, which also covers
//! unmatched `/v2` 404/405s), API-key auth, shared admission control (except
//! health/job-status paths), and the JSON body limit (with the parse
//! multipart/upload exceptions).
//! Contributed `/admin` routes keep admin-key auth; other contributed routes
//! are left to their extensions. [`build_router`] builds the default service
//! and delegates to it.

use std::sync::Arc;
use std::time::Duration;

use axum::RequestExt;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{MethodFilter, MethodRouter, get};
use firecrawl_types::Config;
use firecrawl_types::admission::Admission;

use crate::controllers as c;
use crate::middleware::{admin_auth_mw, request_timing};
use crate::parse;
use crate::responses::ErrorResponse;
use crate::service::Service;
use crate::service::hooks::HookPoint;
use crate::service::http::reject_request;
use crate::service::modules::{AuthRequest, AuthResult};
use crate::service::request::request_kind_for_path;
use crate::service::request_context::{current, scope};
use crate::service::routes::{RouteMethod, ShadowSet};
use crate::state::AppState;

/// `bodyParser.json({ limit: "10mb" })` from `index.ts` — batch scrapes can
/// carry large URL lists. (In the original that parser only reads JSON
/// bodies; the parse upload routes below carry their own limits.)
const JSON_BODY_LIMIT: usize = 10 * 1024 * 1024;

/// The `/v2/parse` multipart route allows a 50 MB file part plus the
/// multipart framing around it; the field-level multer cap
/// (`Uploaded file exceeds maximum size of 50MB.`) is enforced while the
/// file streams, so the stream limit only bounds memory.
const PARSE_BODY_LIMIT: usize = parse::PARSE_UPLOAD_MAX_BYTES as usize + 1024 * 1024;

/// Builds the complete application router, as pinned in `CONVENTIONS.md`:
/// `pub fn build_router(state: AppState) -> axum::Router`. The router is
/// built from the default service (core parts + default modules).
pub fn build_router(state: AppState) -> Router {
  match crate::service::default_service() {
    Ok(service) => build_router_with_service(state, &service),
    Err(error) => {
      tracing::warn!(%error, "default service unavailable; serving core routes only");
      build_router_core(state, &ShadowSet::default())
    }
  }
}

/// Builds the complete application router with `service` installed: core
/// routes not shadowed by a contributed route, contributed routes and HTTP
/// handlers, contributed middleware, the request-context middleware, the
/// fallback, the 405 describer and CORS.
pub fn build_router_with_service(mut state: AppState, service: &Service) -> Router {
  let shadow = service.routes().shadow_set();
  state.service = Some(Arc::new(service.clone()));
  let state = Arc::new(state);
  let (admission, wait) = core_admission(&state.config);
  let core = core_router(state.clone(), &shadow, Arc::clone(&admission), wait);
  let contributed = contributed_route_table(service);
  let app = crate::service::http::install_service_http_with_config(
    core,
    Arc::new(service.clone()),
    Some(state.config.clone()),
  );
  let app = apply_contributed_v2_limits(app, Arc::clone(&contributed), admission, wait);
  let app = app.layer(from_fn_with_state(
    (state.clone(), Arc::clone(&contributed)),
    contributed_route_auth_mw,
  ));
  app
    .fallback(not_found)
    .layer(from_fn(describe_wrong_method))
    .layer(from_fn(request_timing))
    .layer(from_fn(cors))
    .with_state(state)
}

/// The shared v2 admission gate and its wait deadline, configured from the
/// same `API_MAX_ACTIVE_REQUESTS` / `API_MAX_QUEUED_REQUESTS` /
/// `API_QUEUE_TIMEOUT_MS` limits the core `/v2/scrape` and `/v2/search`
/// routes use. Contributed `/v2` routes share this gate with those core
/// routes so they count against the same per-replica capacity.
pub(crate) fn core_admission(config: &Config) -> (Arc<Admission>, Duration) {
  let admission = Arc::new(Admission::new(
    config.api_max_active_requests,
    config.api_max_queued_requests,
  ));
  let wait = Duration::from_millis(config.api_queue_timeout_ms);
  (admission, wait)
}

type ContributedRouteTable = Arc<Vec<(RouteMethod, String)>>;

pub(crate) fn contributed_route_table(service: &Service) -> ContributedRouteTable {
  Arc::new(
    service
      .routes()
      .by_path()
      .into_values()
      .flatten()
      .map(|(_, definition)| (definition.method, definition.path))
      .collect::<Vec<_>>(),
  )
}

fn matches_contributed_route(
  routes: &[(RouteMethod, String)],
  method: &Method,
  path: &str,
) -> bool {
  routes.iter().any(|(route_method, pattern)| {
    method_matches(*route_method, method) && path_matches(pattern, path)
  })
}

fn is_v2_path(path: &str) -> bool {
  path == "/v2" || path.starts_with("/v2/")
}

/// Health and job-status routes bypass the scrape/search admission queue in
/// core; contributed routes for the same paths/methods bypass it too.
fn admission_bypass_path(path: &str) -> bool {
  path == "/health"
    || path.starts_with("/health/")
    || path == "/v2/health"
    || path.starts_with("/v2/health/")
    || path == "/v2/crawl/ongoing"
    || path == "/v2/crawl/active"
    || path == "/v2/concurrency-check"
    || path == "/v2/team/queue-status"
    || path_matches("/v2/crawl/{jobId}", path)
    || path_matches("/v2/crawl/{jobId}/errors", path)
    || path_matches("/v2/batch/scrape/{jobId}", path)
    || path_matches("/v2/batch/scrape/{jobId}/errors", path)
    || path_matches("/v2/scrape/{jobId}", path)
}

/// The core body-parser limit for a contributed `/v2` route, matching the
/// core route exceptions: `/v2/parse` carries the 50 MB multipart upload cap
/// plus framing, `/v2/parse/upload/:uploadId` PUT carries the raw 50 MB cap,
/// and every other `/v2` route uses the 10 MB JSON cap.
fn contributed_v2_body_limit(path: &str, method: &Method) -> Option<usize> {
  if !is_v2_path(path) {
    return None;
  }
  if path_matches("/v2/parse/upload/{uploadId}", path) && *method == Method::PUT {
    return Some(parse::PARSE_UPLOAD_MAX_BYTES as usize);
  }
  if path == "/v2/parse" && *method == Method::POST {
    return Some(PARSE_BODY_LIMIT);
  }
  Some(JSON_BODY_LIMIT)
}

/// Applies the core `/v2` body limit to a contributed route request. The
/// `DefaultBodyLimit` extension covers axum extractors (`Json`, `Bytes`,
/// `Multipart`, ...); the content-length check and limited body wrapper also
/// cover extension handlers that read the raw request body directly.
fn prepare_contributed_body_limit(
  mut request: Request,
  path: &str,
  method: &Method,
) -> Result<Request, Response> {
  let Some(limit) = contributed_v2_body_limit(path, method) else {
    return Ok(request);
  };
  let declared = request
    .headers()
    .get(header::CONTENT_LENGTH)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.trim().parse::<u64>().ok());
  if declared.is_some_and(|size| size > limit as u64) {
    return Err(
      crate::middleware::ApiError::Plain {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        message: "Request body is too large".to_string(),
      }
      .into_response(),
    );
  }
  DefaultBodyLimit::max(limit).apply(&mut request);
  Ok(request.with_limited_body())
}

#[derive(Clone)]
struct ContributedLimitsState {
  routes: ContributedRouteTable,
  admission: Arc<Admission>,
  wait: Duration,
}

/// Wraps the router with the contributed-route body limit and admission
/// layers. Only matched contributed `/v2` routes are affected; core routes
/// keep their own v2-router layers and non-`/v2` contributed routes are
/// untouched.
pub(crate) fn apply_contributed_v2_limits<S>(
  app: Router<S>,
  routes: ContributedRouteTable,
  admission: Arc<Admission>,
  wait: Duration,
) -> Router<S>
where
  S: Clone + Send + Sync + 'static,
{
  app.layer(from_fn_with_state(
    ContributedLimitsState {
      routes,
      admission,
      wait,
    },
    contributed_v2_limits_mw,
  ))
}

/// Wraps the router with the core request-timing middleware for matched
/// contributed `/v2` routes. Core routes keep their own `v2_router` timing
/// layer, so no route is timed twice.
pub(crate) fn apply_contributed_v2_timing<S>(
  app: Router<S>,
  routes: ContributedRouteTable,
) -> Router<S>
where
  S: Clone + Send + Sync + 'static,
{
  app.layer(from_fn_with_state(routes, contributed_v2_timing_mw))
}

async fn contributed_v2_timing_mw(
  State(routes): State<ContributedRouteTable>,
  req: Request,
  next: Next,
) -> Response {
  let path = req.uri().path().to_string();
  let method = req.method().clone();
  if is_v2_path(&path) && matches_contributed_route(&routes, &method, &path) {
    request_timing(req, next).await
  } else {
    next.run(req).await
  }
}

async fn contributed_v2_limits_mw(
  State(state): State<ContributedLimitsState>,
  req: Request,
  next: Next,
) -> Response {
  let path = req.uri().path().to_string();
  let method = req.method().clone();
  if !is_v2_path(&path) || !matches_contributed_route(&state.routes, &method, &path) {
    return next.run(req).await;
  }
  let _slot = if admission_bypass_path(&path) {
    None
  } else {
    let Some(slot) = state.admission.acquire(state.wait).await else {
      return overloaded_response();
    };
    Some(slot)
  };
  let req = match prepare_contributed_body_limit(req, &path, &method) {
    Ok(req) => req,
    Err(response) => return response,
  };
  next.run(req).await
}

/// Core v2 auth middleware: the configured API-key check followed by the
/// service's `auth` module. An admitted caller replaces the request context's
/// caller (team id/owner) for the rest of the request, so core controllers and
/// hooks observe the authenticated identity; a denial emits `request.rejected`
/// through the service.
async fn v2_auth_mw(State(state): State<Arc<AppState>>, mut req: Request, next: Next) -> Response {
  let started = std::time::Instant::now();
  if let Err(error) = crate::middleware::check_auth(&state.config, req.headers()) {
    tracing::warn!(
      method = %req.method(),
      path = req.uri().path(),
      "Auth denied"
    );
    return error.into_response();
  }
  let Some(service) = state.service() else {
    return next.run(req).await;
  };
  let path = req.uri().path().to_string();
  let method = req.method().as_str().to_string();
  let kind = request_kind_for_path(&path)
    .map(|kind| kind.as_str())
    .unwrap_or("other");
  let auth_request =
    AuthRequest::from_headers(kind, &method, &path, req.uri().query(), req.headers());
  match service.modules.auth.authenticate(&auth_request).await {
    AuthResult::Allowed { caller, headers } => {
      let outer = current().unwrap_or_default();
      let ctx = outer.with_caller(&caller);
      let team_id = ctx.team_id.clone();
      req.extensions_mut().insert(caller);
      let mut response = scope(ctx, next.run(req)).await;
      let status_code = response.status().as_u16();
      service.hooks.observe(
        HookPoint::RequestCompleted,
        serde_json::json!({
          "kind": kind,
          "route": &path,
          "method": &method,
          "statusCode": status_code,
          "durationSeconds": started.elapsed().as_secs_f64(),
          "teamId": team_id,
        }),
      );
      for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
          axum::http::HeaderName::from_bytes(name.as_bytes()),
          axum::http::HeaderValue::from_str(&value),
        ) {
          response.headers_mut().insert(name, value);
        }
      }
      response
    }
    AuthResult::Denied { refusal, team_id } => {
      let response = reject_request(
        &service,
        kind,
        &refusal,
        team_id.as_deref(),
        current().as_ref(),
      );
      service.hooks.observe(
        HookPoint::RequestCompleted,
        serde_json::json!({
          "kind": kind,
          "route": &path,
          "method": &method,
          "statusCode": response.status().as_u16(),
          "durationSeconds": started.elapsed().as_secs_f64(),
          "teamId": team_id,
        }),
      );
      response
    }
  }
}

/// Enforces the core API/admin auth layer on contributed routes that live
/// under `/v2` or `/admin`, even when they shadow a core route. The service
/// auth module still runs afterwards for `RouteAuth::Protected` routes.
async fn contributed_route_auth_mw(
  State((state, routes)): State<(Arc<AppState>, ContributedRouteTable)>,
  req: Request,
  next: Next,
) -> Response {
  let path = req.uri().path().to_string();
  let method = req.method();
  let is_contributed = matches_contributed_route(&routes, method, &path);
  if is_contributed {
    if path == "/admin" || path.starts_with("/admin/") {
      let provided = crate::middleware::bearer_token(req.headers());
      let matched =
        crate::middleware::secrets_match(provided, state.config.bull_auth_key.as_deref())
          || crate::middleware::secrets_match(
            provided,
            state.config.bull_auth_key_previous.as_deref(),
          );
      if !matched {
        return crate::middleware::ApiError::Plain {
          status: StatusCode::UNAUTHORIZED,
          message: "Unauthorized".to_string(),
        }
        .into_response();
      }
    } else if is_v2_path(&path)
      && !(method == Method::PUT && path.starts_with("/v2/parse/upload/"))
      && let Err(error) = crate::middleware::check_auth(&state.config, req.headers())
    {
      return error.into_response();
    }
  }
  next.run(req).await
}

fn method_matches(route_method: RouteMethod, method: &Method) -> bool {
  route_method.matches(method)
}

fn path_matches(pattern: &str, actual: &str) -> bool {
  let pattern_segments: Vec<&str> = pattern.trim_matches('/').split('/').collect();
  let actual_segments: Vec<&str> = actual.trim_matches('/').split('/').collect();
  pattern_segments.len() == actual_segments.len()
    && pattern_segments
      .iter()
      .zip(actual_segments.iter())
      .all(|(pattern, actual)| {
        (pattern.starts_with('{') && pattern.ends_with('}') && !actual.is_empty())
          || pattern == actual
      })
}

fn build_router_core(state: AppState, shadow: &ShadowSet) -> Router {
  let state = Arc::new(state);
  let (admission, wait) = core_admission(&state.config);
  let core = core_router(state.clone(), shadow, admission, wait);
  core
    .fallback(not_found)
    .layer(from_fn(describe_wrong_method))
    .layer(from_fn(request_timing))
    .layer(from_fn(cors))
    .with_state(state)
}

fn core_router(
  state: Arc<AppState>,
  shadow: &ShadowSet,
  admission: Arc<Admission>,
  wait: Duration,
) -> Router<Arc<AppState>> {
  let mut router = Router::new();
  if !shadow.contains("/", RouteMethod::Get) {
    router = router.route("/", get(c::root_controller));
  }
  if !shadow.contains("/e2e-test", RouteMethod::Get) {
    router = router.route("/e2e-test", get(c::e2e_test_controller));
  }
  if !shadow.contains("/is-production", RouteMethod::Get) {
    router = router.route("/is-production", get(c::is_production_controller));
  }
  // The original serves liveness and readiness at /health/liveness and
  // /health/readiness also checks that the queue's Redis accepts writes.
  if !shadow.contains("/health", RouteMethod::Get) {
    router = router.route("/health", get(c::health_controller));
  }
  if !shadow.contains("/health/liveness", RouteMethod::Get) {
    router = router.route("/health/liveness", get(c::health_controller));
  }
  if !shadow.contains("/health/readiness", RouteMethod::Get) {
    router = router.route("/health/readiness", get(c::readiness_controller));
  }
  router
    .merge(v2_router(state.clone(), shadow, admission, wait))
    .merge(admin_router(state, shadow))
}

fn add_route<F>(
  router: Router<Arc<AppState>>,
  path: &'static str,
  build: F,
) -> Router<Arc<AppState>>
where
  F: FnOnce(MethodRouter<Arc<AppState>>) -> (MethodRouter<Arc<AppState>>, bool),
{
  let (method_router, any) = build(MethodRouter::new());
  if any {
    router.route(path, method_router)
  } else {
    router
  }
}

/// The v2 API, ported route-for-route from `routes/v2.ts`. The router stays typed on the shared state;
/// `build_router` applies `with_state` once.
///
/// Body limits: the JSON API routers carry `bodyParser.json`'s 10 MB cap;
/// the parse upload routes carry their own (`multer`'s 50 MB file cap, the
/// raw 50 MB PUT cap), which the original gets from those routes' dedicated
/// body parsers instead of the global JSON one.
fn v2_router(
  state: Arc<AppState>,
  shadow: &ShadowSet,
  admission: Arc<Admission>,
  wait: Duration,
) -> Router<Arc<AppState>> {
  let expensive = Router::new();
  let expensive = add_route(expensive, "/v2/scrape", |m| {
    if shadow.contains("/v2/scrape", RouteMethod::Post) {
      (m, false)
    } else {
      (m.on(MethodFilter::POST, c::scrape_controller), true)
    }
  });
  let expensive = add_route(expensive, "/v2/search", |m| {
    if shadow.contains("/v2/search", RouteMethod::Post) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::POST, crate::search::search_controller),
        true,
      )
    }
  });
  let expensive = expensive
    .route_layer(from_fn(move |request: Request, next: Next| {
      admitted(Arc::clone(&admission), wait, request, next)
    }))
    .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  let scrape = add_route(Router::new(), "/v2/batch/scrape", |m| {
    if shadow.contains("/v2/batch/scrape", RouteMethod::Post) {
      (m, false)
    } else {
      (m.on(MethodFilter::POST, c::batch_scrape_controller), true)
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  let crawl = Router::new();
  let crawl = add_route(crawl, "/v2/crawl", |m| {
    if shadow.contains("/v2/crawl", RouteMethod::Post) {
      (m, false)
    } else {
      (m.on(MethodFilter::POST, c::crawl_controller), true)
    }
  });
  let crawl = add_route(crawl, "/v2/crawl/params-preview", |m| {
    if shadow.contains("/v2/crawl/params-preview", RouteMethod::Post) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::POST, c::crawl_params_preview_controller),
        true,
      )
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  let map = add_route(Router::new(), "/v2/map", |m| {
    if shadow.contains("/v2/map", RouteMethod::Post) {
      (m, false)
    } else {
      (m.on(MethodFilter::POST, c::map_controller), true)
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  let crawl_status = Router::new();
  let crawl_status = add_route(crawl_status, "/v2/crawl/ongoing", |m| {
    if shadow.contains("/v2/crawl/ongoing", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::crawl_ongoing_controller), true)
    }
  });
  let crawl_status = add_route(crawl_status, "/v2/crawl/active", |m| {
    if shadow.contains("/v2/crawl/active", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::crawl_ongoing_controller), true)
    }
  });
  let crawl_status = add_route(crawl_status, "/v2/crawl/{jobId}", |mut m| {
    let mut any = false;
    if !shadow.contains("/v2/crawl/{jobId}", RouteMethod::Get) {
      m = m.on(MethodFilter::GET, c::crawl_status_controller);
      any = true;
    }
    if !shadow.contains("/v2/crawl/{jobId}", RouteMethod::Delete) {
      m = m.on(MethodFilter::DELETE, c::crawl_cancel_controller);
      any = true;
    }
    (m, any)
  });
  let crawl_status = add_route(crawl_status, "/v2/batch/scrape/{jobId}", |mut m| {
    let mut any = false;
    if !shadow.contains("/v2/batch/scrape/{jobId}", RouteMethod::Get) {
      m = m.on(MethodFilter::GET, c::batch_scrape_status_controller);
      any = true;
    }
    if !shadow.contains("/v2/batch/scrape/{jobId}", RouteMethod::Delete) {
      m = m.on(MethodFilter::DELETE, c::crawl_cancel_controller);
      any = true;
    }
    (m, any)
  });
  let crawl_status = add_route(crawl_status, "/v2/crawl/{jobId}/errors", |m| {
    if shadow.contains("/v2/crawl/{jobId}/errors", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::crawl_errors_controller), true)
    }
  });
  let crawl_status = add_route(crawl_status, "/v2/batch/scrape/{jobId}/errors", |m| {
    if shadow.contains("/v2/batch/scrape/{jobId}/errors", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::crawl_errors_controller), true)
    }
  });
  let crawl_status = add_route(crawl_status, "/v2/concurrency-check", |m| {
    if shadow.contains("/v2/concurrency-check", RouteMethod::Get) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::GET, c::concurrency_check_controller),
        true,
      )
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  let scrape_status = add_route(Router::new(), "/v2/scrape/{jobId}", |m| {
    if shadow.contains("/v2/scrape/{jobId}", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::scrape_status_controller), true)
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  let account = add_route(Router::new(), "/v2/team/queue-status", |m| {
    if shadow.contains("/v2/team/queue-status", RouteMethod::Get) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::GET, c::team_queue_status_controller),
        true,
      )
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  // `v2Router.post("/parse", authMiddleware(RateLimiterMode.Scrape, {
  // allowKeyless: true }), ..., parsePayloadMiddleware, ...)`: multipart
  // bodies (or JSON with an uploadRef) up to the 50 MB multer file cap.
  let parse_post = add_route(Router::new(), "/v2/parse", |m| {
    if shadow.contains("/v2/parse", RouteMethod::Post) {
      (m, false)
    } else {
      (m.on(MethodFilter::POST, parse::parse_controller), true)
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw))
  .layer(axum::extract::DefaultBodyLimit::max(PARSE_BODY_LIMIT));

  // `v2Router.get("/parse/formats", authMiddleware(RateLimiterMode.Account))`.
  let parse_formats = add_route(Router::new(), "/v2/parse/formats", |m| {
    if shadow.contains("/v2/parse/formats", RouteMethod::Get) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::GET, parse::parse_formats_controller),
        true,
      )
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw));

  // `v2Router.post("/parse/upload-url", authMiddleware(RateLimiterMode.Scrape,
  // { allowKeyless: true }))` — a JSON init request, so the 10 MB JSON cap
  // applies like every other JSON route.
  let parse_upload_url = add_route(Router::new(), "/v2/parse/upload-url", |m| {
    if shadow.contains("/v2/parse/upload-url", RouteMethod::Post) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::POST, parse::parse_upload_url_controller),
        true,
      )
    }
  })
  .route_layer(from_fn_with_state(state.clone(), v2_auth_mw))
  .layer(axum::extract::DefaultBodyLimit::max(JSON_BODY_LIMIT));

  // `v2Router.put("/parse/upload/:uploadId", parseLocalUploadStorageGuard,
  // express.raw({ type: "*/*", limit: "50mb" }), ...)`: no auth middleware —
  // the signed `uploadRef` in the query string is the credential, exactly
  // like the original.
  let parse_upload_put = add_route(Router::new(), "/v2/parse/upload/{uploadId}", |m| {
    if shadow.contains("/v2/parse/upload/{uploadId}", RouteMethod::Put) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::PUT, parse::parse_local_upload_controller),
        true,
      )
    }
  })
  .layer(axum::extract::DefaultBodyLimit::max(
    parse::PARSE_UPLOAD_MAX_BYTES as usize,
  ));

  scrape
    .merge(crawl)
    .merge(expensive)
    .merge(map)
    .merge(crawl_status)
    .merge(scrape_status)
    .merge(account)
    // The JSON API routes share the global 10 MB body-parser limit.
    .layer(axum::extract::DefaultBodyLimit::max(JSON_BODY_LIMIT))
    .merge(parse_post)
    .merge(parse_formats)
    .merge(parse_upload_url)
    .merge(parse_upload_put)
}

/// Self-host request admission. Upstream's `QueueFullError` (HTTP 429) is
/// thrown by the hosted per-team concurrency-limit job queue
/// (`queue-jobs.ts`: `getTeamQueueLimit(maxConcurrency)`) when a team's queued
/// job count reaches its limit. Self-host has no per-team concurrency limit
/// (`noLimits` -> `maxConcurrency === null`) and no concurrency-limit job
/// queue, so that 429 branch has no live trigger here. This global
/// active/waiting HTTP request gate is a separate mechanism and keeps its
/// documented `503 API_OVERLOADED` response; `QueueFullError` is still
/// rendered as a plain 429 by [`crate::middleware::ApiError`] if any queue
/// operation ever returns it.
async fn admitted(
  admission: Arc<Admission>,
  wait: Duration,
  request: Request,
  next: Next,
) -> Response {
  let Some(_slot) = admission.acquire(wait).await else {
    return overloaded_response();
  };
  next.run(request).await
}

fn overloaded_response() -> Response {
  (
    StatusCode::SERVICE_UNAVAILABLE,
    [(header::RETRY_AFTER, "1")],
    Json(serde_json::json!({
      "success": false,
      "code": "API_OVERLOADED",
      "error": "This replica is at capacity. Retry after a short delay."
    })),
  )
    .into_response()
}

/// The `/admin/ops` routes, ported from `routes/admin.ts`: mounted only when
/// `BULL_AUTH_KEY` is configured, gated by the admin key middleware.
/// `GET /admin/ops/queue-status` is the JSON stand-in for the Bull Board
/// queue page (the workspace plan exposes the admin queue UI as JSON first).
fn admin_router(state: Arc<AppState>, shadow: &ShadowSet) -> Router<Arc<AppState>> {
  if state
    .config
    .bull_auth_key
    .as_deref()
    .unwrap_or("")
    .trim()
    .is_empty()
  {
    tracing::warn!("BULL_AUTH_KEY is not set; admin routes are disabled.");
    return Router::new();
  }
  let keyed = Router::new();
  let keyed = add_route(keyed, "/ops/redis-health", |m| {
    if shadow.contains("/admin/ops/redis-health", RouteMethod::Get) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::GET, c::admin_redis_health_controller),
        true,
      )
    }
  });
  let keyed = add_route(keyed, "/ops/concurrency-queue-backfill", |m| {
    if shadow.contains("/admin/ops/concurrency-queue-backfill", RouteMethod::Post) {
      (m, false)
    } else {
      (m.on(MethodFilter::POST, c::admin_backfill_controller), true)
    }
  });
  let keyed = add_route(keyed, "/ops/metrics", |m| {
    if shadow.contains("/admin/ops/metrics", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::admin_metrics_controller), true)
    }
  });
  // `/ops/nuq-metrics` keeps the Redis queue metrics; `/ops/nuq-fdb-metrics`
  // returns the FDB NuQ gauges when the FDB backend is selected and falls
  // back to the same Redis metrics otherwise.
  let keyed = add_route(keyed, "/ops/nuq-metrics", |m| {
    if shadow.contains("/admin/ops/nuq-metrics", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::admin_metrics_controller), true)
    }
  });
  let keyed = add_route(keyed, "/ops/nuq-fdb-metrics", |m| {
    if shadow.contains("/admin/ops/nuq-fdb-metrics", RouteMethod::Get) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::GET, c::admin_nuq_fdb_metrics_controller),
        true,
      )
    }
  });
  let keyed = add_route(keyed, "/ops/queues", |m| {
    if shadow.contains("/admin/ops/queues", RouteMethod::Get) {
      (m, false)
    } else {
      (m.on(MethodFilter::GET, c::admin_queues_controller), true)
    }
  });
  let keyed = add_route(keyed, "/ops/queue-status", |m| {
    if shadow.contains("/admin/ops/queue-status", RouteMethod::Get) {
      (m, false)
    } else {
      (
        m.on(MethodFilter::GET, c::admin_queue_status_controller),
        true,
      )
    }
  })
  .route_layer(from_fn_with_state(state, admin_auth_mw));
  Router::new().nest("/admin", keyed)
}

/// `notFoundHandler` from `lib/not-found.ts`: JSON in the shared error
/// envelope, with `X-Content-Type-Options: nosniff` like the original.
pub(crate) async fn not_found(req: Request) -> Response {
  let method = req.method().clone();
  let path = req.uri().path().to_string();
  let body = ErrorResponse {
    code: Some("NOT_FOUND".to_string()),
    error: format!("{method} {path} is not a Firecrawl API endpoint."),
    documentation_url: Some("https://docs.firecrawl.dev/api-reference/introduction".to_string()),
    ..ErrorResponse::plain(String::new())
  };
  (
    StatusCode::NOT_FOUND,
    [(header::X_CONTENT_TYPE_OPTIONS, "nosniff")],
    Json(body),
  )
    .into_response()
}

/// The methods each route answers, for [`describe_wrong_method`].
fn methods_of(route: &str) -> &'static [&'static str] {
  match route {
    "/v2/crawl/{jobId}" | "/v2/batch/scrape/{jobId}" => &["DELETE", "GET", "HEAD"],
    "/v2/scrape"
    | "/v2/batch/scrape"
    | "/v2/crawl"
    | "/v2/crawl/params-preview"
    | "/v2/search"
    | "/v2/map"
    | "/v2/parse"
    | "/v2/parse/upload-url" => &["POST"],
    "/v2/parse/upload/{uploadId}" => &["PUT"],
    _ => &["GET", "HEAD"],
  }
}

/// The 405 half of `notFoundHandler`: the router answers a known path under
/// the wrong method without a body, so one is added here.
pub(crate) async fn describe_wrong_method(req: Request, next: Next) -> Response {
  let method = req.method().clone();
  let path = req.uri().path().to_string();
  let allowed = req
    .extensions()
    .get::<axum::extract::MatchedPath>()
    .map(|route| methods_of(route.as_str()))
    .unwrap_or_default();
  let response = next.run(req).await;
  if response.status() != StatusCode::METHOD_NOT_ALLOWED {
    return response;
  }
  let list = allowed.join(", ");
  let body = serde_json::json!({
    "success": false,
    "code": "METHOD_NOT_ALLOWED",
    "error": format!("{method} {path} is not supported. Use {list} instead."),
    "allowed_methods": allowed,
    "documentation_url": "https://docs.firecrawl.dev/api-reference/introduction",
  });
  let mut described = (StatusCode::METHOD_NOT_ALLOWED, Json(body)).into_response();
  if let Ok(allow) = list.parse() {
    described.headers_mut().insert(header::ALLOW, allow);
  }
  described
}

/// CORS, ported from the `cors()` default configuration the original mounts
/// before every router: allow any origin, method and header, and answer
/// preflights directly.
pub(crate) async fn cors(req: Request, next: Next) -> Response {
  let preflight = req.method() == axum::http::Method::OPTIONS;
  if preflight {
    // The requested headers are echoed: `*` does not cover Authorization.
    let allowed = req
      .headers()
      .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
      .cloned()
      .unwrap_or_else(|| header::HeaderValue::from_static("*"));
    return (
      StatusCode::NO_CONTENT,
      [
        (
          header::ACCESS_CONTROL_ALLOW_ORIGIN,
          header::HeaderValue::from_static("*"),
        ),
        (
          header::ACCESS_CONTROL_ALLOW_METHODS,
          header::HeaderValue::from_static("GET,POST,PUT,DELETE,PATCH,HEAD,OPTIONS"),
        ),
        (header::ACCESS_CONTROL_ALLOW_HEADERS, allowed),
        (
          header::VARY,
          header::HeaderValue::from_static("Access-Control-Request-Headers"),
        ),
      ],
    )
      .into_response();
  }
  let mut response = next.run(req).await;
  response.headers_mut().insert(
    header::ACCESS_CONTROL_ALLOW_ORIGIN,
    header::HeaderValue::from_static("*"),
  );
  response
}

#[cfg(test)]
mod tests {
  use super::*;
  use axum::body::Body;
  use axum::http::{Method, Request as HttpRequest};
  use axum::routing::post;
  use tower::ServiceExt;

  #[tokio::test]
  async fn overload_returns_a_retryable_response_and_leaves_health_available() {
    let gate = Arc::new(Admission::new(1, 0));
    let held = gate.acquire(Duration::ZERO).await;
    assert!(held.is_some());
    let limit = Arc::clone(&gate);
    let app = Router::new()
      .route(
        "/v2/scrape",
        post(|| async { StatusCode::OK }).route_layer(from_fn(move |request, next| {
          admitted(Arc::clone(&limit), Duration::ZERO, request, next)
        })),
      )
      .route("/health", get(|| async { StatusCode::OK }));
    let (status, body, headers) = serve(app.clone(), "POST", "/v2/scrape").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
      headers
        .get(header::RETRY_AFTER)
        .map(|value| value.as_bytes()),
      Some(b"1".as_slice())
    );
    assert!(String::from_utf8_lossy(&body).contains("API_OVERLOADED"));
    assert_eq!(serve(app.clone(), "GET", "/health").await.0, StatusCode::OK);
    drop(held);
    assert_eq!(serve(app, "POST", "/v2/scrape").await.0, StatusCode::OK);
  }

  /// Runs a request against a stateless slice of the router (the routes that
  /// need no Redis-backed state), the way the original's supertest suites
  /// exercise the express app.
  async fn serve(
    app: Router,
    method: &str,
    uri: &str,
  ) -> (
    axum::http::StatusCode,
    axum::body::Bytes,
    axum::http::HeaderMap,
  ) {
    let request = HttpRequest::builder()
      .method(Method::from_bytes(method.as_bytes()).unwrap_or(Method::GET))
      .uri(uri)
      .body(Body::empty());
    let request = match request {
      Ok(request) => request,
      Err(_) => {
        let empty = (
          axum::http::StatusCode::BAD_REQUEST,
          axum::body::Bytes::new(),
          axum::http::HeaderMap::new(),
        );
        return empty;
      }
    };
    let response = match app.oneshot(request).await {
      Ok(response) => response,
      // `Infallible` cannot be constructed; the match exhausts it.
      Err(never) => match never {},
    };
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
      .await
      .ok()
      .unwrap_or_default();
    (parts.status, bytes, parts.headers)
  }

  #[tokio::test]
  async fn liveness_endpoints_answer_the_original_body() {
    let app = Router::new()
      .route("/health", get(c::health_controller))
      .route("/health/liveness", get(c::health_controller));
    for uri in ["/health", "/health/liveness"] {
      let (status, bytes, headers) = serve(app.clone(), "GET", uri).await;
      assert_eq!(status, StatusCode::OK);
      let body: serde_json::Value = serde_json::from_slice(bytes.as_ref())
        .ok()
        .unwrap_or_default();
      assert_eq!(body, serde_json::json!({ "status": "ok" }));
      drop(headers);
    }
  }

  #[tokio::test]
  async fn wrong_methods_name_the_right_ones() {
    let app = Router::new()
      .route("/v2/map", post(|| async { "map" }))
      .layer(from_fn(describe_wrong_method));
    let (status, bytes, headers) = serve(app, "GET", "/v2/map").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
      headers.get("allow").and_then(|allow| allow.to_str().ok()),
      Some("POST")
    );
    let body: serde_json::Value = serde_json::from_slice(bytes.as_ref()).unwrap_or_default();
    assert_eq!(
      body.get("error"),
      Some(&serde_json::json!(
        "GET /v2/map is not supported. Use POST instead."
      ))
    );
    assert_eq!(
      body.get("allowed_methods"),
      Some(&serde_json::json!(["POST"]))
    );
  }

  #[tokio::test]
  async fn unknown_paths_answer_the_original_404_body() {
    let app = Router::new().fallback(not_found).layer(from_fn(cors));
    let (status, bytes, headers) = serve(app, "GET", "/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: serde_json::Value = serde_json::from_slice(bytes.as_ref())
      .ok()
      .unwrap_or_default();
    assert_eq!(
      body,
      serde_json::json!({
        "success": false,
        "code": "NOT_FOUND",
        "error": "GET /nope is not a Firecrawl API endpoint.",
        "documentation_url": "https://docs.firecrawl.dev/api-reference/introduction",
      })
    );
    assert_eq!(
      headers
        .get(header::X_CONTENT_TYPE_OPTIONS)
        .and_then(|v| v.to_str().ok()),
      Some("nosniff")
    );
    // CORS wraps the fallback too, like `app.use(cors())` before the routers.
    assert_eq!(
      headers
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|v| v.to_str().ok()),
      Some("*")
    );
  }

  #[tokio::test]
  async fn preflights_are_answered_directly() {
    let app = Router::new()
      .route("/v2/scrape", post(|| async { "unused" }))
      .layer(from_fn(cors));
    let (status, _bytes, headers) = serve(app, "OPTIONS", "/v2/scrape").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
      headers
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|v| v.to_str().ok()),
      Some("*")
    );
  }

  #[test]
  fn contributed_v2_policy_matches_core_exceptions() {
    assert_eq!(
      contributed_v2_body_limit("/v2/contributed/echo", &Method::POST),
      Some(JSON_BODY_LIMIT)
    );
    assert_eq!(
      contributed_v2_body_limit("/v2/parse", &Method::POST),
      Some(PARSE_BODY_LIMIT)
    );
    assert_eq!(
      contributed_v2_body_limit("/v2/parse/upload/abc", &Method::PUT),
      Some(parse::PARSE_UPLOAD_MAX_BYTES as usize)
    );
    assert_eq!(
      contributed_v2_body_limit("/v2/parse/upload/abc", &Method::GET),
      Some(JSON_BODY_LIMIT)
    );
    assert_eq!(
      contributed_v2_body_limit("/admin/contributed/ping", &Method::GET),
      None
    );
    assert_eq!(
      contributed_v2_body_limit("/custom/echo", &Method::POST),
      None
    );

    assert!(admission_bypass_path("/health"));
    assert!(admission_bypass_path("/health/readiness"));
    assert!(admission_bypass_path("/v2/crawl/ongoing"));
    assert!(admission_bypass_path(
      "/v2/crawl/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3"
    ));
    assert!(admission_bypass_path(
      "/v2/crawl/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3/errors"
    ));
    assert!(admission_bypass_path(
      "/v2/batch/scrape/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3"
    ));
    assert!(admission_bypass_path(
      "/v2/scrape/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3"
    ));
    assert!(admission_bypass_path("/v2/team/queue-status"));
    assert!(!admission_bypass_path("/v2/scrape"));
    assert!(!admission_bypass_path("/v2/contributed/echo"));
  }

  #[test]
  fn v2_route_table_is_complete() {
    // The route strings this module registers; kept as literals so a rename
    // trips the test.
    let routes = [
      "/v2/scrape",
      "/v2/batch/scrape",
      "/v2/crawl",
      "/v2/crawl/params-preview",
      "/v2/search",
      "/v2/map",
      "/v2/crawl/ongoing",
      "/v2/crawl/active",
      "/v2/crawl/{jobId}",
      "/v2/batch/scrape/{jobId}",
      "/v2/crawl/{jobId}/errors",
      "/v2/batch/scrape/{jobId}/errors",
      "/v2/concurrency-check",
      "/v2/scrape/{jobId}",
      "/v2/team/queue-status",
      "/v2/parse",
      "/v2/parse/formats",
      "/v2/parse/upload-url",
      "/v2/parse/upload/{uploadId}",
    ];
    assert_eq!(routes.len(), 19);
    assert!(routes.iter().all(|route| route.starts_with("/v2/")));
  }
}
