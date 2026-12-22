//! Listening-server integration tests for the service HTTP layer: contributed
//! middleware and handlers, contributed routes (collision, missing route and
//! protected authorization), module replacement driving a dependent
//! controller, request-context propagation across interleaved requests, and
//! booting default and custom services through the public API.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json};
use firecrawl_server::request_context::{
  Caller, RequestContext, current, request_context, scope, spawn,
};
use firecrawl_server::service::{
  AuthModule, AuthRequest, AuthResult, CoreParts, Extension, HttpComponent, ModuleFuture,
  ModulesConfig, Refusal, RouteDefinition, RouteMethod, Routes, Service, ServiceConfig, core_parts,
  create_service, default_service, install_service_http, replace_service, send_refusal,
  serve_service_on, service,
};
use firecrawl_types::Config;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

struct HttpResponse {
  status: u16,
  headers: BTreeMap<String, String>,
  body: String,
}

impl HttpResponse {
  fn json(&self) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(serde_json::from_str(&self.body)?)
  }

  fn header(&self, name: &str) -> Option<&str> {
    self.headers.get(name).map(String::as_str)
  }
}

fn decode_chunked(input: &str) -> String {
  let mut rest = input;
  let mut out = String::new();
  loop {
    let Some((size_line, after_size)) = rest.split_once("\r\n") else {
      break;
    };
    let size = usize::from_str_radix(size_line.trim(), 16).unwrap_or(0);
    if size == 0 {
      break;
    }
    if after_size.len() < size {
      out.push_str(after_size);
      break;
    }
    let (chunk, after_chunk) = after_size.split_at(size);
    out.push_str(chunk);
    rest = after_chunk.strip_prefix("\r\n").unwrap_or(after_chunk);
  }
  out
}

async fn send_http(
  addr: SocketAddr,
  method: &str,
  path: &str,
  headers: &[(&str, &str)],
  body: Option<&str>,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
  let mut stream = TcpStream::connect(addr).await?;
  let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
  for (name, value) in headers {
    request.push_str(&format!("{name}: {value}\r\n"));
  }
  if let Some(body) = body {
    request.push_str(&format!("Content-Length: {}\r\n", body.len()));
  }
  request.push_str("\r\n");
  if let Some(body) = body {
    request.push_str(body);
  }
  stream.write_all(request.as_bytes()).await?;
  stream.flush().await?;
  let mut buffer = Vec::new();
  stream.read_to_end(&mut buffer).await?;
  let text = String::from_utf8_lossy(&buffer).to_string();
  let (head, raw_body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
  let mut lines = head.lines();
  let status_line = lines.next().unwrap_or_default();
  let status = status_line
    .split_whitespace()
    .nth(1)
    .and_then(|value| value.parse::<u16>().ok())
    .unwrap_or(0);
  let mut response_headers = BTreeMap::new();
  for line in lines {
    if let Some((name, value)) = line.split_once(':') {
      response_headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
  }
  let chunked = response_headers
    .get("transfer-encoding")
    .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
  let body = if chunked {
    decode_chunked(raw_body)
  } else {
    raw_body.to_string()
  };
  Ok(HttpResponse {
    status,
    headers: response_headers,
    body,
  })
}

struct RunningServer {
  addr: SocketAddr,
  shutdown: Option<oneshot::Sender<()>>,
  handle: tokio::task::JoinHandle<Result<(), firecrawl_server::ServerError>>,
}

impl RunningServer {
  async fn start(
    service: Arc<Service>,
    config: Config,
  ) -> Result<Self, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
      serve_service_on(service, config, listener, async move {
        let _ = rx.await;
      })
      .await
    });
    Ok(Self {
      addr,
      shutdown: Some(tx),
      handle,
    })
  }

  async fn stop(mut self) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(tx) = self.shutdown.take() {
      let _ = tx.send(());
    }
    let result = self.handle.await?;
    result?;
    Ok(())
  }
}

struct HeaderAuth;

