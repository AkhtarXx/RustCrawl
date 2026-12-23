//! HTTP components and the request pipeline helpers of the service, ported
//! from `apps/api/src/service/http.ts` plus the extension-facing HTTP
//! component installation of the Rust service layer.
//!
//! Extensions contribute named HTTP middleware (applied in extension order,
//! first registered outermost) and named HTTP handlers (mounted like routes,
//! first registration winning on a collision). [`install_service_http`]
//! installs all contributed routes, handlers and middleware onto any axum
//! router and wraps it with the request-context middleware that builds one
//! [`RequestContext`] per HTTP request (owner, trace id, service state) and
//! propagates it through the handler and any nested async work. The same
//! function is used by the full application router and by
//! [`build_service_app`] / [`serve_service`], which serve a service's
//! components without the Redis-backed queue state. Both application routers
//! apply the core `/v2` request-timing, admission and body-limit layers to
//! contributed `/v2` routes; the low-level [`install_service_http`] helper
//! leaves layering to the caller.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{MethodFilter, MethodRouter, any, get};
use firecrawl_types::Config;
use serde_json::{Value, json};

use crate::request_context::{
  Caller, RequestContext, RequestFacts, ServiceSnapshot, current, request_context, scope,
};
use crate::service::Service;
use crate::service::hooks::{HookError, HookPoint};
use crate::service::modules::{
  AdmitInput, AuthRequest, AuthResult, AuthorizeInput, BillingOperation, BlocklistCheckOptions,
  PolicyContextInput, PolicyContextResult, Refusal,
};
use crate::service::request::RequestKind;
use crate::service::routes::{RouteAuth, RouteDefinition, RouteFuture, RouteHandler, RouteMethod};

pub use crate::service::request::request_kind_for_path as request_kind;

/// The refusal message for a blocklisted URL (`UNSUPPORTED_SITE_MESSAGE`).
pub const UNSUPPORTED_SITE_MESSAGE: &str = "We apologize for the inconvenience but we do not support this site. If you are part of an enterprise and want to have a further conversation about this, please contact our sales team here: https://www.firecrawl.dev/contact-sales";

/// Boxed future returned by an HTTP middleware component.
pub type MiddlewareFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// An axum middleware function.
pub type MiddlewareFn = Arc<dyn Fn(Request, Next) -> MiddlewareFuture + Send + Sync>;

/// A named HTTP middleware component contributed by an extension.
#[derive(Clone)]
pub struct HttpMiddleware {
  pub name: String,
  pub func: MiddlewareFn,
}

impl fmt::Debug for HttpMiddleware {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("HttpMiddleware")
      .field("name", &self.name)
      .finish()
  }
}

/// A named HTTP handler component contributed by an extension. Handlers are
/// mounted like routes: first registration wins on a `(path, method)`
/// collision, and a `Protected` handler runs through the service's auth
/// module.
#[derive(Clone)]
pub struct HttpHandler {
  pub name: String,
  pub method: RouteMethod,
  pub path: String,
  pub auth: RouteAuth,
  pub handler: RouteHandler,
}

impl fmt::Debug for HttpHandler {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("HttpHandler")
      .field("name", &self.name)
      .field("method", &self.method)
      .field("path", &self.path)
      .field("auth", &self.auth)
      .finish()
  }
}

impl HttpHandler {
  /// Converts the handler into a route definition for the route registry.
  pub fn into_route(self) -> RouteDefinition {
    let mut route = RouteDefinition::new(self.method, self.path, self.handler).named(self.name);
    if self.auth == RouteAuth::Protected {
      route = route.protected();
    }
    route
  }
}

/// One HTTP component contributed by an extension.
#[derive(Clone, Debug)]
pub enum HttpComponent {
  Middleware(HttpMiddleware),
  Handler(HttpHandler),
}

