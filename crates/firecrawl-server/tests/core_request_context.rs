//! Core `/v2/*` request-context propagation tests: interleaved requests through
//! the real `build_router_with_service` application router keep isolated
//! owner/trace/context, a service-contributed caller and middleware are visible
//! downstream in core controllers, and the stored job/crawl context readers
//! (`job_context`, `crawl_context`, `stored_zero_data_retention`) drive real
//! controller paths.
//!
//! The router needs a `CrawlStore` (Redis) and a queue. To keep the test
//! hermetic, a tiny in-process RESP server implements the handful of commands
//! the crawl store uses and an in-memory `FdbQueueClient` serves queue jobs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;

use firecrawl_queue::queue::{
  FdbClaimedJob, FdbEnqueueJob, FdbFuture, FdbJobOutcome, FdbJobSnapshot, FdbJobStatus,
  FdbQueueClient, FdbQueueCounts, FdbQueueOptions, FdbSweepSummary,
};
use firecrawl_queue::{CrawlStore, JobCrawlerOptions, QueueService, StoredCrawl};
use firecrawl_server::request_context::{Caller, current};
use firecrawl_server::service::{
  AuthModule, AuthRequest, AuthResult, CoreParts, Extension, HttpComponent, ModuleFuture,
  ServiceConfig, create_service,
};
use firecrawl_server::{AppState, build_router_with_service};
use firecrawl_types::Config;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// In-process fake Redis (RESP2) for the crawl store.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeRedisState {
  strings: HashMap<String, String>,
  sets: HashMap<String, BTreeSet<String>>,
  commands: Vec<Vec<String>>,
}

struct FakeRedis {
  addr: SocketAddr,
  state: Arc<Mutex<FakeRedisState>>,
}

impl FakeRedis {
  async fn start() -> std::io::Result<Self> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = Arc::new(Mutex::new(FakeRedisState::default()));
    let accept_state = Arc::clone(&state);
    tokio::spawn(async move {
      while let Ok((stream, _)) = listener.accept().await {
        let state = Arc::clone(&accept_state);
        tokio::spawn(async move {
          let _ = serve_redis_connection(stream, state).await;
        });
      }
    });
    Ok(Self { addr, state })
  }

  fn url(&self) -> String {
    format!("redis://{}", self.addr)
  }

  fn commands(&self) -> Vec<Vec<String>> {
    self
      .state
      .lock()
      .map(|state| state.commands.clone())
      .unwrap_or_default()
  }
}

fn bulk(value: &str) -> String {
  format!("${}\r\n{}\r\n", value.len(), value)
}

fn handle_redis_command(args: &[String], state: &Arc<Mutex<FakeRedisState>>) -> String {
  let command = args
    .first()
    .map(|value| value.to_ascii_uppercase())
    .unwrap_or_default();
  let key = args.get(1).cloned().unwrap_or_default();
  let mut state = match state.lock() {
    Ok(state) => state,
    Err(poisoned) => poisoned.into_inner(),
  };
  state.commands.push(args.to_vec());
  match command.as_str() {
    "GET" => match state.strings.get(&key) {
      Some(value) => bulk(value),
      None => "$-1\r\n".to_string(),
    },
    "SET" => {
      if let Some(value) = args.get(2) {
        state.strings.insert(key, value.clone());
      }
      "+OK\r\n".to_string()
    }
    "DEL" => {
      let removed = usize::from(state.strings.remove(&key).is_some())
        .saturating_add(usize::from(state.sets.remove(&key).is_some()));
      format!(":{removed}\r\n")
    }
    "EXISTS" => {
      let exists = usize::from(state.strings.contains_key(&key))
        .saturating_add(usize::from(state.sets.contains_key(&key)));
      format!(":{exists}\r\n")
    }
    "EXPIRE" | "PEXPIRE" => ":1\r\n".to_string(),
    "SADD" => {
      let set = state.sets.entry(key).or_default();
      let before = set.len();
      for member in args.iter().skip(2) {
        set.insert(member.clone());
      }
      let added = set.len().saturating_sub(before);
      format!(":{added}\r\n")
    }
    "SREM" => {
      let set = state.sets.entry(key).or_default();
      let before = set.len();
      for member in args.iter().skip(2) {
        set.remove(member);
      }
      let removed = before.saturating_sub(set.len());
      format!(":{removed}\r\n")
    }
    "SMEMBERS" => {
      let members = state.sets.get(&key).cloned().unwrap_or_default();
      let mut out = format!("*{}\r\n", members.len());
      for member in members {
        out.push_str(&bulk(&member));
      }
      out
    }
    "SCARD" => {
      let count = state.sets.get(&key).map(BTreeSet::len).unwrap_or(0);
      format!(":{count}\r\n")
    }
    "PING" => "+PONG\r\n".to_string(),
    "CLIENT" => "+OK\r\n".to_string(),
    _ => "+OK\r\n".to_string(),
  }
}