impl AuthModule for HeaderAuth {
  fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> ModuleFuture<'a, AuthResult> {
    Box::pin(async move {
      if request.header("authorization") == Some("Bearer letmein") {
        AuthResult::Allowed {
          caller: Caller {
            team_id: "acme".into(),
          },
          headers: BTreeMap::from([("x-auth-team".into(), "acme".into())]),
        }
      } else {
        AuthResult::Denied {
          refusal: Refusal::new(
            401,
            json!({ "success": false, "code": "UNAUTHORIZED", "error": "missing token" }),
          )
          .with_headers(BTreeMap::from([(
            "www-authenticate".into(),
            "Bearer".into(),
          )])),
          team_id: None,
        }
      }
    })
  }
}

struct TeamHeaderAuth;

impl AuthModule for TeamHeaderAuth {
  fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> ModuleFuture<'a, AuthResult> {
    Box::pin(async move {
      let team = request.header("x-team").unwrap_or("bypass").to_string();
      AuthResult::Allowed {
        caller: Caller { team_id: team },
        headers: BTreeMap::new(),
      }
    })
  }
}

struct CustomMessages;

impl firecrawl_server::service::MessagesModule for CustomMessages {
  fn error_contact(&self, error_id: Option<&str>) -> String {
    match error_id {
      Some(error_id) => format!("custom error: {error_id}"),
      None => "custom error".into(),
    }
  }
  fn restricted_country_contact(&self) -> String {
    "custom country".into()
  }
  fn all_engines_failed_contact(&self) -> String {
    "custom engines".into()
  }
  fn file_fetch_proxy_error(
    &self,
    _kind: firecrawl_server::service::modules::FetchProxyFileKind,
  ) -> String {
    "custom proxy".into()
  }
  fn file_prefetch_failed_contact(&self) -> String {
    "custom prefetch".into()
  }
}

fn test_config() -> Config {
  let mut config = Config::from_env();
  config.env = Some("test".into());
  config.bull_auth_key = None;
  config
}