impl HttpComponent {
  pub fn middleware<F, Fut>(name: impl Into<String>, func: F) -> Self
  where
    F: Fn(Request, Next) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    Self::Middleware(HttpMiddleware {
      name: name.into(),
      func: Arc::new(move |request, next| Box::pin(func(request, next))),
    })
  }

  pub fn handler<F, Fut>(
    name: impl Into<String>,
    method: RouteMethod,
    path: impl Into<String>,
    handler: F,
  ) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    let handler: RouteHandler = Arc::new(move |request| Box::pin(handler(request)));
    Self::Handler(HttpHandler {
      name: name.into(),
      method,
      path: path.into(),
      auth: RouteAuth::Public,
      handler,
    })
  }

  /// Marks a handler component as requiring the service's auth module.
  pub fn protected(self) -> Self {
    match self {
      Self::Handler(mut handler) => {
        handler.auth = RouteAuth::Protected;
        Self::Handler(handler)
      }
      Self::Middleware(middleware) => Self::Middleware(middleware),
    }
  }

  pub fn name(&self) -> &str {
    match self {
      Self::Middleware(middleware) => &middleware.name,
      Self::Handler(handler) => &handler.name,
    }
  }

  pub fn kind(&self) -> &'static str {
    match self {
      Self::Middleware(_) => "middleware",
      Self::Handler(_) => "handler",
    }
  }
}

/// A refusal rendered as an HTTP response: status, headers and JSON body.
pub fn send_refusal(refusal: &Refusal) -> Response {
  let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
  let mut response = (status, Json(refusal.body.clone())).into_response();
  for (name, value) in &refusal.headers {
    if let (Ok(name), Ok(value)) = (
      HeaderName::from_bytes(name.as_bytes()),
      HeaderValue::from_str(value),
    ) {
      response.headers_mut().insert(name, value);
    }
  }
  response
}

/// Emits `request.rejected` and renders the refusal.
pub fn reject_request(
  service: &Service,
  kind: &str,
  refusal: &Refusal,
  team_id: Option<&str>,
  ctx: Option<&RequestContext>,
) -> Response {
  let resolved_team = team_id
    .map(str::to_string)
    .or_else(|| ctx.map(|ctx| ctx.team_id.clone()));
  service.hooks.observe(
    HookPoint::RequestRejected,
    json!({
      "kind": kind,
      "teamId": resolved_team,
      "refusal": refusal,
    }),
  );
  send_refusal(refusal)
}

struct AuthAllow {
  headers: BTreeMap<String, String>,
  ctx: Option<RequestContext>,
}

async fn authenticate(
  service: &Service,
  kind: &str,
  route_path: &str,
  request: &mut Request,
) -> Result<AuthAllow, Response> {
  let auth_request = AuthRequest::from_headers(
    kind,
    request.method().as_str(),
    route_path,
    request.uri().query(),
    request.headers(),
  );
  match service.modules.auth.authenticate(&auth_request).await {
    AuthResult::Allowed { caller, headers } => {
      let outer = current().or_else(|| request.extensions().get::<RequestContext>().cloned());
      let ctx = outer.map(|ctx| ctx.with_caller(&caller));
      if let Some(ctx) = &ctx {
        request.extensions_mut().insert(ctx.clone());
      }
      request.extensions_mut().insert(caller);
      Ok(AuthAllow { headers, ctx })
    }
    AuthResult::Denied { refusal, team_id } => Err(reject_request(
      service,
      kind,
      &refusal,
      team_id.as_deref(),
      current().as_ref(),
    )),
  }
}

fn build_route_handler(
  service: Arc<Service>,
  definition: RouteDefinition,
) -> impl Fn(Request) -> RouteFuture + Clone + Send + 'static {
  let kind = definition.name.clone();
  let route_path = definition.path.clone();
  let auth = definition.auth;
  let handler = definition.handler;
  move |mut request: Request| {
    let service = Arc::clone(&service);
    let handler = Arc::clone(&handler);
    let kind = kind.clone();
    let route_path = route_path.clone();
    Box::pin(async move {
      let allow = if auth == RouteAuth::Protected {
        match authenticate(&service, &kind, &route_path, &mut request).await {
          Ok(allow) => AuthAllow {
            headers: allow.headers,
            ctx: allow.ctx,
          },
          Err(response) => return response,
        }
      } else {
        AuthAllow {
          headers: BTreeMap::new(),
          ctx: None,
        }
      };
      let handler_future = async move { (handler)(request).await };
      let mut response = match allow.ctx {
        Some(ctx) => scope(ctx, handler_future).await,
        None => handler_future.await,
      };
      for (name, value) in allow.headers {
        if let (Ok(name), Ok(value)) = (
          HeaderName::from_bytes(name.as_bytes()),
          HeaderValue::from_str(&value),
        ) {
          response.headers_mut().insert(name, value);
        }
      }
      response
    }) as RouteFuture
  }
}

