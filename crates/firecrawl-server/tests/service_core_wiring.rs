//! Public-entry tests proving the service layer is wired into the core
//! `/v2/scrape` and `/v2/parse` controllers: contributed engines participate
//! in engine selection, service hooks fire at scrape lifecycle points,
//! request-translation rules apply, and the auth/policy/blocklist/billing/
//! messages modules gate or observe core requests.

type BillingCharge = (String, Option<String>, String);

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use firecrawl_queue::queue::{
  FdbClaimedJob, FdbEnqueueJob, FdbFuture, FdbJobOutcome, FdbJobSnapshot, FdbQueueClient,
  FdbQueueCounts, FdbQueueOptions, FdbSweepSummary,
};
use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_scrape::EngineScrapeResult;
use firecrawl_server::request_context::{Caller, RequestContext, RequestFacts, request_context};
use firecrawl_server::service::modules::{AuthorizeInput, ChargeEvent, FetchProxyFileKind};
use firecrawl_server::service::{
  AuthModule, AuthRequest, AuthResult, BillingModule, BlocklistCheckOptions, BlocklistModule,
  Engine, EngineRequest, Extension, HookError, HookHandlers, HookPoint, MessagesModule,
  ModuleFuture, ModulesConfig, PolicyAdmission, PolicyContextInput, PolicyContextResult,
  PolicyModule, Refusal, RequestContributions, ServiceConfig, core_parts, create_service,
};
use firecrawl_server::{AppState, build_router_with_service};
use firecrawl_types::Config;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Hermetic infrastructure: fake Redis for CrawlStore, in-memory FDB queue.
// ---------------------------------------------------------------------------

fn find_crlf(buf: &[u8], from: usize) -> Option<usize> {
  buf
    .get(from..)?
    .windows(2)
    .position(|pair| pair == b"\r\n")
    .map(|offset| from.saturating_add(offset))
}

fn parse_resp_command(buf: &[u8]) -> Option<(Vec<String>, usize)> {
  if buf.is_empty() {
    return None;
  }
  if buf.first() != Some(&b'*') {
    let end = find_crlf(buf, 0)?;
    let line = String::from_utf8_lossy(buf.get(..end)?).to_string();
    return Some((
      line.split_whitespace().map(str::to_string).collect(),
      end.saturating_add(2),
    ));
  }
  let end = find_crlf(buf, 1)?;
  let count: usize = std::str::from_utf8(buf.get(1..end)?).ok()?.parse().ok()?;
  let mut pos = end.saturating_add(2);
  let mut args = Vec::with_capacity(count);
  for _ in 0..count {
    if buf.get(pos) != Some(&b'$') {
      return None;
    }
    let len_end = find_crlf(buf, pos.saturating_add(1))?;
    let len: usize = std::str::from_utf8(buf.get(pos.saturating_add(1)..len_end)?)
      .ok()?
      .parse()
      .ok()?;
    let start = len_end.saturating_add(2);
    let finish = start.checked_add(len)?;
    if finish.saturating_add(2) > buf.len() {
      return None;
    }
    args.push(String::from_utf8_lossy(buf.get(start..finish)?).to_string());
    pos = finish.saturating_add(2);
  }
  Some((args, pos))
}

/// Minimal RESP server: enough for `ConnectionManager` setup and the `SET`
/// written by `CrawlStore::record_most_recent_success`.
async fn spawn_fake_redis() -> Result<String, Box<dyn std::error::Error>> {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
  let addr = listener.local_addr()?;
  tokio::spawn(async move {
    loop {
      let Ok((mut stream, _)) = listener.accept().await else {
        break;
      };
      tokio::spawn(async move {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
          let read = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
          };
          buffer.extend_from_slice(chunk.get(..read).unwrap_or_default());
          while let Some((args, consumed)) = parse_resp_command(&buffer) {
            buffer.drain(..consumed);
            let command = args
              .first()
              .map(|command| command.to_ascii_uppercase())
              .unwrap_or_default();
            let reply = match command.as_str() {
              "PING" => "+PONG\r\n",
              "SET" | "AUTH" | "SELECT" | "CLIENT" => "+OK\r\n",
              "GET" => "$-1\r\n",
              "DEL" => ":0\r\n",
              _ => "+OK\r\n",
            };
            if stream.write_all(reply.as_bytes()).await.is_err() {
              return;
            }
          }
        }
      });
    }
  });
  Ok(format!("redis://{addr}/"))
}

#[derive(Debug)]
struct MockFdb;

impl FdbQueueClient for MockFdb {
  fn health(&self) -> FdbFuture<'_, i64> {
    Box::pin(async { Ok(1) })
  }
  fn enqueue(&self, _queue: &str, _job: FdbEnqueueJob) -> FdbFuture<'_, bool> {
    Box::pin(async { Ok(true) })
  }
  fn read_job(&self, _queue: &str, _id: &str) -> FdbFuture<'_, Option<FdbJobSnapshot>> {
    Box::pin(async { Ok(None) })
  }
  fn claim_any(
    &self,
    _queue: &str,
    _token: &str,
    _ttl: Duration,
  ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
    Box::pin(async { Ok(None) })
  }
  fn claim(
    &self,
    _queue: &str,
    _shard: u32,
    _token: &str,
    _ttl: Duration,
  ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
    Box::pin(async { Ok(None) })
  }
  fn create_group(&self, _queue: &str, _id: &str, _owner: &str) -> FdbFuture<'_, bool> {
    Box::pin(async { Ok(true) })
  }
  fn renew(&self, _queue: &str, _id: &str, _token: &str, _ttl: Duration) -> FdbFuture<'_, bool> {
    Box::pin(async { Ok(false) })
  }
  fn finish(
    &self,
    _queue: &str,
    _id: &str,
    _token: &str,
    _outcome: FdbJobOutcome,
  ) -> FdbFuture<'_, bool> {
    Box::pin(async { Ok(false) })
  }
  fn requeue_expired(&self, _queue: &str, _id: &str, _expiry_ms: i64) -> FdbFuture<'_, bool> {
    Box::pin(async { Ok(false) })
  }
  fn counts(&self, _queue: &str) -> FdbFuture<'_, FdbQueueCounts> {
    Box::pin(async { Ok(FdbQueueCounts::default()) })
  }
  fn sweep_expired(&self, _queue: &str) -> FdbFuture<'_, FdbSweepSummary> {
    Box::pin(async { Ok(FdbSweepSummary::default()) })
  }
  fn ready_shards(&self, _queue: &str) -> FdbFuture<'_, Option<Vec<u32>>> {
    Box::pin(async { Ok(Some(Vec::new())) })
  }
}