async fn serve_redis_connection(
  stream: TcpStream,
  state: Arc<Mutex<FakeRedisState>>,
) -> std::io::Result<()> {
  let (read_half, mut write_half) = stream.into_split();
  let mut reader = BufReader::new(read_half);
  loop {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
      return Ok(());
    }
    let line = line.trim_end_matches(['\r', '\n']);
    let Some(count) = line.strip_prefix('*').and_then(|n| n.parse::<usize>().ok()) else {
      continue;
    };
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
      let mut length_line = String::new();
      if reader.read_line(&mut length_line).await? == 0 {
        return Ok(());
      }
      let length_line = length_line.trim_end_matches(['\r', '\n']);
      let Some(length) = length_line
        .strip_prefix('$')
        .and_then(|n| n.parse::<usize>().ok())
      else {
        return Ok(());
      };
      let mut buffer = vec![0u8; length.saturating_add(2)];
      reader.read_exact(&mut buffer).await?;
      buffer.truncate(length);
      args.push(String::from_utf8_lossy(&buffer).to_string());
    }
    let reply = handle_redis_command(&args, &state);
    write_half.write_all(reply.as_bytes()).await?;
    write_half.flush().await?;
  }
}

// ---------------------------------------------------------------------------
// In-memory FDB queue client with per-id job snapshots.
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct MockFdb {
  jobs: Mutex<HashMap<String, FdbJobSnapshot>>,
}

impl MockFdb {
  fn insert_job(&self, id: &str, payload: Value, returnvalue: Option<Value>) {
    let snapshot = FdbJobSnapshot {
      status: FdbJobStatus::Completed,
      created_at_ms: 1_700_000_000_000,
      priority: 0,
      finished_at_ms: Some(1_700_000_001_000),
      payload_chunks: 1,
      payload: Some(payload),
      returnvalue,
      failed_reason: None,
    };
    if let Ok(mut jobs) = self.jobs.lock() {
      jobs.insert(id.to_string(), snapshot);
    }
  }
}

impl FdbQueueClient for MockFdb {
  fn health(&self) -> FdbFuture<'_, i64> {
    Box::pin(async { Ok(1) })
  }

  fn enqueue(&self, _queue: &str, _job: FdbEnqueueJob) -> FdbFuture<'_, bool> {
    Box::pin(async { Ok(true) })
  }

  fn read_job(&self, _queue: &str, id: &str) -> FdbFuture<'_, Option<FdbJobSnapshot>> {
    let snapshot = self.jobs.lock().ok().and_then(|jobs| jobs.get(id).cloned());
    Box::pin(async move { Ok(snapshot) })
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
    Box::pin(async {
      Ok(FdbQueueCounts {
        queued: 1,
        active: 2,
        ..FdbQueueCounts::default()
      })
    })
  }

  fn sweep_expired(&self, _queue: &str) -> FdbFuture<'_, FdbSweepSummary> {
    Box::pin(async { Ok(FdbSweepSummary::default()) })
  }

  fn ready_shards(&self, _queue: &str) -> FdbFuture<'_, Option<Vec<u32>>> {
    Box::pin(async { Ok(Some(Vec::new())) })
  }
}