/// Installs every contributed route, HTTP handler and HTTP middleware of
/// `service` onto `router`, then wraps the result with the request-context
/// middleware (outermost) and the contributed middleware layers (in
/// extension order, first registered outermost). Protected routes and
/// handlers run through `service.modules.auth`.
pub fn install_service_http<S>(router: Router<S>, service: Arc<Service>) -> Router<S>
where
  S: Clone + Send + Sync + 'static,
{
  install_service_http_with_config(router, service, None)
}

/// Like [`install_service_http`], with the application configuration
/// available to the request-context middleware so core auth state
/// (`TEST_API_KEY`), the service name and public/unauthenticated fallbacks
/// are resolved from the same configuration the core routes use.
pub fn install_service_http_with_config<S>(
  router: Router<S>,
  service: Arc<Service>,
  config: Option<Config>,
) -> Router<S>
where
  S: Clone + Send + Sync + 'static,
{
  let mut app = router;

  for (_, definitions) in service.routes().by_path() {
    let Some((_, first)) = definitions.first() else {
      continue;
    };
    let route_path = first.path.clone();
    if let Some((_, any_definition)) = definitions
      .iter()
      .find(|(_, definition)| definition.method == RouteMethod::Any)
    {
      let handler = build_route_handler(Arc::clone(&service), any_definition.clone());
      app = app.route(&route_path, any(handler));
      continue;
    }
    let mut method_router: MethodRouter<S> = MethodRouter::new();
    for (_, definition) in definitions {
      let method = definition.method;
      let handler = build_route_handler(Arc::clone(&service), definition);
      method_router = match method {
        RouteMethod::Get => method_router.on(MethodFilter::GET, handler),
        RouteMethod::Post => method_router.on(MethodFilter::POST, handler),
        RouteMethod::Put => method_router.on(MethodFilter::PUT, handler),
        RouteMethod::Delete => method_router.on(MethodFilter::DELETE, handler),
        RouteMethod::Patch => method_router.on(MethodFilter::PATCH, handler),
        RouteMethod::Head => method_router.on(MethodFilter::HEAD, handler),
        RouteMethod::Options => method_router.on(MethodFilter::OPTIONS, handler),
        RouteMethod::Any => method_router,
      };
    }
    app = app.route(&route_path, method_router);
  }

  for middleware in service.http_middlewares().iter().rev() {
    let func = Arc::clone(&middleware.func);
    app = app.layer(from_fn(move |request: Request, next: Next| {
      let func = Arc::clone(&func);
      func(request, next)
    }));
  }

  let context_service = Arc::clone(&service);
  let context_config = config;
  app.layer(from_fn(move |mut request: Request, next: Next| {
    let service = Arc::clone(&context_service);
    let config = context_config.clone();
    async move {
      let method = request.method().as_str().to_string();
      let path = request.uri().path().to_string();
      let query = request.uri().query().map(str::to_string);
      let headers = request.headers().clone();
      let (ctx, caller) = request_context_for_http(
        &service,
        config.as_ref(),
        &method,
        &path,
        query.as_deref(),
        &headers,
      )
      .await;
      request.extensions_mut().insert(ctx.clone());
      if let Some(caller) = caller {
        request.extensions_mut().insert(caller);
      }
      // Let core middleware/controllers see the installed service without
      // widening `AppState` (which test and embedder code construct).
      request.extensions_mut().insert(Arc::clone(&service));
      scope(ctx, next.run(request)).await
    }
  }))
}