async fn test_state() -> Result<AppState, Box<dyn std::error::Error>> {
  let redis_url = spawn_fake_redis().await?;
  let mut config = Config::from_env();
  config.redis_url = Some(redis_url);
  config.test_api_key = None;
  config.openai_api_key = None;
  config.openai_base_url = None;
  config.ollama_base_url = None;
  config.model_name = None;
  let store = CrawlStore::connect(&config).await?;
  let queue = QueueService::connect_fdb(Arc::new(MockFdb), FdbQueueOptions::default());
  Ok(AppState {
    config,
    queue,
    store,
    country_db: None,
    service: None,
  })
}

async fn send(
  app: axum::Router,
  request: Request<Body>,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
  let response = app.oneshot(request).await?;
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  let value = serde_json::from_slice(&bytes)
    .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
  Ok((status, value))
}

fn json_request(
  method: Method,
  uri: &str,
  headers: &[(&str, &str)],
  body: &Value,
) -> Request<Body> {
  let mut builder = Request::builder()
    .method(method)
    .uri(uri)
    .header(header::CONTENT_TYPE, "application/json");
  for (name, value) in headers {
    builder = builder.header(*name, *value);
  }
  builder
    .body(Body::from(serde_json::to_vec(body).unwrap_or_default()))
    .unwrap_or_else(|_| Request::new(Body::empty()))
}

async fn wait_for(condition: impl Fn() -> bool) -> bool {
  for _ in 0..200 {
    if condition() {
      return true;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  condition()
}

// ---------------------------------------------------------------------------
// Test doubles.
// ---------------------------------------------------------------------------

struct HeaderAuth;

impl AuthModule for HeaderAuth {
  fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> ModuleFuture<'a, AuthResult> {
    Box::pin(async move {
      if request.header("x-team") == Some("acme") {
        AuthResult::Allowed {
          caller: Caller {
            team_id: "acme".to_string(),
          },
          headers: BTreeMap::from([("x-auth-team".to_string(), "acme".to_string())]),
        }
      } else {
        AuthResult::Denied {
          refusal: Refusal::error(401, "missing team header"),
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

struct HostPolicy;

impl PolicyModule for HostPolicy {
  fn admit<'a>(
    &'a self,
    input: &'a firecrawl_server::service::AdmitInput,
  ) -> ModuleFuture<'a, PolicyAdmission> {
    Box::pin(async move {
      if input
        .body
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|url| url.contains("policy-blocked.test"))
      {
        return PolicyAdmission::refuse(Refusal::error(403, "policy refused this url"));
      }
      PolicyAdmission::allow(
        request_context(RequestFacts {
          team_id: input.caller.team_id.clone(),
          ..RequestFacts::default()
        }),
        input.body.clone(),
      )
    })
  }

  fn system(&self, purpose: &str, parent: Option<&RequestContext>) -> RequestContext {
    let mut ctx = request_context(RequestFacts {
      team_id: purpose.to_string(),
      ..RequestFacts::default()
    });
    ctx.zero_data_retention = parent.is_some_and(|parent| parent.zero_data_retention);
    ctx
  }

  fn context<'a>(&'a self, input: &'a PolicyContextInput) -> ModuleFuture<'a, PolicyContextResult> {
    Box::pin(async move {
      PolicyContextResult::Ok {
        ctx: request_context(RequestFacts {
          team_id: input.caller.team_id.clone(),
          ..RequestFacts::default()
        }),
        headers: BTreeMap::new(),
      }
    })
  }
}

struct HostBlocklist;

impl BlocklistModule for HostBlocklist {
  fn init<'a>(&'a self) -> ModuleFuture<'a, Result<(), String>> {
    Box::pin(async { Ok(()) })
  }
  fn is_blocked(&self, url: &str, _ctx: &RequestContext, _options: &BlocklistCheckOptions) -> bool {
    url.contains("blocklist-blocked.test")
  }
  fn has_scoped_rules(&self, _ctx: &RequestContext) -> bool {
    false
  }
}

#[derive(Clone)]
struct TeamBilling {
  charged: Arc<Mutex<Vec<BillingCharge>>>,
}

impl BillingModule for TeamBilling {
  fn authorize<'a>(
    &'a self,
    input: &'a AuthorizeInput,
  ) -> ModuleFuture<'a, firecrawl_server::service::Authorization> {
    Box::pin(async move {
      if input.caller.team_id == "broke" {
        firecrawl_server::service::Authorization::Denied {
          refusal: Refusal::error(402, "insufficient credits"),
        }
      } else {
        firecrawl_server::service::Authorization::Allowed {
          max_units: None,
          clamped_limit: None,
          handle: None,
          bypass_billing: false,
        }
      }
    })
  }

  fn charge<'a>(&'a self, event: &'a ChargeEvent) -> ModuleFuture<'a, Option<u64>> {
    Box::pin(async move {
      if let Ok(mut charged) = self.charged.lock() {
        charged.push((
          event.kind.as_str().to_string(),
          event.job_id.clone(),
          event.ctx.team_id.clone(),
        ));
      }
      None
    })
  }
}