#[tokio::test]
async fn http_components_install_middleware_and_handler_through_listening_server()
-> Result<(), Box<dyn std::error::Error>> {
  let blocked_calls = Arc::new(AtomicUsize::new(0));
  let blocked_counter = Arc::clone(&blocked_calls);

  let tag_one = HttpComponent::middleware(
    "tag-one",
    |mut request: Request, next: axum::middleware::Next| async move {
      let existing = request
        .headers()
        .get("x-order")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
      let next_order = if existing.is_empty() {
        "one".to_string()
      } else {
        format!("{existing},one")
      };
      request.headers_mut().insert(
        "x-order",
        HeaderValue::from_str(&next_order).unwrap_or_else(|_| HeaderValue::from_static("")),
      );
      let mut response = next.run(request).await;
      response
        .headers_mut()
        .insert("x-after-one", HeaderValue::from_static("yes"));
      response
    },
  );

  let tag_two = HttpComponent::middleware(
    "tag-two",
    |mut request: Request, next: axum::middleware::Next| async move {
      let existing = request
        .headers()
        .get("x-order")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
      let next_order = if existing.is_empty() {
        "two".to_string()
      } else {
        format!("{existing},two")
      };
      request.headers_mut().insert(
        "x-order",
        HeaderValue::from_str(&next_order).unwrap_or_else(|_| HeaderValue::from_static("")),
      );
      let mut response = next.run(request).await;
      response
        .headers_mut()
        .insert("x-after-two", HeaderValue::from_static("yes"));
      response
    },
  );

  let echo_handler = HttpComponent::handler(
    "echo",
    RouteMethod::Get,
    "/v2/component/echo",
    |request: Request| async move {
      let order = request
        .headers()
        .get("x-order")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
      let ctx = current();
      Json(json!({
        "component": "echo",
        "order": order,
        "owner": ctx.as_ref().map(|ctx| ctx.owner.clone()),
        "trace": ctx.as_ref().map(|ctx| ctx.trace_id.clone()),
        "service": ctx.as_ref().and_then(|ctx| ctx.service_snapshot()),
      }))
      .into_response()
    },
  );

  let blocked_handler = HttpComponent::handler(
    "blocked-handler",
    RouteMethod::Get,
    "/v2/component/blocked",
    move |_request: Request| {
      let counter = Arc::clone(&blocked_counter);
      async move {
        counter.fetch_add(1, Ordering::SeqCst);
        Json(json!({"handler": "blocked"})).into_response()
      }
    },
  );

  let guard = HttpComponent::middleware(
    "guard",
    |request: Request, next: axum::middleware::Next| async move {
      if request.uri().path() == "/v2/component/blocked" {
        return (StatusCode::FORBIDDEN, Json(json!({"blocked": true}))).into_response();
      }
      next.run(request).await
    },
  );

  let service = Arc::new(create_service(
    ServiceConfig::new()
      .extension(
        Extension::new("first")
          .http(tag_one)
          .http(tag_two)
          .http(echo_handler)
          .http(blocked_handler),
      )
      .extension(Extension::new("guard").http(guard)),
    CoreParts::new(Extension::new("core")),
  )?);
  let server = RunningServer::start(Arc::clone(&service), test_config()).await?;

  let echo = send_http(
    server.addr,
    "GET",
    "/v2/component/echo",
    &[("x-request-id", "trace-http-1")],
    None,
  )
  .await?;
  assert_eq!(echo.status, 200, "{}", echo.body);
  assert_eq!(echo.header("x-after-one"), Some("yes"));
  assert_eq!(echo.header("x-after-two"), Some("yes"));
  let body = echo.json()?;
  assert_eq!(body["component"], "echo");
  // Middleware ran in extension order: tag-one before tag-two.
  assert_eq!(body["order"], "one,two");
  assert_eq!(body["owner"], "bypass");
  assert_eq!(body["trace"], "trace-http-1");
  assert_eq!(
    body["service"]["extensions"],
    json!(["core", "first", "guard"])
  );

  // A middleware short-circuit prevents the handler from running, while the
  // outer contributed middleware still wrap the response.
  let blocked = send_http(
    server.addr,
    "GET",
    "/v2/component/blocked",
    &[("x-request-id", "trace-blocked")],
    None,
  )
  .await?;
  assert_eq!(blocked.status, 403);
  assert_eq!(blocked.header("x-after-one"), Some("yes"));
  assert_eq!(blocked.json()?["blocked"], true);
  assert_eq!(blocked_calls.load(Ordering::SeqCst), 0);

  // Contributed middleware wraps core endpoints too.
  let health = send_http(server.addr, "GET", "/health", &[], None).await?;
  assert_eq!(health.status, 200);
  assert_eq!(health.header("x-after-two"), Some("yes"));
  assert_eq!(health.json()?["status"], "ok");

  server.stop().await?;
  Ok(())
}