fn fallback_caller(config: Option<&Config>, headers: &axum::http::HeaderMap) -> Caller {
  if let Some(config) = config
    && let Ok(auth) = crate::middleware::resolve_core_auth(config, headers)
  {
    return auth.caller;
  }
  Caller {
    team_id: crate::state::TEAM_ID.to_string(),
  }
}

async fn request_context_for_http(
  service: &Service,
  config: Option<&Config>,
  method: &str,
  path: &str,
  query: Option<&str>,
  headers: &axum::http::HeaderMap,
) -> (RequestContext, Option<Caller>) {
  let trace_id = crate::middleware::request_trace_id(headers);
  let kind = crate::service::request::request_kind_for_path(path)
    .map(|kind| kind.as_str().to_string())
    .unwrap_or_else(|| "http".to_string());
  let auth_request = AuthRequest::from_headers(kind, method, path, query, headers);
  // The service auth module identifies the caller first; a custom auth module
  // can therefore contribute a team/owner to every route, including core
  // `/v2/*` handlers. Public/unauthenticated requests keep the self-hosted
  // open-auth identity (the core config decides whether TEST_API_KEY is set).
  let (caller, contributed) = match service.modules.auth.authenticate(&auth_request).await {
    AuthResult::Allowed { caller, .. } if !caller.team_id.is_empty() => (caller, true),
    AuthResult::Allowed { .. } => (fallback_caller(config, headers), false),
    AuthResult::Denied {
      team_id: Some(team_id),
      ..
    } if !team_id.is_empty() => (Caller { team_id }, false),
    AuthResult::Denied { .. } => (fallback_caller(config, headers), false),
  };
  let snapshot = ServiceSnapshot {
    name: config
      .and_then(|config| config.otel_service_name.clone())
      .filter(|name| !name.trim().is_empty())
      .unwrap_or_else(|| "firecrawl".to_string()),
    extensions: service.extension_names(),
    role: crate::service::process_role(),
  };
  let ctx = request_context(RequestFacts {
    team_id: caller.team_id.clone(),
    owner: Some(caller.team_id.clone()),
    trace_id: Some(trace_id.clone()),
    request_id: Some(trace_id),
    service: Some(snapshot),
    ..RequestFacts::default()
  });
  (ctx, contributed.then_some(caller))
}

/// Result of [`open_request`]: the admitted request context and data.
#[derive(Debug, Clone)]
pub struct OpenedRequest {
  pub caller: Caller,
  pub ctx: RequestContext,
  pub body: Value,
  pub headers: BTreeMap<String, String>,
  pub warnings: Vec<String>,
  pub dropped_urls: Vec<String>,
  pub blocklist_checked: bool,
}

fn derive_requested_units(_kind: RequestKind, body: &Value) -> Option<u32> {
  if let Some(limit) = body.get("limit").and_then(Value::as_u64) {
    return u32::try_from(limit).ok().filter(|value| *value > 0);
  }
  if let Some(urls) = body.get("urls").and_then(Value::as_array) {
    return u32::try_from(urls.len()).ok().filter(|value| *value > 0);
  }
  Some(1)
}