struct CustomMessages;

impl MessagesModule for CustomMessages {
  fn error_contact(&self, error_id: Option<&str>) -> String {
    format!("CUSTOM_CONTACT:{}", error_id.unwrap_or("none"))
  }
  fn restricted_country_contact(&self) -> String {
    "custom country".to_string()
  }
  fn all_engines_failed_contact(&self) -> String {
    "custom engines".to_string()
  }
  fn file_fetch_proxy_error(&self, _kind: FetchProxyFileKind) -> String {
    "custom proxy".to_string()
  }
  fn file_prefetch_failed_contact(&self) -> String {
    "custom prefetch".to_string()
  }
}

fn fake_engine(
  name: &'static str,
  quality: i32,
  body: &'static str,
  calls: Arc<AtomicUsize>,
) -> Engine {
  Engine::new(
    name,
    quality,
    || true,
    move |request: EngineRequest| {
      let calls = Arc::clone(&calls);
      async move {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(EngineScrapeResult {
          url: request.url,
          html: body.to_string(),
          status_code: 200,
          ..EngineScrapeResult::default()
        })
      }
    },
  )
}

fn multipart_body(filename: &str, html: &str, options: Option<&str>) -> (String, Vec<u8>) {
  let boundary = "----svc-core-wiring-boundary";
  let mut body = Vec::new();
  body.extend_from_slice(
    format!(
      "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: text/html\r\n\r\n{html}\r\n"
    )
    .as_bytes(),
  );
  if let Some(options) = options {
    body.extend_from_slice(
      format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"options\"\r\n\r\n{options}\r\n"
      )
      .as_bytes(),
    );
  }
  body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
  (format!("multipart/form-data; boundary={boundary}"), body)
}