// ---------------------------------------------------------------------------
// Service auth + middleware contributing context downstream.
// ---------------------------------------------------------------------------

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

fn test_config(redis_url: &str) -> Config {
  let mut config = Config::from_env();
  config.env = Some("test".into());
  config.test_api_key = None;
  config.bull_auth_key = None;
  config.redis_url = Some(redis_url.to_string());
  config.redis_rate_limit_url = None;
  config.otel_service_name = Some("svc-context-test".into());
  config
}

async fn build_test_app(
  redis: &FakeRedis,
  fdb: Arc<MockFdb>,
) -> Result<Router, Box<dyn std::error::Error>> {
  let config = test_config(&redis.url());
  let queue = QueueService::connect_fdb(fdb, FdbQueueOptions::default());
  let store = CrawlStore::connect(&config).await?;

  let observer = HttpComponent::middleware(
    "context-observer",
    |request: Request, next: Next| async move {
      let delay_ms = request
        .headers()
        .get("x-delay-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
      let ctx = current().unwrap_or_default();
      ctx.state.add_warning(format!("seen-{}", ctx.owner));
      if delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
      }
      let mut response = next.run(request).await;
      let ctx = current().unwrap_or_default();
      let snapshot = ctx.service_snapshot();
      let headers = response.headers_mut();
      let mut set = |name: &'static str, value: String| {
        if let Ok(value) = HeaderValue::from_str(&value) {
          headers.insert(name, value);
        }
      };
      set("x-ctx-owner", ctx.owner.clone());
      set("x-ctx-trace", ctx.trace_id.clone());
      set("x-ctx-team", ctx.team_id.clone());
      set("x-ctx-warnings", ctx.state.warnings().join(","));
      set(
        "x-ctx-service",
        snapshot
          .as_ref()
          .map(|snap| snap.name.clone())
          .unwrap_or_default(),
      );
      set(
        "x-ctx-extensions",
        snapshot
          .as_ref()
          .map(|snap| snap.extensions.join(","))
          .unwrap_or_default(),
      );
      response
    },
  );

  let service = Arc::new(create_service(
    ServiceConfig::new()
      .modules(firecrawl_server::service::ModulesConfig::new().auth(TeamHeaderAuth))
      .extension(Extension::new("ctx").http(observer)),
    CoreParts::new(Extension::new("core")),
  )?);

  Ok(build_router_with_service(
    AppState {
      config,
      queue,
      store,
      country_db: None,
      service: None,
    },
    &service,
  ))
}

struct TestResponse {
  status: StatusCode,
  headers: HeaderMap,
  json: Value,
}

async fn send(
  app: &Router,
  method: &str,
  uri: &str,
  headers: &[(&str, &str)],
  body: Option<Value>,
) -> Result<TestResponse, Box<dyn std::error::Error>> {
  let mut builder = axum::http::Request::builder().method(method).uri(uri);
  for (name, value) in headers {
    builder = builder.header(*name, *value);
  }
  let body = match body {
    Some(value) => Body::from(serde_json::to_string(&value)?),
    None => Body::empty(),
  };
  let request = builder
    .header("content-type", "application/json")
    .body(body)?;
  let response = app.clone().oneshot(request).await?;
  let status = response.status();
  let headers = response.headers().clone();
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
  Ok(TestResponse {
    status,
    headers,
    json,
  })
}

fn header<'a>(response: &'a TestResponse, name: &str) -> &'a str {
  response
    .headers
    .get(name)
    .and_then(|value| value.to_str().ok())
    .unwrap_or("")
}