/// Parses, admits, authorizes and blocklist-checks a request, emits
/// `request.accepted`, and returns the service-level data for the handler.
/// Mirrors `openRequest` in `service/http.ts`: policy refusal, billing
/// refusal and blocklist refusal each emit `request.rejected` and return the
/// ready HTTP response.
pub async fn open_request(
  service: &Service,
  kind: RequestKind,
  caller: Caller,
  raw_body: Value,
  path: Option<&str>,
  method: Option<&str>,
  headers: BTreeMap<String, String>,
) -> Result<OpenedRequest, Response> {
  let admit_input = AdmitInput {
    kind: kind.as_str().to_string(),
    caller: caller.clone(),
    body: raw_body,
    path: path.map(str::to_string),
    method: method.map(str::to_string),
    headers: headers.clone(),
  };
  let admission = service.modules.policy.admit(&admit_input).await;
  if let Some(refusal) = &admission.refusal {
    return Err(reject_request(
      service,
      kind.as_str(),
      refusal,
      Some(&caller.team_id),
      current().as_ref(),
    ));
  }
  let Some(mut ctx) = admission.ctx.clone() else {
    return Err(reject_request(
      service,
      kind.as_str(),
      &Refusal::error(403, "Request refused"),
      Some(&caller.team_id),
      current().as_ref(),
    ));
  };
  let mut body = admission.body.clone();
  let mut ctx_headers = admission.headers.clone();

  if !admission.blocklist_checked
    && matches!(
      kind,
      RequestKind::Scrape | RequestKind::Crawl | RequestKind::Map
    )
    && let Some(url) = body.get("url").and_then(Value::as_str)
  {
    let origin = body
      .get("origin")
      .and_then(Value::as_str)
      .map(str::to_string);
    let blocked = service.modules.blocklist.is_blocked(
      url,
      &ctx,
      &BlocklistCheckOptions {
        origin,
        record: None,
      },
    );
    if blocked {
      let refusal = Refusal::error(403, UNSUPPORTED_SITE_MESSAGE);
      return Err(reject_request(
        service,
        kind.as_str(),
        &refusal,
        Some(&caller.team_id),
        current().as_ref(),
      ));
    }
  }

  let requested_units = derive_requested_units(kind, &body);
  let authorization = service
    .modules
    .billing
    .authorize(&AuthorizeInput {
      caller: caller.clone(),
      operation: BillingOperation::parse(kind.as_str()),
      stage: Some("preflight".to_string()),
      requested_units,
      ctx: Some(ctx.clone()),
      state: None,
    })
    .await;
  match authorization {
    crate::service::modules::Authorization::Denied { refusal } => {
      return Err(reject_request(
        service,
        kind.as_str(),
        &refusal,
        Some(&caller.team_id),
        current().as_ref(),
      ));
    }
    crate::service::modules::Authorization::Allowed {
      max_units,
      clamped_limit,
      ..
    } => {
      if let Some(max_units) = max_units {
        ctx
          .state
          .set_account_remaining_credits(f64::from(max_units));
      }
      if let Some(limit) = clamped_limit
        && let Some(map) = body.as_object_mut()
      {
        map.insert("limit".to_string(), json!(limit));
      }
    }
  }

  if let Some(outer) = current() {
    ctx = ctx.with_state_from(&outer);
  }
  for (name, value) in &admission.headers {
    ctx_headers.insert(name.clone(), value.clone());
  }
  let request_id = ctx
    .request_id
    .clone()
    .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
  let accepted = json!({
    "kind": kind.as_str(),
    "id": request_id,
    "ctx": ctx,
    "body": body,
  });
  if let Err(error) = service
    .hooks
    .run(HookPoint::RequestAccepted, accepted)
    .await
  {
    return Err(
      (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "success": false, "error": error.to_string() })),
      )
        .into_response(),
    );
  }

  Ok(OpenedRequest {
    caller,
    ctx,
    body,
    headers: ctx_headers,
    warnings: admission.warnings,
    dropped_urls: admission.dropped_urls,
    blocklist_checked: admission.blocklist_checked,
  })
}

/// Resolves `req.ctx` via `service.modules.policy.context` for auxiliary
/// authenticated routes, mirroring `resolveRequestContext`.
pub async fn resolve_request_context(
  service: &Service,
  route: &str,
  caller: Caller,
  path: Option<&str>,
  method: Option<&str>,
  headers: BTreeMap<String, String>,
  raw_body: Option<Value>,
) -> Result<(RequestContext, BTreeMap<String, String>), Response> {
  let result = service
    .modules
    .policy
    .context(&PolicyContextInput {
      route: route.to_string(),
      caller,
      path: path.map(str::to_string),
      method: method.map(str::to_string),
      headers,
      raw_body,
    })
    .await;
  match result {
    PolicyContextResult::Ok { mut ctx, headers } => {
      if let Some(outer) = current() {
        ctx = ctx.with_state_from(&outer);
      }
      Ok((ctx, headers))
    }
    PolicyContextResult::Refused { refusal } => Err(send_refusal(&refusal)),
  }
}