// ---------------------------------------------------------------------------
// Tests.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn contributed_engine_and_service_hooks_drive_core_scrape()
-> Result<(), Box<dyn std::error::Error>> {
  let engine_calls = Arc::new(AtomicUsize::new(0));
  let accepted = Arc::new(Mutex::new(Vec::<Value>::new()));
  let finished = Arc::new(Mutex::new(Vec::<Value>::new()));
  let completed = Arc::new(Mutex::new(Vec::<Value>::new()));

  let accepted_sink = Arc::clone(&accepted);
  let finished_sink = Arc::clone(&finished);
  let completed_sink = Arc::clone(&completed);

  let hooks = HookHandlers::new()
    .on_await(HookPoint::RequestAccepted, move |payload| {
      let sink = Arc::clone(&accepted_sink);
      async move {
        if let Ok(mut entries) = sink.lock() {
          entries.push(payload);
        }
        Ok(())
      }
    })
    .transform(
      HookPoint::ScrapeDocumentFinal,
      |mut value, _info| async move {
        let markdown = value
          .get("markdown")
          .and_then(Value::as_str)
          .unwrap_or_default()
          .to_string();
        value["markdown"] = json!(format!("{markdown}\n\nHOOK_MARKER"));
        Ok(Some(value))
      },
    )
    .on_await(HookPoint::ScrapeFinished, move |payload| {
      let sink = Arc::clone(&finished_sink);
      async move {
        if let Ok(mut entries) = sink.lock() {
          entries.push(payload);
        }
        Ok(())
      }
    })
    .observe(HookPoint::RequestCompleted, move |payload| {
      let sink = Arc::clone(&completed_sink);
      async move {
        if let Ok(mut entries) = sink.lock() {
          entries.push(payload);
        }
        Ok(())
      }
    });

  let service = create_service(
    ServiceConfig::new()
      .modules(ModulesConfig::new().auth(HeaderAuth))
      .extension(
        Extension::new("ext")
          .engine(fake_engine(
            "contributed-test",
            1000,
            "<html><body><main><h1>Contributed</h1><p>Engine body content</p></main></body></html>",
            Arc::clone(&engine_calls),
          ))
          .hooks(hooks),
      ),
    core_parts(),
  )?;

  let state = test_state().await?;
  let app = build_router_with_service(state, &service);

  // Denied by the service auth module before any scrape work.
  let denied = send(
    app.clone(),
    json_request(
      Method::POST,
      "/v2/scrape",
      &[],
      &json!({"url": "https://example.test/page", "blockAds": true}),
    ),
  )
  .await?;
  assert_eq!(denied.0, StatusCode::UNAUTHORIZED, "{:?}", denied.1);
  assert_eq!(denied.1["error"], "missing team header");
  assert_eq!(engine_calls.load(Ordering::SeqCst), 0);

  // Admitted under team acme with a trace id; the contributed engine wins
  // selection and the service hooks transform and observe the pipeline.
  let (status, body) = send(
    app,
    json_request(
      Method::POST,
      "/v2/scrape",
      &[("x-team", "acme"), ("x-request-id", "trace-core-1")],
      &json!({"url": "https://example.test/page", "blockAds": true}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["success"], true);
  let markdown = body["data"]["markdown"].as_str().unwrap_or_default();
  assert!(markdown.contains("Engine body content"), "{markdown}");
  assert!(markdown.contains("HOOK_MARKER"), "{markdown}");
  assert_eq!(engine_calls.load(Ordering::SeqCst), 1);

  let accepted_entries = accepted.lock().map(|v| v.clone()).unwrap_or_default();
  assert_eq!(accepted_entries.len(), 1);
  assert_eq!(accepted_entries[0]["kind"], "scrape");
  assert_eq!(accepted_entries[0]["ctx"]["teamId"], "acme");

  let finished_entries = finished.lock().map(|v| v.clone()).unwrap_or_default();
  assert_eq!(finished_entries.len(), 1);
  assert_eq!(finished_entries[0]["kind"], "scrape");
  assert_eq!(finished_entries[0]["ctx"]["teamId"], "acme");
  assert_eq!(finished_entries[0]["ctx"]["traceId"], "trace-core-1");
  assert!(finished_entries[0]["document"].is_object());

  assert!(
    wait_for(|| {
      completed
        .lock()
        .map(|entries| {
          entries.iter().any(|entry| {
            entry["route"] == "/v2/scrape"
              && entry["teamId"] == "acme"
              && entry["statusCode"] == 200
          })
        })
        .unwrap_or(false)
    })
    .await,
    "request.completed observer did not fire"
  );

  Ok(())
}

#[tokio::test]
async fn core_parse_uses_service_hooks_rules_and_modules() -> Result<(), Box<dyn std::error::Error>>
{
  let started_meta = Arc::new(Mutex::new(Vec::<Value>::new()));
  let finished = Arc::new(Mutex::new(Vec::<Value>::new()));
  let accepted = Arc::new(Mutex::new(Vec::<Value>::new()));

  let started_sink = Arc::clone(&started_meta);
  let finished_sink = Arc::clone(&finished);
  let accepted_sink = Arc::clone(&accepted);

  let hooks = HookHandlers::new()
    .on_await(HookPoint::RequestAccepted, move |payload| {
      let sink = Arc::clone(&accepted_sink);
      async move {
        if let Ok(mut entries) = sink.lock() {
          entries.push(payload);
        }
        Ok(())
      }
    })
    .transform(HookPoint::ScrapeStart, move |plan, info| {
      let sink = Arc::clone(&started_sink);
      async move {
        if let Ok(mut entries) = sink.lock() {
          entries.push(info);
        }
        Ok(Some(plan))
      }
    })
    .transform(
      HookPoint::ScrapeDocumentFinal,
      |mut value, _info| async move {
        let markdown = value
          .get("markdown")
          .and_then(Value::as_str)
          .unwrap_or_default()
          .to_string();
        value["markdown"] = json!(format!("{markdown}\n\nPARSE_HOOK_MARKER"));
        Ok(Some(value))
      },
    )
    .on_await(HookPoint::ScrapeFinished, move |payload| {
      let sink = Arc::clone(&finished_sink);
      async move {
        if let Ok(mut entries) = sink.lock() {
          entries.push(payload);
        }
        Ok(())
      }
    });

  let request_rules = RequestContributions::new()
    .field("parse", "applyRule")
    .field("parse", "rejectMe")
    .rule("parse-rule", |body, kind| {
      if kind != firecrawl_server::service::RequestKind::Parse {
        return Ok(());
      }
      if body.get("rejectMe").and_then(Value::as_bool) == Some(true) {
        return Err("rule says no".to_string());
      }
      if body.get("applyRule").and_then(Value::as_bool) == Some(true)
        && let Some(object) = body.as_object_mut()
      {
        object.insert("onlyMainContent".to_string(), json!(false));
      }
      Ok(())
    });

  let service = create_service(
    ServiceConfig::new().extension(Extension::new("ext").request(request_rules).hooks(hooks)),
    core_parts(),
  )?;

  let state = test_state().await?;
  let app = build_router_with_service(state, &service);

  let html = "<html><body><header>Top</header><main><h1>Hello parse</h1><p>Main content</p></main><footer>Bottom</footer></body></html>";
  let (content_type, body) = multipart_body("page.html", html, Some(r#"{"applyRule":true}"#));
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/parse")
    .header(header::CONTENT_TYPE, content_type)
    .body(Body::from(body))?;
  let (status, response) = send(app.clone(), request).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let markdown = response["data"]["markdown"].as_str().unwrap_or_default();
  assert!(markdown.contains("Hello parse"), "{markdown}");
  assert!(markdown.contains("PARSE_HOOK_MARKER"), "{markdown}");

  let accepted_entries = accepted.lock().map(|v| v.clone()).unwrap_or_default();
  assert_eq!(accepted_entries.len(), 1);
  assert_eq!(accepted_entries[0]["kind"], "parse");

  let started_entries = started_meta.lock().map(|v| v.clone()).unwrap_or_default();
  assert_eq!(started_entries.len(), 1);
  assert_eq!(started_entries[0]["options"]["onlyMainContent"], false);

  let finished_entries = finished.lock().map(|v| v.clone()).unwrap_or_default();
  assert_eq!(finished_entries.len(), 1);
  assert_eq!(finished_entries[0]["kind"], "parse");
  assert_eq!(finished_entries[0]["isParse"], true);

  // A request-translation rule rejects a parse request through the controller.
  let (content_type, body) = multipart_body("page.html", html, Some(r#"{"rejectMe":true}"#));
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/parse")
    .header(header::CONTENT_TYPE, content_type)
    .body(Body::from(body))?;
  let (status, response) = send(app, request).await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
  let error = response["error"].as_str().unwrap_or_default();
  assert!(error.contains("rule says no"), "{error}");

  Ok(())
}

#[tokio::test]
async fn core_parse_forwards_zero_data_retention_to_scrape_internal_options()
-> Result<(), Box<dyn std::error::Error>> {
  let service = create_service(ServiceConfig::new(), core_parts())?;
  let state = test_state().await?;
  let app = build_router_with_service(state, &service);
  let html = r#"<html><body><main><h1>ZDR Parse</h1><img src="https://example.com/pic.png" alt="Pic"></main></body></html>"#;

  // `zeroDataRetention: true` on the parse request must reach the scrape
  // pipeline's InternalOptions: image file hosting is blocked with the ZDR
  // warning instead of the unconfigured-host warning.
  let options = r#"{"formats":[{"type":"images","enrich":["file"]}],"zeroDataRetention":true}"#;
  let (content_type, body) = multipart_body("page.html", html, Some(options));
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/parse")
    .header(header::CONTENT_TYPE, content_type)
    .body(Body::from(body))?;
  let (status, response) = send(app.clone(), request).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let warning = response["data"]["warning"].as_str().unwrap_or_default();
  assert!(
    warning.contains("Image file hosting (enrich: 'file') is disabled under zero data retention"),
    "{warning}"
  );
  assert!(
    !warning.contains("is not configured on this instance"),
    "{warning}"
  );
  let details = response["data"]["imageDetails"]
    .as_array()
    .cloned()
    .unwrap_or_default();
  assert_eq!(details.len(), 1);
  assert!(details[0].get("fileUrl").is_none());

  // Control: the omitted flag takes the non-ZDR path.
  let (content_type, body) = multipart_body(
    "page.html",
    html,
    Some(r#"{"formats":[{"type":"images","enrich":["file"]}]}"#),
  );
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/parse")
    .header(header::CONTENT_TYPE, content_type)
    .body(Body::from(body))?;
  let (status, response) = send(app, request).await?;
  assert_eq!(status, StatusCode::OK, "{response}");
  let warning = response["data"]["warning"].as_str().unwrap_or_default();
  assert!(
    warning.contains("Image file hosting (enrich: 'file') is not configured on this instance."),
    "{warning}"
  );
  assert!(
    !warning.contains("disabled under zero data retention"),
    "{warning}"
  );
  Ok(())
}

#[tokio::test]
async fn service_modules_gate_meter_and_format_core_scrape()
-> Result<(), Box<dyn std::error::Error>> {
  let engine_calls = Arc::new(AtomicUsize::new(0));
  let charged = Arc::new(Mutex::new(Vec::new()));
  let rejected = Arc::new(Mutex::new(Vec::<Value>::new()));
  let rejected_sink = Arc::clone(&rejected);
  let hooks = HookHandlers::new().observe(HookPoint::RequestRejected, move |payload| {
    let sink = Arc::clone(&rejected_sink);
    async move {
      if let Ok(mut entries) = sink.lock() {
        entries.push(payload);
      }
      Ok(())
    }
  });

  let service = create_service(
    ServiceConfig::new()
      .modules(
        ModulesConfig::new()
          .auth(TeamHeaderAuth)
          .policy(HostPolicy)
          .blocklist(HostBlocklist)
          .billing(TeamBilling {
            charged: Arc::clone(&charged),
          }),
      )
      .extension(
        Extension::new("ext")
          .engine(fake_engine(
            "contributed-test",
            1000,
            "<html><body><main><p>Module test body</p></main></body></html>",
            Arc::clone(&engine_calls),
          ))
          .hooks(hooks),
      ),
    core_parts(),
  )?;

  let state = test_state().await?;
  let app = build_router_with_service(state, &service);

  // Policy module refusal.
  let (status, body) = send(
    app.clone(),
    json_request(
      Method::POST,
      "/v2/scrape",
      &[("x-team", "acme")],
      &json!({"url": "https://policy-blocked.test/page", "blockAds": true}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert_eq!(body["error"], "policy refused this url");

  // Blocklist module refusal.
  let (status, body) = send(
    app.clone(),
    json_request(
      Method::POST,
      "/v2/scrape",
      &[("x-team", "acme")],
      &json!({"url": "https://blocklist-blocked.test/page", "blockAds": true}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert!(
    body["error"]
      .as_str()
      .is_some_and(|error| error.contains("do not support this site")),
    "{body}"
  );

  // Billing module denial.
  let (status, body) = send(
    app.clone(),
    json_request(
      Method::POST,
      "/v2/scrape",
      &[("x-team", "broke")],
      &json!({"url": "https://example.test/page", "blockAds": true}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
  assert_eq!(body["error"], "insufficient credits");
  assert_eq!(engine_calls.load(Ordering::SeqCst), 0);

  assert!(
    wait_for(|| rejected
      .lock()
      .map(|entries| entries.len() >= 3)
      .unwrap_or(false))
    .await,
    "request.rejected observer did not fire for refusals"
  );

  // Admitted request succeeds and the billing module records the charge.
  let (status, body) = send(
    app,
    json_request(
      Method::POST,
      "/v2/scrape",
      &[("x-team", "acme")],
      &json!({"url": "https://example.test/page", "blockAds": true}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
  let charges = charged.lock().map(|v| v.clone()).unwrap_or_default();
  assert_eq!(charges.len(), 1);
  assert_eq!(charges[0].0, "scrape");
  assert!(charges[0].1.is_some());
  assert_eq!(charges[0].2, "acme");

  Ok(())
}

#[tokio::test]
async fn service_messages_module_formats_internal_response_failure()
-> Result<(), Box<dyn std::error::Error>> {
  let engine_calls = Arc::new(AtomicUsize::new(0));
  let hooks = HookHandlers::new()
    .transform(HookPoint::RequestResponding, |_value, _info| async move {
      Err(HookError::Message("respond hook failed".to_string()))
    });
  let service = create_service(
    ServiceConfig::new()
      .modules(ModulesConfig::new().messages(CustomMessages))
      .extension(
        Extension::new("ext")
          .engine(fake_engine(
            "contributed-test",
            1000,
            "<html><body><main><p>Messages test</p></main></body></html>",
            Arc::clone(&engine_calls),
          ))
          .hooks(hooks),
      ),
    core_parts(),
  )?;
  let state = test_state().await?;
  let app = build_router_with_service(state, &service);
  let (status, body) = send(
    app,
    json_request(
      Method::POST,
      "/v2/scrape",
      &[],
      &json!({"url": "https://example.test/page", "blockAds": true}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
  assert_eq!(body["code"], "UNKNOWN_ERROR");
  let error = body["error"].as_str().unwrap_or_default();
  assert!(error.contains("CUSTOM_CONTACT:"), "{error}");
  Ok(())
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

#[tokio::test]
async fn contributed_v2_routes_apply_core_admission_body_limit_and_timing()
-> Result<(), Box<dyn std::error::Error>> {
  use axum::extract::FromRequest as _;
  use axum::response::{IntoResponse, Json};
  use firecrawl_server::service::{RouteDefinition, Routes};
  use tokio::sync::oneshot;

  let entered = Arc::new(AtomicUsize::new(0));
  let entered_slow = Arc::clone(&entered);
  let (release_tx, release_rx) = oneshot::channel::<()>();
  let release_rx = Arc::new(Mutex::new(Some(release_rx)));
  let slow = RouteDefinition::post(
    "/v2/contributed-layers/slow",
    move |_request: axum::extract::Request| {
      let entered = Arc::clone(&entered_slow);
      let release_rx = Arc::clone(&release_rx);
      async move {
        entered.fetch_add(1, Ordering::SeqCst);
        if let Some(release) = release_rx.lock().ok().and_then(|mut slot| slot.take()) {
          let _ = release.await;
        }
        Json(json!({"ok": true})).into_response()
      }
    },
  )
  .named("contributed-slow");

  let echo = RouteDefinition::post(
    "/v2/contributed-layers/echo",
    |request: axum::extract::Request| async move {
      match axum::Json::<Value>::from_request(request, &()).await {
        Ok(axum::Json(value)) => Json(json!({"echo": value})).into_response(),
        Err(rejection) => rejection.into_response(),
      }
    },
  )
  .named("contributed-echo");

  let raw_calls = Arc::new(AtomicUsize::new(0));
  let raw_calls_handler = Arc::clone(&raw_calls);
  let raw = RouteDefinition::post(
    "/v2/contributed-layers/raw",
    move |request: axum::extract::Request| {
      let raw_calls = Arc::clone(&raw_calls_handler);
      async move {
        match axum::body::to_bytes(request.into_body(), usize::MAX).await {
          Ok(bytes) => {
            raw_calls.fetch_add(1, Ordering::SeqCst);
            Json(json!({"len": bytes.len()})).into_response()
          }
          Err(_) => (StatusCode::PAYLOAD_TOO_LARGE, "body too large").into_response(),
        }
      }
    },
  )
  .named("contributed-raw");

  let fail = RouteDefinition::get(
    "/v2/contributed-layers/fail",
    |_request: axum::extract::Request| async move {
      (
        StatusCode::BAD_REQUEST,
        Json(json!({"success": false, "code": "BAD_REQUEST", "error": "bad"})),
      )
        .into_response()
    },
  )
  .named("contributed-fail");

  let ongoing =
    RouteDefinition::get(
      "/v2/crawl/ongoing",
      |_request: axum::extract::Request| async move {
        Json(json!({"status": "ongoing"})).into_response()
      },
    )
    .named("contributed-ongoing");

  let custom = RouteDefinition::post(
    "/custom/contributed-layers/echo",
    |request: axum::extract::Request| async move {
      let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
      Json(json!({"len": bytes.len()})).into_response()
    },
  )
  .named("custom-echo");

  let admin = RouteDefinition::get(
    "/admin/contributed-layers/ping",
    |_request: axum::extract::Request| async move { Json(json!({"admin": true})).into_response() },
  )
  .named("admin-ping");

  let service = create_service(
    ServiceConfig::new().extension(
      Extension::new("contributed-layers").routes(
        Routes::new()
          .route(slow)
          .route(echo)
          .route(raw)
          .route(fail)
          .route(ongoing)
          .route(custom)
          .route(admin),
      ),
    ),
    core_parts(),
  )?;
  let mut state = test_state().await?;
  state.config.test_api_key = None;
  state.config.bull_auth_key = Some("admin-key".into());
  state.config.bull_auth_key_previous = None;
  state.config.api_max_active_requests = 1;
  state.config.api_max_queued_requests = 0;
  state.config.api_queue_timeout_ms = 0;
  let app = build_router_with_service(state, &service);

  // Timing: successful contributed /v2 route records the histogram with the
  // matched route label.
  let ok_labels =
    "version=\"v2\",method=\"POST\",route=\"/v2/contributed-layers/echo\",status=\"200\"";
  let before = firecrawl_telemetry::render_prometheus();
  let before_ok = metric_sample(
    &before,
    &format!("http_request_duration_seconds_count{{{ok_labels}}}"),
  );
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/contributed-layers/echo")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(r#"{"hello":"world"}"#))?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::OK);
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  let body: Value = serde_json::from_slice(&bytes)?;
  assert_eq!(body["echo"]["hello"], "world");
  let after = firecrawl_telemetry::render_prometheus();
  let after_ok = metric_sample(
    &after,
    &format!("http_request_duration_seconds_count{{{ok_labels}}}"),
  );
  assert_eq!(after_ok - before_ok, 1.0, "success histogram delta");

  // Timing: error responses record both the histogram and the error counter
  // with the bounded code label, preserving the response body.
  let error_labels = "version=\"v2\",method=\"GET\",route=\"/v2/contributed-layers/fail\",status=\"400\",code=\"BAD_REQUEST\"";
  let error_hist_labels =
    "version=\"v2\",method=\"GET\",route=\"/v2/contributed-layers/fail\",status=\"400\"";
  let before = firecrawl_telemetry::render_prometheus();
  let before_errors = metric_counter(&before, "http_request_errors_total", error_labels);
  let before_hist = metric_sample(
    &before,
    &format!("http_request_duration_seconds_count{{{error_hist_labels}}}"),
  );
  let request = Request::builder()
    .method(Method::GET)
    .uri("/v2/contributed-layers/fail")
    .body(Body::empty())?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::BAD_REQUEST);
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  assert!(String::from_utf8_lossy(&bytes).contains("BAD_REQUEST"));
  let after = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    metric_counter(&after, "http_request_errors_total", error_labels) - before_errors,
    1.0,
    "error counter delta"
  );
  assert_eq!(
    metric_sample(
      &after,
      &format!("http_request_duration_seconds_count{{{error_hist_labels}}}")
    ) - before_hist,
    1.0,
    "error histogram delta"
  );

  // Admission saturation: a slow contributed /v2 request holds the only
  // active slot; another contributed /v2 request gets the core 503 envelope
  // (also timed with the route label).
  let slow_app = app.clone();
  let slow_task = tokio::spawn(async move {
    let request = Request::builder()
      .method(Method::POST)
      .uri("/v2/contributed-layers/slow")
      .body(Body::empty())
      .expect("slow request");
    let response = slow_app.oneshot(request).await.expect("slow response");
    response.status()
  });
  assert!(
    wait_for(|| entered.load(Ordering::SeqCst) == 1).await,
    "slow contributed handler did not start"
  );
  let saturated_labels =
    "version=\"v2\",method=\"POST\",route=\"/v2/contributed-layers/echo\",status=\"503\"";
  let saturated_error_labels = "version=\"v2\",method=\"POST\",route=\"/v2/contributed-layers/echo\",status=\"503\",code=\"other\"";
  let before = firecrawl_telemetry::render_prometheus();
  let before_saturated = metric_sample(
    &before,
    &format!("http_request_duration_seconds_count{{{saturated_labels}}}"),
  );
  let before_saturated_errors =
    metric_counter(&before, "http_request_errors_total", saturated_error_labels);
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/contributed-layers/echo")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from("{}"))?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
  assert_eq!(
    response
      .headers()
      .get(header::RETRY_AFTER)
      .and_then(|value| value.to_str().ok()),
    Some("1")
  );
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  assert!(String::from_utf8_lossy(&bytes).contains("API_OVERLOADED"));
  let after = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    metric_sample(
      &after,
      &format!("http_request_duration_seconds_count{{{saturated_labels}}}")
    ) - before_saturated,
    1.0,
    "503 histogram delta"
  );
  assert_eq!(
    metric_counter(&after, "http_request_errors_total", saturated_error_labels)
      - before_saturated_errors,
    1.0,
    "503 error counter delta"
  );

  // Health/job-status routes bypass admission like core: a contributed
  // shadow of `/v2/crawl/ongoing` still answers while the slot is held.
  let bypass_labels = "version=\"v2\",method=\"GET\",route=\"/v2/crawl/ongoing\",status=\"200\"";
  let before = firecrawl_telemetry::render_prometheus();
  let before_bypass = metric_sample(
    &before,
    &format!("http_request_duration_seconds_count{{{bypass_labels}}}"),
  );
  let request = Request::builder()
    .method(Method::GET)
    .uri("/v2/crawl/ongoing")
    .body(Body::empty())?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::OK);
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  assert!(String::from_utf8_lossy(&bytes).contains("ongoing"));
  let after = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    metric_sample(
      &after,
      &format!("http_request_duration_seconds_count{{{bypass_labels}}}")
    ) - before_bypass,
    1.0,
    "bypassed status route histogram delta"
  );

  // Custom non-/v2 routes are unaffected: no admission while saturated, no
  // 10 MiB JSON cap, and no core v2 timing series.
  let custom_marker = "route=\"/custom/contributed-layers/echo\"";
  assert!(
    !firecrawl_telemetry::render_prometheus().contains(custom_marker),
    "custom route should not have a core timing series before the request"
  );
  let big_custom = vec![b'x'; 11 * 1024 * 1024];
  let request = Request::builder()
    .method(Method::POST)
    .uri("/custom/contributed-layers/echo")
    .body(Body::from(big_custom))?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::OK);
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  let body: Value = serde_json::from_slice(&bytes)?;
  assert_eq!(body["len"], 11 * 1024 * 1024);
  assert!(
    !firecrawl_telemetry::render_prometheus().contains(custom_marker),
    "custom route should not be timed by the core v2 timing layer"
  );

  // Contributed admin routes keep admin auth and are not admission-gated.
  let request = Request::builder()
    .method(Method::GET)
    .uri("/admin/contributed-layers/ping")
    .body(Body::empty())?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
  let request = Request::builder()
    .method(Method::GET)
    .uri("/admin/contributed-layers/ping")
    .header(header::AUTHORIZATION, "Bearer admin-key")
    .body(Body::empty())?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::OK);

  // Release the held slot.
  let _ = release_tx.send(());
  let slow_status = slow_task.await?;
  assert_eq!(slow_status, StatusCode::OK);

  // Oversized JSON > 10 MiB is rejected by the core body limit (status 413
  // from the JSON extractor) and the rejection is timed with the route label.
  let oversized_json = format!("{{\"pad\":\"{}\"}}", "a".repeat(10 * 1024 * 1024));
  assert!(oversized_json.len() > 10 * 1024 * 1024);
  let too_large_labels =
    "version=\"v2\",method=\"POST\",route=\"/v2/contributed-layers/echo\",status=\"413\"";
  let before = firecrawl_telemetry::render_prometheus();
  let before_too_large = metric_sample(
    &before,
    &format!("http_request_duration_seconds_count{{{too_large_labels}}}"),
  );
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/contributed-layers/echo")
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(oversized_json))?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
  let after = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    metric_sample(
      &after,
      &format!("http_request_duration_seconds_count{{{too_large_labels}}}")
    ) - before_too_large,
    1.0,
    "413 histogram delta"
  );

  // Raw-body contributed handlers are bounded too: declared content-length
  // rejects before the handler, and the limited body wrapper stops a raw read
  // when the header is absent.
  let oversized_raw = vec![b'x'; 10 * 1024 * 1024 + 1];
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/contributed-layers/raw")
    .header(header::CONTENT_LENGTH, oversized_raw.len().to_string())
    .body(Body::from(oversized_raw.clone()))?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
  assert_eq!(
    raw_calls.load(Ordering::SeqCst),
    0,
    "raw handler must not run for an oversized declared body"
  );
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/contributed-layers/raw")
    .body(Body::from(oversized_raw))?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
  assert_eq!(
    raw_calls.load(Ordering::SeqCst),
    0,
    "raw handler must not receive an oversized body"
  );
  let request = Request::builder()
    .method(Method::POST)
    .uri("/v2/contributed-layers/raw")
    .body(Body::from("ok"))?;
  let response = app.clone().oneshot(request).await?;
  assert_eq!(response.status(), StatusCode::OK);
  assert_eq!(raw_calls.load(Ordering::SeqCst), 1);

  Ok(())
}

#[tokio::test]
async fn contributed_v2_routes_wait_for_admission_slot_when_queued()
-> Result<(), Box<dyn std::error::Error>> {
  use axum::response::{IntoResponse, Json};
  use firecrawl_server::service::{RouteDefinition, Routes};
  use tokio::sync::oneshot;

  let entered = Arc::new(AtomicUsize::new(0));
  let entered_slow = Arc::clone(&entered);
  let (release_tx, release_rx) = oneshot::channel::<()>();
  let release_rx = Arc::new(Mutex::new(Some(release_rx)));
  let slow = RouteDefinition::post(
    "/v2/contributed-layers/slow",
    move |_request: axum::extract::Request| {
      let entered = Arc::clone(&entered_slow);
      let release_rx = Arc::clone(&release_rx);
      async move {
        entered.fetch_add(1, Ordering::SeqCst);
        if let Some(release) = release_rx.lock().ok().and_then(|mut slot| slot.take()) {
          let _ = release.await;
        }
        Json(json!({"ok": true})).into_response()
      }
    },
  )
  .named("contributed-slow");
  let echo = RouteDefinition::post(
    "/v2/contributed-layers/echo",
    |_request: axum::extract::Request| async move { Json(json!({"ok": true})).into_response() },
  )
  .named("contributed-echo");
  let service = create_service(
    ServiceConfig::new().extension(
      Extension::new("contributed-layers-wait").routes(Routes::new().route(slow).route(echo)),
    ),
    core_parts(),
  )?;
  let mut state = test_state().await?;
  state.config.test_api_key = None;
  state.config.api_max_active_requests = 1;
  state.config.api_max_queued_requests = 1;
  state.config.api_queue_timeout_ms = 5_000;
  let app = build_router_with_service(state, &service);

  let slow_app = app.clone();
  let slow_task = tokio::spawn(async move {
    let request = Request::builder()
      .method(Method::POST)
      .uri("/v2/contributed-layers/slow")
      .body(Body::empty())
      .expect("slow request");
    let response = slow_app.oneshot(request).await.expect("slow response");
    response.status()
  });
  assert!(
    wait_for(|| entered.load(Ordering::SeqCst) == 1).await,
    "slow contributed handler did not start"
  );

  let queued_app = app.clone();
  let queued = tokio::spawn(async move {
    let request = Request::builder()
      .method(Method::POST)
      .uri("/v2/contributed-layers/echo")
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from("{}"))
      .expect("queued request");
    let response = queued_app.oneshot(request).await.expect("queued response");
    response.status()
  });
  tokio::time::sleep(Duration::from_millis(100)).await;
  assert!(
    !queued.is_finished(),
    "second contributed /v2 request should wait for an admission slot"
  );

  let _ = release_tx.send(());
  let slow_status = slow_task.await?;
  assert_eq!(slow_status, StatusCode::OK);
  let queued_status = tokio::time::timeout(Duration::from_secs(2), queued).await??;
  assert_eq!(queued_status, StatusCode::OK);
  Ok(())
}