#[tokio::test]
async fn core_routes_keep_interleaved_request_contexts_isolated()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let app = build_test_app(&redis, Arc::new(MockFdb::default())).await?;

  // Two interleaved core `/v2/team/queue-status` requests: alice is slower so
  // bob's request completes while alice is still inside the handler.
  let first = send(
    &app,
    "GET",
    "/v2/team/queue-status",
    &[
      ("x-team", "alice"),
      ("x-request-id", "trace-a"),
      ("x-delay-ms", "40"),
    ],
    None,
  );
  let second = send(
    &app,
    "GET",
    "/v2/team/queue-status",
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
  for (response, owner, trace) in [(&first, "alice", "trace-a"), (&second, "bob", "trace-b")] {
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json["success"], json!(true));
    assert_eq!(header(response, "x-ctx-owner"), owner);
    assert_eq!(header(response, "x-ctx-team"), owner);
    assert_eq!(header(response, "x-ctx-trace"), trace);
    assert_eq!(header(response, "x-ctx-warnings"), format!("seen-{owner}"));
    assert_eq!(header(response, "x-ctx-service"), "svc-context-test");
    assert_eq!(header(response, "x-ctx-extensions"), "core,ctx");
  }
  // The core queue-status controller reads the request context team for its
  // most-recent-success lookup.
  let commands = redis.commands();
  let gets: Vec<String> = commands
    .iter()
    .filter(|command| command.first().is_some_and(|cmd| cmd == "GET"))
    .filter_map(|command| command.get(1).cloned())
    .collect();
  assert!(
    gets.iter().any(|key| key == "most-recent-success:alice"),
    "{gets:?}"
  );
  assert!(
    gets.iter().any(|key| key == "most-recent-success:bob"),
    "{gets:?}"
  );

  // Two more interleaved requests to another core route; a missing request id
  // gets a generated trace id that stays isolated per request.
  let carol = send(
    &app,
    "GET",
    "/v2/concurrency-check",
    &[
      ("x-team", "carol"),
      ("x-request-id", "trace-c"),
      ("x-delay-ms", "30"),
    ],
    None,
  );
  let dave = send(
    &app,
    "GET",
    "/v2/concurrency-check",
    &[("x-team", "dave"), ("x-request-id", "trace-d")],
    None,
  );
  let (carol, dave) = tokio::join!(carol, dave);
  let carol = carol?;
  let dave = dave?;
  assert_eq!(carol.status, StatusCode::OK);
  assert_eq!(dave.status, StatusCode::OK);
  assert_eq!(header(&carol, "x-ctx-owner"), "carol");
  assert_eq!(header(&carol, "x-ctx-trace"), "trace-c");
  assert_eq!(header(&dave, "x-ctx-owner"), "dave");
  assert_eq!(header(&dave, "x-ctx-trace"), "trace-d");
  assert_eq!(carol.json["concurrency"], json!(2));
  assert_eq!(dave.json["concurrency"], json!(2));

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