#[tokio::test]
async fn contributed_routes_handle_collision_missing_route_and_protected_authorization()
-> Result<(), Box<dyn std::error::Error>> {
  let hello = RouteDefinition::get("/v2/custom/hello", |_request: Request| async move {
    "hello-public".into_response()
  })
  .named("hello");
  let protected = RouteDefinition::get("/v2/custom/protected", |_request: Request| async move {
    let ctx = current();
    Json(json!({
      "team": ctx.as_ref().map(|ctx| ctx.team_id.clone()),
      "owner": ctx.as_ref().map(|ctx| ctx.owner.clone()),
      "trace": ctx.as_ref().map(|ctx| ctx.trace_id.clone()),
    }))
    .into_response()
  })
  .named("protected")
  .protected();
  let shadow_scrape = RouteDefinition::post("/v2/scrape", |_request: Request| async move {
    Json(json!({"shadowed": true})).into_response()
  })
  .named("custom-scrape");
  let any_route = RouteDefinition::any("/v2/custom/any", |request: Request| async move {
    Json(json!({"method": request.method().as_str()})).into_response()
  })
  .named("any-route");
  let late_hello = RouteDefinition::get("/v2/custom/hello", |_request: Request| async move {
    "hello-late".into_response()
  })
  .named("late-hello");

  let service = Arc::new(create_service(
    ServiceConfig::new()
      .modules(ModulesConfig::new().auth(HeaderAuth))
      .extension(
        Extension::new("ext").routes(
          Routes::new()
            .route(hello)
            .route(protected)
            .route(shadow_scrape)
            .route(any_route),
        ),
      )
      .extension(Extension::new("late").routes(Routes::new().route(late_hello))),
    CoreParts::new(Extension::new("core")),
  )?);

  // Collision: first registration wins and the later one is reported.
  assert_eq!(service.routes().collisions().len(), 1);
  let collision = service.routes().collisions().first();
  assert_eq!(collision.map(|entry| entry.owner.as_str()), Some("late"));
  assert_eq!(
    collision.map(|entry| entry.existing_owner.as_str()),
    Some("ext")
  );
  let described = service.describe().routes;
  let protected_description = described
    .iter()
    .find(|route| route.path == "/v2/custom/protected");
  assert_eq!(
    protected_description.map(|route| route.middleware.clone()),
    Some(vec!["authenticate".to_string(), "protected".to_string()])
  );
  let any_description = described
    .iter()
    .find(|route| route.path == "/v2/custom/any");
  assert_eq!(
    any_description.map(|route| route.method.as_str()),
    Some("ALL")
  );
  assert!(described.iter().any(|route| {
    route.path == "/v2/scrape"
      && route.method == "POST"
      && route.owner == "ext"
      && route.router == "v2"
  }));

  let server = RunningServer::start(Arc::clone(&service), test_config()).await?;

  // Contributed route answers; the duplicate from "late" did not replace it.
  let hello = send_http(server.addr, "GET", "/v2/custom/hello", &[], None).await?;
  assert_eq!(hello.status, 200);
  assert_eq!(hello.body, "hello-public");

  // Protected route refuses without credentials through the replaced auth
  // module and admits with them, exposing the authenticated caller.
  let denied = send_http(
    server.addr,
    "GET",
    "/v2/custom/protected",
    &[("x-request-id", "trace-denied")],
    None,
  )
  .await?;
  assert_eq!(denied.status, 401, "{}", denied.body);
  assert_eq!(denied.header("www-authenticate"), Some("Bearer"));
  let denied_body = denied.json()?;
  assert_eq!(denied_body["code"], "UNAUTHORIZED");
  assert_eq!(denied_body["error"], "missing token");

  let allowed = send_http(
    server.addr,
    "GET",
    "/v2/custom/protected",
    &[
      ("authorization", "Bearer letmein"),
      ("x-request-id", "trace-allowed"),
    ],
    None,
  )
  .await?;
  assert_eq!(allowed.status, 200, "{}", allowed.body);
  assert_eq!(allowed.header("x-auth-team"), Some("acme"));
  let allowed_body = allowed.json()?;
  assert_eq!(allowed_body["team"], "acme");
  assert_eq!(allowed_body["owner"], "acme");
  assert_eq!(allowed_body["trace"], "trace-allowed");

  // Contributed POST /v2/scrape shadows the core route: the core controller
  // (which would need Redis) is not reached.
  let shadowed = send_http(
    server.addr,
    "POST",
    "/v2/scrape",
    &[("content-type", "application/json")],
    Some("{}"),
  )
  .await?;
  assert_eq!(shadowed.status, 200, "{}", shadowed.body);
  assert_eq!(shadowed.json()?["shadowed"], true);

  // Any-method route answers both GET and POST.
  let any_get = send_http(server.addr, "GET", "/v2/custom/any", &[], None).await?;
  assert_eq!(any_get.status, 200);
  assert_eq!(any_get.json()?["method"], "GET");
  let any_post = send_http(server.addr, "POST", "/v2/custom/any", &[], None).await?;
  assert_eq!(any_post.status, 200);
  assert_eq!(any_post.json()?["method"], "POST");

  // Missing route returns the standard JSON 404.
  let missing = send_http(server.addr, "GET", "/v2/custom/nope", &[], None).await?;
  assert_eq!(missing.status, 404, "{}", missing.body);
  let missing_body = missing.json()?;
  assert_eq!(missing_body["code"], "NOT_FOUND");
  assert_eq!(
    missing_body["error"],
    "GET /v2/custom/nope is not a Firecrawl API endpoint."
  );

  server.stop().await?;
  Ok(())
}