/// Runs `request.responding` transform hooks on a response payload before
/// sending it. With no handler registered, or no context, the payload is
/// returned unchanged.
pub async fn finalize_response(
  service: &Service,
  kind: RequestKind,
  payload: Value,
  ctx: Option<&RequestContext>,
  request_id: &str,
  documents: Vec<Value>,
) -> Result<Value, HookError> {
  if !service.hooks.has(HookPoint::RequestResponding) || ctx.is_none() {
    return Ok(payload);
  }
  let info = json!({
    "kind": kind.as_str(),
    "id": request_id,
    "ctx": ctx,
    "documents": documents,
  });
  service
    .hooks
    .transform(HookPoint::RequestResponding, payload, info)
    .await
}

/// Builds the stateless service application router: the core liveness/root
/// endpoints (shadowed by any contributed route for the same path/method),
/// the service's contributed routes, handlers and middleware, the
/// request-context middleware, the standard JSON 404 fallback, the 405
/// method describer and CORS. Contributed `/v2` routes also receive the core
/// admission, body-limit and request-timing layers. This is the router served
/// by [`serve_service`] and used by tests to exercise custom service startup
/// through a listening server without the Redis-backed application state.
pub fn build_service_app(service: &Service, config: &Config) -> Router {
  let shadow = service.routes().shadow_set();
  let mut app: Router = Router::new();
  if !shadow.contains("/", RouteMethod::Get) {
    app = app.route("/", get(crate::controllers::root_controller));
  }
  if !shadow.contains("/e2e-test", RouteMethod::Get) {
    app = app.route("/e2e-test", get(crate::controllers::e2e_test_controller));
  }
  if !shadow.contains("/health", RouteMethod::Get) {
    app = app.route("/health", get(crate::controllers::health_controller));
  }
  if !shadow.contains("/health/liveness", RouteMethod::Get) {
    app = app.route(
      "/health/liveness",
      get(crate::controllers::health_controller),
    );
  }
  if !shadow.contains("/is-production", RouteMethod::Get) {
    let is_production = config.env.as_deref() == Some("production");
    app = app.route(
      "/is-production",
      get(move || {
        let is_production = is_production;
        async move { Json(json!({ "isProduction": is_production })) }
      }),
    );
  }
  let app = install_service_http_with_config(app, Arc::new(service.clone()), Some(config.clone()));
  let (admission, wait) = crate::routes::core_admission(config);
  let routes = crate::routes::contributed_route_table(service);
  let app = crate::routes::apply_contributed_v2_limits(app, Arc::clone(&routes), admission, wait);
  let app = crate::routes::apply_contributed_v2_timing(app, routes);
  app
    .fallback(crate::routes::not_found)
    .layer(from_fn(crate::routes::describe_wrong_method))
    .layer(from_fn(crate::routes::cors))
}

/// Serves the service application router on an already-bound listener until
/// `shutdown` resolves. The public entry point tests and embedders use to
/// boot default and custom services without Redis.
pub async fn serve_service_on(
  service: Arc<Service>,
  config: Config,
  listener: tokio::net::TcpListener,
  shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), crate::ServerError> {
  let app = build_service_app(&service, &config);
  let app = app.into_make_service_with_connect_info::<SocketAddr>();
  axum::serve(listener, app)
    .with_graceful_shutdown(shutdown)
    .await
    .map_err(|error| crate::ServerError::Serve(error.to_string()))
}

/// Binds `config.host:config.port` and serves the service application router
/// until Ctrl-C/SIGTERM, the service-layer counterpart of [`crate::serve`].
pub async fn serve_service(
  service: Arc<Service>,
  config: Config,
) -> Result<(), crate::ServerError> {
  let listener = crate::bind_listener(&config.host, config.port, config.api_listen_backlog)
    .await
    .map_err(|source| crate::ServerError::Bind {
      host: config.host.clone(),
      port: config.port,
      source,
    })?;
  serve_service_on(service, config, listener, crate::shutdown_signal()).await
}