#[tokio::test]
async fn unmatched_v2_404_and_wrong_method_record_timing_once()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let app = build_test_app(&redis, Arc::new(MockFdb::default())).await?;

  // Unmatched non-v2 paths never record v2 timing.
  let before = firecrawl_telemetry::render_prometheus();
  let non_v2 = send(&app, "GET", "/nope", &[], None).await?;
  assert_eq!(non_v2.status, StatusCode::NOT_FOUND);
  let after_non_v2 = firecrawl_telemetry::render_prometheus();
  let unmatched_404 = "http_request_duration_seconds_count{version=\"v2\",method=\"GET\",route=\"unmatched\",status=\"404\"}";
  assert_eq!(
    metric_sample(&after_non_v2, unmatched_404),
    metric_sample(&before, unmatched_404)
  );

  // Unmatched /v2/... 404s reach the timing layer and collapse onto the
  // bounded `unmatched` route label with the NOT_FOUND body code as `other`.
  let missing = send(
    &app,
    "GET",
    "/v2/definitely-not-a-route/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3",
    &[],
    None,
  )
  .await?;
  assert_eq!(missing.status, StatusCode::NOT_FOUND);
  assert_eq!(missing.json["code"], json!("NOT_FOUND"));
  let after_missing = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    metric_sample(&after_missing, unmatched_404) - metric_sample(&after_non_v2, unmatched_404),
    1.0
  );
  let unmatched_error = "http_request_errors_total{version=\"v2\",method=\"GET\",route=\"unmatched\",status=\"404\",code=\"other\"}";
  assert_eq!(
    metric_sample(&after_missing, unmatched_error) - metric_sample(&after_non_v2, unmatched_error),
    1.0
  );

  // A matched v2 route records exactly once under its route template.
  let matched = "http_request_duration_seconds_count{version=\"v2\",method=\"GET\",route=\"/v2/parse/formats\",status=\"200\"}";
  let ok = send(&app, "GET", "/v2/parse/formats", &[], None).await?;
  assert_eq!(ok.status, StatusCode::OK);
  let after_matched = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    metric_sample(&after_matched, matched) - metric_sample(&after_missing, matched),
    1.0
  );

  // A wrong-method hit is labeled `unmatched` (the terminal handler answers
  // 405) and records once with the METHOD_NOT_ALLOWED code as `other`.
  let wrong = send(&app, "GET", "/v2/map", &[], None).await?;
  assert_eq!(wrong.status, StatusCode::METHOD_NOT_ALLOWED);
  let after_wrong = firecrawl_telemetry::render_prometheus();
  let wrong_405 = "http_request_duration_seconds_count{version=\"v2\",method=\"GET\",route=\"unmatched\",status=\"405\"}";
  assert_eq!(
    metric_sample(&after_wrong, wrong_405) - metric_sample(&after_matched, wrong_405),
    1.0
  );
  let wrong_error = "http_request_errors_total{version=\"v2\",method=\"GET\",route=\"unmatched\",status=\"405\",code=\"other\"}";
  assert_eq!(
    metric_sample(&after_wrong, wrong_error) - metric_sample(&after_matched, wrong_error),
    1.0
  );
  Ok(())
}