#[tokio::test]
async fn replaced_messages_module_drives_dependent_controller_while_siblings_keep_defaults()
-> Result<(), Box<dyn std::error::Error>> {
  let whoami = RouteDefinition::get("/v2/component/whoami", |_request: Request| async move {
    let ctx = current();
    Json(json!({
      "team": ctx.as_ref().map(|ctx| ctx.team_id.clone()),
      "owner": ctx.as_ref().map(|ctx| ctx.owner.clone()),
    }))
    .into_response()
  })
  .named("whoami")
  .protected();
  let error_route = RouteDefinition::get("/v2/component/error", |_request: Request| async move {
    match service() {
      Ok(installed) => {
        let refusal = installed.internal_refusal(Some("req-42"));
        send_refusal(&refusal)
      }
      Err(error) => (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": error.to_string()})),
      )
        .into_response(),
    }
  })
  .named("error-route");

  let service = Arc::new(create_service(
    ServiceConfig::new()
      .modules(ModulesConfig::new().messages(CustomMessages))
      .extension(Extension::new("ext").routes(Routes::new().route(whoami).route(error_route))),
    core_parts(),
  )?);
  assert_eq!(service.modules.messages.error_contact(None), "custom error");
  // Sibling modules remain the defaults: memory uploads, no limits.
  assert_eq!(service.modules.uploads.driver().name(), "local");
  assert_eq!(
    service
      .modules
      .limits
      .concurrency(&request_context(Default::default()))
      .await,
    None
  );

  replace_service(Some(Arc::clone(&service)));
  let server = RunningServer::start(Arc::clone(&service), test_config()).await?;

  // Protected route runs through the default openAuth module (sibling of the
  // replaced messages slot).
  let whoami = send_http(server.addr, "GET", "/v2/component/whoami", &[], None).await?;
  assert_eq!(whoami.status, 200, "{}", whoami.body);
  let whoami_body = whoami.json()?;
  assert_eq!(whoami_body["team"], "bypass");
  assert_eq!(whoami_body["owner"], "bypass");

  // The dependent error controller uses the replaced messages module.
  let error = send_http(server.addr, "GET", "/v2/component/error", &[], None).await?;
  assert_eq!(error.status, 500, "{}", error.body);
  let error_body = error.json()?;
  assert_eq!(error_body["error"], "custom error: req-42");
  assert_eq!(error_body["success"], false);

  server.stop().await?;
  replace_service(None);
  Ok(())
}