#[tokio::test]
async fn stored_job_and_crawl_context_readers_drive_core_controllers()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let fdb = Arc::new(MockFdb::default());
  let app = build_test_app(&redis, Arc::clone(&fdb)).await?;

  let config = test_config(&redis.url());
  let store = CrawlStore::connect(&config).await?;

  // Seed two active crawls whose stored context carries their owner teams.
  let alice_crawl = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3";
  let bob_crawl = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b4";
  let alice_stored = StoredCrawl {
    team_id: "alice".into(),
    origin_url: Some("https://alice.example".into()),
    crawler_options: Some(JobCrawlerOptions::default()),
    created_at: Some(1_700_000_000_000),
    ctx: Some(json!({ "teamId": "alice", "zeroDataRetention": false })),
    zero_data_retention: Some(false),
    ..StoredCrawl::default()
  };
  let bob_stored = StoredCrawl {
    team_id: "bob".into(),
    origin_url: Some("https://bob.example".into()),
    crawler_options: Some(JobCrawlerOptions::default()),
    created_at: Some(1_700_000_000_000),
    ctx: Some(json!({ "teamId": "bob", "zeroDataRetention": true })),
    zero_data_retention: Some(true),
    ..StoredCrawl::default()
  };
  store.save_crawl(alice_crawl, &alice_stored).await?;
  store.save_crawl(bob_crawl, &bob_stored).await?;
  store.track_active_crawl(alice_crawl).await?;
  store.track_active_crawl(bob_crawl).await?;

  // `/v2/crawl/ongoing` filters by the context team read from the stored crawl.
  let alice_ongoing = send(
    &app,
    "GET",
    "/v2/crawl/ongoing",
    &[("x-team", "alice"), ("x-request-id", "trace-ongoing-alice")],
    None,
  )
  .await?;
  assert_eq!(
    alice_ongoing.status,
    StatusCode::OK,
    "{}",
    alice_ongoing.json
  );
  let crawls = alice_ongoing.json["crawls"]
    .as_array()
    .cloned()
    .unwrap_or_default();
  assert_eq!(crawls.len(), 1, "{}", alice_ongoing.json);
  assert_eq!(crawls[0]["id"], json!(alice_crawl));
  assert_eq!(crawls[0]["teamId"], json!("alice"));

  // `/v2/crawl/:id/errors` enforces the stored crawl context owner.
  let forbidden = send(
    &app,
    "GET",
    &format!("/v2/crawl/{alice_crawl}/errors"),
    &[("x-team", "bob"), ("x-request-id", "trace-errors-bob")],
    None,
  )
  .await?;
  assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
  assert_eq!(forbidden.json["error"], json!("Forbidden"));

  let allowed = send(
    &app,
    "GET",
    &format!("/v2/crawl/{bob_crawl}/errors"),
    &[("x-team", "bob"), ("x-request-id", "trace-errors-bob")],
    None,
  )
  .await?;
  assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.json);
  assert_eq!(allowed.json["errors"], json!([]));

  // `/v2/scrape/:jobId` reads the stored job context: a ZDR job is refused,
  // another team's job is forbidden, and the owner's non-ZDR job is returned.
  let zdr_job = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b5";
  let bob_job = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b6";
  let alice_job = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b7";
  fdb.insert_job(
    zdr_job,
    json!({
      "url": "https://zdr.example",
      "team_id": "alice",
      "ctx": { "teamId": "alice", "zeroDataRetention": true }
    }),
    Some(json!({ "markdown": "secret", "metadata": {} })),
  );
  fdb.insert_job(
    bob_job,
    json!({
      "url": "https://bob.example",
      "team_id": "bob",
      "ctx": { "teamId": "bob", "zeroDataRetention": false }
    }),
    Some(json!({ "markdown": "bob", "metadata": {} })),
  );
  fdb.insert_job(
    alice_job,
    json!({
      "url": "https://alice.example",
      "team_id": "alice",
      "zeroDataRetention": false
    }),
    Some(json!({ "markdown": "hello", "metadata": {} })),
  );

  let zdr = send(
    &app,
    "GET",
    &format!("/v2/scrape/{zdr_job}"),
    &[("x-team", "alice"), ("x-request-id", "trace-zdr")],
    None,
  )
  .await?;
  assert_eq!(zdr.status, StatusCode::BAD_REQUEST, "{}", zdr.json);
  assert!(
    zdr.json["error"]
      .as_str()
      .is_some_and(|message| message.contains("zero data retention"))
  );

  let other_team = send(
    &app,
    "GET",
    &format!("/v2/scrape/{bob_job}"),
    &[("x-team", "alice"), ("x-request-id", "trace-other")],
    None,
  )
  .await?;
  assert_eq!(
    other_team.status,
    StatusCode::FORBIDDEN,
    "{}",
    other_team.json
  );
  assert_eq!(
    other_team.json["error"],
    json!("You are not allowed to access this resource.")
  );

  let own = send(
    &app,
    "GET",
    &format!("/v2/scrape/{alice_job}"),
    &[("x-team", "alice"), ("x-request-id", "trace-own")],
    None,
  )
  .await?;
  assert_eq!(own.status, StatusCode::OK, "{}", own.json);
  assert_eq!(own.json["data"]["markdown"], json!("hello"));

  // `team/queue-status` read most-recent-success for the context owner.
  let queue_status = send(
    &app,
    "GET",
    "/v2/team/queue-status",
    &[("x-team", "bob"), ("x-request-id", "trace-queue-bob")],
    None,
  )
  .await?;
  assert_eq!(queue_status.status, StatusCode::OK, "{}", queue_status.json);
  let commands = redis.commands();
  assert!(commands.iter().any(|command| {
    command.first().is_some_and(|cmd| cmd == "GET")
      && command
        .get(1)
        .is_some_and(|key| key == "most-recent-success:bob")
  }));

  Ok(())
}