#[tokio::test]
async fn request_context_propagates_and_interleaved_requests_stay_isolated()
-> Result<(), Box<dyn std::error::Error>> {
  let background = Arc::new(Mutex::new(Vec::<Value>::new()));
  let background_sink = Arc::clone(&background);

  let handler = RouteDefinition::get("/v2/context", move |request: Request| {
    let background = Arc::clone(&background_sink);
    async move {
      let delay_ms = request
        .headers()
        .get("x-delay-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
      let ctx = current().unwrap_or_default();
      let ext_ctx = request.extensions().get::<RequestContext>().cloned();
      ctx.state.add_warning(format!("warn-{}", ctx.owner));
      let warnings_before = ctx.state.warnings();
      let service_snapshot = ctx.service_snapshot();
      let role = service_snapshot.as_ref().and_then(|snap| snap.role.clone());
      let extensions = service_snapshot
        .as_ref()
        .map(|snap| snap.extensions.clone())
        .unwrap_or_default();
      tokio::time::sleep(Duration::from_millis(delay_ms)).await;
      // Nested request context: replaces the active context for its scope and
      // restores the outer one afterwards.
      let nested_ctx = ctx.with_team("nested-owner").with_trace("nested-trace");
      let (nested_owner, nested_trace) = scope(nested_ctx, async {
        let nested = current().unwrap_or_default();
        tokio::time::sleep(Duration::from_millis(5)).await;
        (nested.owner.clone(), nested.trace_id.clone())
      })
      .await;
      let after = current().unwrap_or_default();
      // Background completion: spawned work keeps the request context after
      // the handler returns.
      let bg_ctx = after.clone();
      let bg_sink = Arc::clone(&background);
      let _handle = spawn(bg_ctx, async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let ctx = current().unwrap_or_default();
        let snapshot = ctx.service_snapshot();
        let record = json!({
          "owner": ctx.owner,
          "trace": ctx.trace_id,
          "warnings": ctx.state.warnings(),
          "extensions": snapshot.as_ref().map(|snap| snap.extensions.clone()),
        });
        if let Ok(mut entries) = bg_sink.lock() {
          entries.push(record);
        }
      });
      Json(json!({
        "owner": ctx.owner,
        "owner_after": after.owner,
        "trace": ctx.trace_id,
        "trace_after": after.trace_id,
        "ext_owner": ext_ctx.as_ref().map(|ctx| ctx.owner.clone()),
        "ext_trace": ext_ctx.as_ref().map(|ctx| ctx.trace_id.clone()),
        "nested_owner": nested_owner,
        "nested_trace": nested_trace,
        "warnings": warnings_before,
        "warnings_after": after.state.warnings(),
        "extensions": extensions,
        "role": role,
      }))
      .into_response()
    }
  })
  .named("context")
  .protected();

  let service = Arc::new(create_service(
    ServiceConfig::new()
      .modules(ModulesConfig::new().auth(TeamHeaderAuth))
      .extension(Extension::new("ctx-ext").routes(Routes::new().route(handler))),
    CoreParts::new(Extension::new("core")),
  )?);
  let server = RunningServer::start(Arc::clone(&service), test_config()).await?;

  // Two interleaved requests with distinct owners and traces.
  let addr = server.addr;
  let first = send_http(
    addr,
    "GET",
    "/v2/context",
    &[
      ("x-team", "alice"),
      ("x-request-id", "trace-a"),
      ("x-delay-ms", "40"),
    ],
    None,
  );
  let second = send_http(
    addr,
    "GET",
    "/v2/context",
    &[
      ("x-team", "bob"),
      ("x-request-id", "trace-b"),
      ("x-delay-ms", "5"),
    ],
    None,
  );
  let (first, second) = tokio::join!(first, second);
  let first = first?;
  let second = second?;
  assert_eq!(first.status, 200, "{}", first.body);
  assert_eq!(second.status, 200, "{}", second.body);
  let first_body = first.json()?;
  let second_body = second.json()?;

  for (body, owner, trace, warning) in [
    (&first_body, "alice", "trace-a", "warn-alice"),
    (&second_body, "bob", "trace-b", "warn-bob"),
  ] {
    assert_eq!(body["owner"], owner);
    assert_eq!(body["owner_after"], owner);
    assert_eq!(body["trace"], trace);
    assert_eq!(body["trace_after"], trace);
    assert_eq!(body["ext_owner"], owner);
    assert_eq!(body["ext_trace"], trace);
    assert_eq!(body["nested_owner"], "nested-owner");
    assert_eq!(body["nested_trace"], "nested-trace");
    assert_eq!(body["warnings"], json!([warning]));
    assert_eq!(body["warnings_after"], json!([warning]));
    assert_eq!(body["extensions"], json!(["core", "ctx-ext"]));
    assert!(body["role"].is_null());
  }

  // Wait for both background tasks to complete and inspect their contexts.
  for _ in 0..100 {
    if background
      .lock()
      .map(|entries| entries.len() >= 2)
      .unwrap_or(false)
    {
      break;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  let records = background
    .lock()
    .map(|entries| entries.clone())
    .unwrap_or_default();
  assert_eq!(records.len(), 2);
  let alice = records
    .iter()
    .find(|record| record["owner"] == "alice")
    .cloned()
    .unwrap_or_default();
  let bob = records
    .iter()
    .find(|record| record["owner"] == "bob")
    .cloned()
    .unwrap_or_default();
  assert_eq!(alice["trace"], "trace-a");
  assert_eq!(alice["warnings"], json!(["warn-alice"]));
  assert_eq!(alice["extensions"], json!(["core", "ctx-ext"]));
  assert_eq!(bob["trace"], "trace-b");
  assert_eq!(bob["warnings"], json!(["warn-bob"]));
  assert_eq!(bob["extensions"], json!(["core", "ctx-ext"]));

  server.stop().await?;
  Ok(())
}

#[tokio::test]
async fn default_and_custom_services_boot_through_public_api_over_listening_server()
-> Result<(), Box<dyn std::error::Error>> {
  // Default service.
  let default = default_service()?;
  let server = RunningServer::start(Arc::clone(&default), test_config()).await?;
  let health = send_http(server.addr, "GET", "/health", &[], None).await?;
  assert_eq!(health.status, 200, "{}", health.body);
  assert_eq!(health.json()?["status"], "ok");
  let root = send_http(server.addr, "GET", "/", &[], None).await?;
  assert_eq!(root.status, 200);
  assert_eq!(root.json()?["message"], "Firecrawl API");
  let missing = send_http(server.addr, "GET", "/does-not-exist", &[], None).await?;
  assert_eq!(missing.status, 404);
  assert_eq!(missing.json()?["code"], "NOT_FOUND");
  server.stop().await?;

  // Custom service built from core parts + an extension with a contributed
  // route and middleware.
  let custom = Arc::new(create_service(
    ServiceConfig::new().extension(
      Extension::new("boot")
        .http(HttpComponent::middleware(
          "boot-header",
          |request: Request, next: axum::middleware::Next| async move {
            let mut response = next.run(request).await;
            response
              .headers_mut()
              .insert("x-boot", HeaderValue::from_static("custom"));
            response
          },
        ))
        .routes(
          Routes::new().route(
            RouteDefinition::get("/custom/boot", |_request: Request| async move {
              Json(json!({"ok": true})).into_response()
            })
            .named("boot"),
          ),
        ),
    ),
    core_parts(),
  )?);
  let server = RunningServer::start(Arc::clone(&custom), test_config()).await?;
  let boot = send_http(server.addr, "GET", "/custom/boot", &[], None).await?;
  assert_eq!(boot.status, 200, "{}", boot.body);
  assert_eq!(boot.header("x-boot"), Some("custom"));
  assert_eq!(boot.json()?["ok"], true);
  let health = send_http(server.addr, "GET", "/health", &[], None).await?;
  assert_eq!(health.status, 200);
  assert_eq!(health.header("x-boot"), Some("custom"));
  server.stop().await?;
  Ok(())
}

#[tokio::test]
async fn install_service_http_works_on_an_application_router_without_redis()
-> Result<(), Box<dyn std::error::Error>> {
  // The same installation function used by `build_router_with_service` is
  // applied to a minimal application router here (the full application
  // router needs Redis-backed AppState).
  let service = Arc::new(create_service(
    ServiceConfig::new().extension(
      Extension::new("embedded").routes(
        Routes::new().route(
          RouteDefinition::get("/embedded", |_request: Request| async move {
            Json(json!({"installed": true})).into_response()
          })
          .named("embedded"),
        ),
      ),
    ),
    CoreParts::new(Extension::new("core")),
  )?);
  let app = install_service_http(axum::Router::new(), Arc::clone(&service));
  let listener = TcpListener::bind("127.0.0.1:0").await?;
  let addr = listener.local_addr()?;
  let (tx, rx) = oneshot::channel::<()>();
  let handle = tokio::spawn(async move {
    axum::serve(listener, app)
      .with_graceful_shutdown(async move {
        let _ = rx.await;
      })
      .await
  });
  let response = send_http(addr, "GET", "/embedded", &[], None).await?;
  assert_eq!(response.status, 200, "{}", response.body);
  assert_eq!(response.json()?["installed"], true);
  let _ = tx.send(());
  let _ = handle.await?;
  Ok(())
}
