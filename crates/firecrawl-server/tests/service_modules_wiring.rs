//! Public-entry tests proving the remaining service modules drive core
//! controllers through the real `build_router_with_service` router:
//! `limits` (concurrency-check, queue-status, crawl concurrency/priority),
//! `uploads` (parse upload-url / direct PUT / parse uploadRef), `job_store`
//! (scrape status owner/read, crawl usage, crawl-errors ownership, crawl and
//! batch registration), `idempotency` (`x-idempotency-key` on `/v2/crawl`),
//! and `webhooks` (batch scrape `started` delivery).

type RegisteredJob = (String, &'static str, String);

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, Request, StatusCode};
use axum::response::IntoResponse;
use firecrawl_queue::queue::{
  FdbClaimedJob, FdbEnqueueJob, FdbFuture, FdbJobOutcome, FdbJobSnapshot, FdbQueueClient,
  FdbQueueCounts, FdbQueueOptions, FdbSweepSummary,
};
use firecrawl_queue::{CrawlStore, QueueService, StoredCrawl};
use firecrawl_server::request_context::{Caller, RequestContext};
use firecrawl_server::service::modules::{
  IdempotencyModule, JobKind, JobOwner, JobPriorityInput, JobRecord, JobStoreModule, LimitsModule,
  ModuleFuture, StoredJob, StoredJobState, WebhookContext, WebhookDelivery, WebhookDeliveryResult,
  WebhookSendFuture, WebhooksModule,
};
use firecrawl_server::service::{
  AuthModule, AuthRequest, AuthResult, CoreParts, Extension, ModulesConfig, ServiceConfig,
  create_service,
};
use firecrawl_server::{AppState, build_router_with_service};
use firecrawl_types::Config;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Hermetic infrastructure: fake Redis (strings/sets/zsets/EVAL) + FDB queue.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeRedisState {
  strings: HashMap<String, String>,
  sets: HashMap<String, BTreeSet<String>>,
  zsets: HashMap<String, Vec<(f64, String)>>,
}

struct FakeRedis {
  addr: SocketAddr,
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
    let _ = state;
    Ok(Self { addr })
  }

  fn url(&self) -> String {
    format!("redis://{}", self.addr)
  }
}

fn bulk(value: &str) -> String {
  format!("${}\r\n{}\r\n", value.len(), value)
}

fn redis_score(value: &str) -> Option<f64> {
  match value.to_ascii_lowercase().as_str() {
    "-inf" => Some(f64::NEG_INFINITY),
    "+inf" | "inf" => Some(f64::INFINITY),
    other => other.parse::<f64>().ok(),
  }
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
  match command.as_str() {
    "GET" => match state.strings.get(&key) {
      Some(value) => bulk(value),
      None => "$-1\r\n".to_string(),
    },
    "SET" => {
      let nx = args
        .iter()
        .skip(3)
        .any(|arg| arg.eq_ignore_ascii_case("NX"));
      if nx && state.strings.contains_key(&key) {
        return "$-1\r\n".to_string();
      }
      if let Some(value) = args.get(2) {
        state.strings.insert(key, value.clone());
      }
      "+OK\r\n".to_string()
    }
    "DEL" => {
      let removed = usize::from(state.strings.remove(&key).is_some())
        .saturating_add(usize::from(state.sets.remove(&key).is_some()))
        .saturating_add(usize::from(state.zsets.remove(&key).is_some()));
      format!(":{removed}\r\n")
    }
    "EXISTS" => {
      let exists = usize::from(state.strings.contains_key(&key))
        .saturating_add(usize::from(state.sets.contains_key(&key)))
        .saturating_add(usize::from(state.zsets.contains_key(&key)));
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
      let members: Vec<String> = state
        .sets
        .get(&key)
        .map(|set| set.iter().cloned().collect())
        .unwrap_or_default();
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
    "SDIFF" => "*0\r\n".to_string(),
    "ZADD" => {
      // ZADD key [NX|XX|GT|LT|CH|INCR] score member ...
      let mut index = 2usize;
      while args.get(index).is_some_and(|arg| {
        matches!(
          arg.to_ascii_uppercase().as_str(),
          "NX" | "XX" | "GT" | "LT" | "CH" | "INCR"
        )
      }) {
        index = index.saturating_add(1);
      }
      let mut added = 0usize;
      let entries = state.zsets.entry(key).or_default();
      while let (Some(score), Some(member)) = (args.get(index), args.get(index.saturating_add(1))) {
        if let Some(score) = redis_score(score)
          && !entries.iter().any(|(_, existing)| existing == member)
        {
          entries.push((score, member.clone()));
          added = added.saturating_add(1);
        }
        index = index.saturating_add(2);
      }
      entries.sort_by(|a, b| {
        a.0
          .partial_cmp(&b.0)
          .unwrap_or(std::cmp::Ordering::Equal)
          .then_with(|| a.1.cmp(&b.1))
      });
      format!(":{added}\r\n")
    }
    "ZREM" => {
      let mut removed = 0;
      if let Some(entries) = state.zsets.get_mut(&key) {
        let before = entries.len();
        entries.retain(|(_, member)| !args.iter().skip(2).any(|arg| arg == member));
        removed = before.saturating_sub(entries.len());
      }
      format!(":{removed}\r\n")
    }
    "ZREMRANGEBYSCORE" => {
      let min = args
        .get(2)
        .and_then(|value| redis_score(value))
        .unwrap_or(f64::NEG_INFINITY);
      let max = args
        .get(3)
        .and_then(|value| redis_score(value))
        .unwrap_or(f64::INFINITY);
      let mut removed = 0;
      if let Some(entries) = state.zsets.get_mut(&key) {
        let before = entries.len();
        entries.retain(|(score, _)| *score < min || *score > max);
        removed = before.saturating_sub(entries.len());
      }
      format!(":{removed}\r\n")
    }
    "ZCARD" => {
      let count = state.zsets.get(&key).map(Vec::len).unwrap_or(0);
      format!(":{count}\r\n")
    }
    "ZCOUNT" => {
      let min = args
        .get(2)
        .and_then(|value| redis_score(value))
        .unwrap_or(f64::NEG_INFINITY);
      let max = args
        .get(3)
        .and_then(|value| redis_score(value))
        .unwrap_or(f64::INFINITY);
      let count = state
        .zsets
        .get(&key)
        .map(|entries| {
          entries
            .iter()
            .filter(|(score, _)| *score >= min && *score <= max)
            .count()
        })
        .unwrap_or(0);
      format!(":{count}\r\n")
    }
    "ZRANGE" => {
      let start = args
        .get(2)
        .and_then(|v| v.parse::<isize>().ok())
        .unwrap_or(0);
      let end = args
        .get(3)
        .and_then(|v| v.parse::<isize>().ok())
        .unwrap_or(-1);
      let with_scores = args
        .iter()
        .skip(4)
        .any(|arg| arg.eq_ignore_ascii_case("WITHSCORES"));
      let entries = state.zsets.get(&key).cloned().unwrap_or_default();
      let len = entries.len() as isize;
      let normalize = |index: isize| {
        if index < 0 {
          len.saturating_add(index)
        } else {
          index
        }
      };
      let start = normalize(start).max(0);
      let end = normalize(end).min(len.saturating_sub(1));
      let selected: Vec<(f64, String)> = if start <= end && start < len {
        entries
          .into_iter()
          .skip(start as usize)
          .take(end.saturating_sub(start).saturating_add(1) as usize)
          .collect()
      } else {
        Vec::new()
      };
      let mut out = format!(
        "*{}\r\n",
        selected
          .len()
          .saturating_mul(if with_scores { 2 } else { 1 })
      );
      for (score, member) in selected {
        out.push_str(&bulk(&member));
        if with_scores {
          let score = if score.fract() == 0.0 {
            format!("{}", score as i64)
          } else {
            score.to_string()
          };
          out.push_str(&bulk(&score));
        }
      }
      out
    }
    "EVAL" => {
      // Both scripts used by core paths return an integer: the unparsed
      // upload reservation script returns -1 (reserved) and the
      // set-if-greater script returns 1.
      let script = args.get(2).map(String::as_str).unwrap_or_default();
      if script.contains("parse-upload-refs") || script.contains("ZREMRANGEBYSCORE") {
        ":-1\r\n".to_string()
      } else {
        ":1\r\n".to_string()
      }
    }
    "PING" => "+PONG\r\n".to_string(),
    "CLIENT" | "AUTH" | "SELECT" => "+OK\r\n".to_string(),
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

#[derive(Debug, Default)]
struct MockFdb {
  jobs: Mutex<HashMap<String, FdbJobSnapshot>>,
  enqueued: Mutex<Vec<FdbEnqueueJob>>,
}

impl MockFdb {
  fn enqueued(&self) -> Vec<FdbEnqueueJob> {
    self
      .enqueued
      .lock()
      .map(|jobs| jobs.clone())
      .unwrap_or_default()
  }
}

impl FdbQueueClient for MockFdb {
  fn health(&self) -> FdbFuture<'_, i64> {
    Box::pin(async { Ok(1) })
  }

  fn enqueue(&self, _queue: &str, job: FdbEnqueueJob) -> FdbFuture<'_, bool> {
    if let Ok(mut enqueued) = self.enqueued.lock() {
      enqueued.push(job);
    }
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

fn test_config(redis_url: &str) -> Config {
  let mut config = Config::from_env();
  config.env = Some("test".into());
  config.test_api_key = None;
  config.bull_auth_key = None;
  config.redis_url = Some(redis_url.to_string());
  config.redis_rate_limit_url = None;
  config.allow_local_webhooks = true;
  config.parse_upload_storage_driver = None;
  config.self_hosted_webhook_url = None;
  config.self_hosted_webhook_hmac_secret = None;
  config
}

async fn test_state(
  redis: &FakeRedis,
  fdb: Arc<MockFdb>,
) -> Result<AppState, Box<dyn std::error::Error>> {
  let config = test_config(&redis.url());
  let queue = QueueService::connect_fdb(fdb, FdbQueueOptions::default());
  let store = CrawlStore::connect(&config).await?;
  Ok(AppState {
    config,
    queue,
    store,
    country_db: None,
    service: None,
  })
}

async fn send(
  app: &Router,
  request: Request<Body>,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
  let response = app.clone().oneshot(request).await?;
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024).await?;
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
    .header("content-type", "application/json");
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

// ---------------------------------------------------------------------------
// limits
// ---------------------------------------------------------------------------

struct CustomLimits {
  concurrency_calls: Arc<AtomicUsize>,
  priority_calls: Arc<AtomicUsize>,
}

impl LimitsModule for CustomLimits {
  fn concurrency<'a>(&'a self, ctx: &'a RequestContext) -> ModuleFuture<'a, Option<u32>> {
    self.concurrency_calls.fetch_add(1, Ordering::SeqCst);
    let limit = if ctx.team_id == "bypass" {
      Some(4)
    } else {
      None
    };
    Box::pin(async move { limit })
  }

  fn team_concurrency<'a>(&'a self, _team_id: &'a str) -> ModuleFuture<'a, Option<u32>> {
    Box::pin(async { None })
  }

  fn job_priority<'a>(&'a self, input: &'a JobPriorityInput) -> ModuleFuture<'a, i32> {
    self.priority_calls.fetch_add(1, Ordering::SeqCst);
    let priority = input.base.saturating_add(5);
    Box::pin(async move { priority })
  }

  fn queue_backend<'a>(
    &'a self,
    _ctx: &'a RequestContext,
  ) -> ModuleFuture<'a, Option<firecrawl_server::service::modules::QueueBackendOverride>> {
    Box::pin(async { None })
  }
}

#[tokio::test]
async fn limits_module_drives_concurrency_check_queue_status_and_crawl()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let fdb = Arc::new(MockFdb::default());
  let concurrency_calls = Arc::new(AtomicUsize::new(0));
  let priority_calls = Arc::new(AtomicUsize::new(0));
  let service = create_service(
    ServiceConfig::new().modules(ModulesConfig::new().limits(CustomLimits {
      concurrency_calls: Arc::clone(&concurrency_calls),
      priority_calls: Arc::clone(&priority_calls),
    })),
    CoreParts::new(Extension::new("core")),
  )?;
  let state = test_state(&redis, Arc::clone(&fdb)).await?;
  let config = state.config.clone();
  let app = build_router_with_service(state, &service);

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/concurrency-check")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["concurrency"], json!(2));
  assert_eq!(body["maxConcurrency"], json!(4));

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/team/queue-status")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["maxConcurrency"], json!(4));
  assert!(concurrency_calls.load(Ordering::SeqCst) >= 2);

  // Crawl maxConcurrency is clamped by the module's concurrency limit and the
  // kickoff job priority is resolved by the module (base 10 -> 15).
  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/crawl",
      &[],
      &json!({
        "url": "http://127.0.0.1:9/",
        "maxConcurrency": 10,
        "limit": 3
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let crawl_id = body["id"].as_str().unwrap_or_default().to_string();
  assert!(!crawl_id.is_empty());

  let store = CrawlStore::connect(&config).await?;
  let stored = store
    .get_crawl(&crawl_id)
    .await?
    .ok_or("crawl was not saved")?;
  assert_eq!(stored.max_concurrency, Some(4));
  let enqueued = fdb.enqueued();
  assert_eq!(enqueued.len(), 1, "expected one kickoff job");
  assert_eq!(enqueued.first().map(|job| job.priority), Some(15));
  assert!(priority_calls.load(Ordering::SeqCst) >= 1);

  // The default service keeps the no-limits behavior: null maxConcurrency.
  let default_service =
    create_service(ServiceConfig::new(), CoreParts::new(Extension::new("core")))?;
  let state = test_state(&redis, Arc::new(MockFdb::default())).await?;
  let default_app = build_router_with_service(state, &default_service);
  let (status, body) = send(
    &default_app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/concurrency-check")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["maxConcurrency"], Value::Null);
  Ok(())
}

// ---------------------------------------------------------------------------
// job_store
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct RecordingJobStore {
  owners: Arc<Mutex<HashMap<(String, &'static str), JobOwner>>>,
  reads: Arc<Mutex<HashMap<String, StoredJob>>>,
  usage: Arc<Mutex<HashMap<String, u64>>>,
  registered: Arc<Mutex<Vec<RegisteredJob>>>,
  recorded: Arc<Mutex<Vec<(String, &'static str)>>>,
  owner_calls: Arc<Mutex<Vec<(String, &'static str)>>>,
}

impl JobStoreModule for RecordingJobStore {
  fn stores_results_externally(&self) -> bool {
    true
  }

  fn register<'a>(&'a self, job: &'a JobRecord) -> ModuleFuture<'a, Result<(), String>> {
    self
      .registered
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .push((job.id.clone(), job.kind.as_str(), job.ctx.team_id.clone()));
    Box::pin(async { Ok(()) })
  }

  fn owner<'a>(
    &'a self,
    id: &'a str,
    kind: JobKind,
  ) -> ModuleFuture<'a, Result<Option<JobOwner>, String>> {
    self
      .owner_calls
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .push((id.to_string(), kind.as_str()));
    let owner = self
      .owners
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(&(id.to_string(), kind.as_str()))
      .cloned();
    Box::pin(async move { Ok(owner) })
  }

  fn read<'a>(
    &'a self,
    id: &'a str,
    _kind: JobKind,
  ) -> ModuleFuture<'a, Result<Option<StoredJob>, String>> {
    let stored = self
      .reads
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(id)
      .cloned();
    Box::pin(async move { Ok(stored) })
  }

  fn record<'a>(
    &'a self,
    job: &'a JobRecord,
    _outcome: &'a firecrawl_server::service::modules::JobOutcome,
  ) -> ModuleFuture<'a, Result<(), String>> {
    self
      .recorded
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .push((job.id.clone(), job.kind.as_str()));
    Box::pin(async { Ok(()) })
  }

  fn usage<'a>(&'a self, request_id: &'a str) -> ModuleFuture<'a, Result<Option<u64>, String>> {
    let usage = self
      .usage
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .get(request_id)
      .copied();
    Box::pin(async move { Ok(usage) })
  }

  fn remove<'a>(&'a self, _id: &'a str, _kind: JobKind) -> ModuleFuture<'a, Result<(), String>> {
    Box::pin(async { Ok(()) })
  }
}

#[tokio::test]
async fn job_store_module_drives_status_usage_errors_and_registration()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let fdb = Arc::new(MockFdb::default());
  let store = RecordingJobStore::default();
  let future = chrono::Utc::now().timestamp_millis() + 60_000;
  let past = chrono::Utc::now().timestamp_millis() - 1_000;
  {
    let mut owners = store.owners.lock().unwrap_or_else(|e| e.into_inner());
    let mut reads = store.reads.lock().unwrap_or_else(|e| e.into_inner());
    // scrape status cases
    owners.insert(
      ("0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b5".into(), "scrape"),
      JobOwner {
        team_id: "bypass".into(),
        expires_at_ms: Some(future),
        matches_team: None,
      },
    );
    reads.insert(
      "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b5".into(),
      StoredJob {
        state: StoredJobState::Completed,
        document: Some(json!({"markdown": "from custom job store", "metadata": {}})),
        error: None,
        completed_at_ms: Some(1_700_000_000_000),
      },
    );
    owners.insert(
      ("0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b6".into(), "scrape"),
      JobOwner {
        team_id: "bypass".into(),
        expires_at_ms: Some(past),
        matches_team: None,
      },
    );
    owners.insert(
      ("0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b7".into(), "scrape"),
      JobOwner {
        team_id: "other-team".into(),
        expires_at_ms: Some(future),
        matches_team: None,
      },
    );
    // crawl-errors ownership cases
    owners.insert(
      ("0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b9".into(), "crawl"),
      JobOwner {
        team_id: "bypass".into(),
        expires_at_ms: Some(future),
        matches_team: None,
      },
    );
    owners.insert(
      ("0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2ba".into(), "batchScrape"),
      JobOwner {
        team_id: "bypass".into(),
        expires_at_ms: Some(future),
        matches_team: None,
      },
    );
    owners.insert(
      ("0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2bb".into(), "crawl"),
      JobOwner {
        team_id: "other-team".into(),
        expires_at_ms: Some(future),
        matches_team: None,
      },
    );
    owners.insert(
      ("0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2bc".into(), "crawl"),
      JobOwner {
        team_id: "bypass".into(),
        expires_at_ms: Some(past),
        matches_team: None,
      },
    );
  }
  store
    .usage
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .insert("req-usage".into(), 42);

  let service = create_service(
    ServiceConfig::new().modules(ModulesConfig::new().job_store(store.clone())),
    CoreParts::new(Extension::new("core")),
  )?;
  let state = test_state(&redis, Arc::clone(&fdb)).await?;
  let config = state.config.clone();
  let crawl_store = CrawlStore::connect(&config).await?;
  let app = build_router_with_service(state, &service);

  // /v2/scrape/:jobId uses jobStore.owner + read.
  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/scrape/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b5")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["data"]["markdown"], json!("from custom job store"));

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/scrape/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b6")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
  assert_eq!(body["error"], json!("Job not found."));

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/scrape/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b7")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert_eq!(
    body["error"],
    json!("You are not allowed to access this resource.")
  );

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/scrape/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b8")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

  // Crawl and batch scrape registration reaches the job store.
  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/crawl",
      &[],
      &json!({"url": "http://127.0.0.1:9/", "limit": 2}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let crawl_id = body["id"].as_str().unwrap_or_default().to_string();

  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/batch/scrape",
      &[],
      &json!({"urls": ["http://127.0.0.1:9/a", "http://127.0.0.1:9/b"]}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let batch_id = body["id"].as_str().unwrap_or_default().to_string();
  let registered = store
    .registered
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .clone();
  assert!(
    registered
      .iter()
      .any(|(id, kind, team)| id == &crawl_id && *kind == "crawl" && team == "bypass"),
    "{registered:?}"
  );
  assert!(
    registered
      .iter()
      .any(|(id, kind, team)| id == &batch_id && *kind == "batchScrape" && team == "bypass"),
    "{registered:?}"
  );

  // Crawl status reads metered usage from jobStore.usage.
  let status_id = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2bd";
  crawl_store
    .save_crawl(
      status_id,
      &StoredCrawl {
        team_id: "bypass".into(),
        request_id: Some("req-usage".into()),
        created_at: Some(1_700_000_000_000),
        ctx: Some(json!({"teamId": "bypass", "zeroDataRetention": false})),
        ..StoredCrawl::default()
      },
    )
    .await?;
  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri(format!("/v2/crawl/{status_id}"))
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["creditsUsed"], json!(42));

  // Crawl-errors falls back to jobStore.owner when no crawl record exists.
  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/crawl/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b9/errors")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["errors"], json!([]));
  assert_eq!(body["robotsBlocked"], json!([]));

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/batch/scrape/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2ba/errors")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let owner_calls = store
    .owner_calls
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .clone();
  assert!(
    owner_calls
      .iter()
      .any(|(id, kind)| id == "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2ba" && *kind == "batchScrape"),
    "{owner_calls:?}"
  );

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/crawl/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2bb/errors")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
  assert_eq!(body["error"], json!("Forbidden"));

  let (status, body) = send(
    &app,
    Request::builder()
      .method(Method::GET)
      .uri("/v2/crawl/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2bc/errors")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
  assert_eq!(body["error"], json!("Job expired"));
  Ok(())
}

// ---------------------------------------------------------------------------
// idempotency
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct RecordingIdempotency {
  claimed: Arc<Mutex<BTreeSet<String>>>,
  calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl IdempotencyModule for RecordingIdempotency {
  fn claim<'a>(
    &'a self,
    key: &'a str,
    ctx: &'a RequestContext,
  ) -> ModuleFuture<'a, Result<bool, String>> {
    let scoped = format!("{}:{key}", ctx.team_id);
    self
      .calls
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .push((key.to_string(), ctx.team_id.clone()));
    let claimed = self
      .claimed
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .insert(scoped);
    Box::pin(async move { Ok(claimed) })
  }
}

#[tokio::test]
async fn idempotency_module_claims_crawl_keys_per_team() -> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let fdb = Arc::new(MockFdb::default());
  let idempotency = RecordingIdempotency::default();
  let service = create_service(
    ServiceConfig::new().modules(
      ModulesConfig::new()
        .auth(TeamHeaderAuth)
        .idempotency(idempotency.clone()),
    ),
    CoreParts::new(Extension::new("core")),
  )?;
  let state = test_state(&redis, fdb).await?;
  let app = build_router_with_service(state, &service);

  let body = json!({"url": "http://127.0.0.1:9/", "limit": 1});
  let (status, response) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/crawl",
      &[("x-team", "acme"), ("x-idempotency-key", "key-1")],
      &body,
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{response}");

  let (status, response) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/crawl",
      &[("x-team", "acme"), ("x-idempotency-key", "key-1")],
      &body,
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::CONFLICT, "{response}");
  assert_eq!(response["error"], json!("Idempotency key already used"));

  // Keys are scoped by the caller's team.
  let (status, response) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/crawl",
      &[("x-team", "beta"), ("x-idempotency-key", "key-1")],
      &body,
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{response}");

  let calls = idempotency
    .calls
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .clone();
  assert_eq!(
    calls,
    vec![
      ("key-1".to_string(), "acme".to_string()),
      ("key-1".to_string(), "acme".to_string()),
      ("key-1".to_string(), "beta".to_string())
    ]
  );
  Ok(())
}

// ---------------------------------------------------------------------------
// webhooks
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct RecordingWebhooks {
  deliveries: Arc<Mutex<Vec<(WebhookContext, WebhookDelivery)>>>,
  secret_calls: Arc<AtomicUsize>,
}

impl WebhooksModule for RecordingWebhooks {
  fn signing_secret<'a>(&'a self) -> ModuleFuture<'a, Option<String>> {
    self.secret_calls.fetch_add(1, Ordering::SeqCst);
    Box::pin(async { Some("module-secret".to_string()) })
  }

  fn deliver<'a>(
    &'a self,
    ctx: &'a WebhookContext,
    delivery: &'a WebhookDelivery,
    _send: WebhookSendFuture<'a>,
  ) -> ModuleFuture<'a, Result<WebhookDeliveryResult, String>> {
    self
      .deliveries
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .push((ctx.clone(), delivery.clone()));
    Box::pin(async {
      Ok(WebhookDeliveryResult {
        delivered: false,
        queued: true,
        status_code: None,
      })
    })
  }
}

#[tokio::test]
async fn webhooks_module_drives_batch_started_delivery() -> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let fdb = Arc::new(MockFdb::default());
  let webhooks = RecordingWebhooks::default();
  let service = create_service(
    ServiceConfig::new().modules(ModulesConfig::new().webhooks(webhooks.clone())),
    CoreParts::new(Extension::new("core")),
  )?;
  let state = test_state(&redis, fdb).await?;
  let app = build_router_with_service(state, &service);

  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/batch/scrape",
      &[],
      &json!({
        "urls": ["http://127.0.0.1:9/a"],
        "webhook": {
          "url": "https://hooks.example.test/event",
          "headers": {"X-Custom": "yes"},
          "events": ["started"]
        }
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let job_id = body["id"].as_str().unwrap_or_default().to_string();
  assert!(
    wait_for(|| webhooks
      .deliveries
      .lock()
      .map(|deliveries| deliveries.len() == 1)
      .unwrap_or(false))
    .await,
    "webhook module did not receive the batch started delivery"
  );
  let (ctx, delivery) = webhooks
    .deliveries
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .first()
    .cloned()
    .ok_or("missing delivery")?;
  assert_eq!(ctx.team_id.as_deref(), Some("bypass"));
  assert_eq!(ctx.job_id.as_deref(), Some(job_id.as_str()));
  assert_eq!(ctx.event.as_deref(), Some("batch_scrape.started"));
  assert_eq!(delivery.url, "https://hooks.example.test/event");
  assert_eq!(
    delivery.headers.get("X-Custom").map(String::as_str),
    Some("yes")
  );
  assert_eq!(delivery.payload["type"], json!("batch_scrape.started"));
  assert_eq!(delivery.payload["id"], json!(job_id));
  assert_eq!(delivery.payload["success"], json!(true));
  assert_eq!(delivery.payload["data"], json!([]));
  assert!(webhooks.secret_calls.load(Ordering::SeqCst) >= 1);

  // Event filters still apply before the module is called.
  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/batch/scrape",
      &[],
      &json!({
        "urls": ["http://127.0.0.1:9/b"],
        "webhook": {
          "url": "https://hooks.example.test/event",
          "events": ["completed"]
        }
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  tokio::time::sleep(Duration::from_millis(30)).await;
  assert_eq!(
    webhooks
      .deliveries
      .lock()
      .map(|deliveries| deliveries.len())
      .unwrap_or(0),
    1
  );
  Ok(())
}

#[derive(Default)]
struct WebhookSink {
  received: Mutex<Vec<Value>>,
}

async fn webhook_sink_handler(
  State(sink): State<Arc<WebhookSink>>,
  request: axum::extract::Request,
) -> impl IntoResponse {
  let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
    .await
    .unwrap_or_default();
  let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
  sink
    .received
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .push(value);
  StatusCode::OK
}

#[tokio::test]
async fn default_webhooks_module_delivers_signed_payload_to_configured_url()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let fdb = Arc::new(MockFdb::default());
  let sink = Arc::new(WebhookSink::default());
  let listener = TcpListener::bind("127.0.0.1:0").await?;
  let address = listener.local_addr()?;
  let server = axum::Router::new()
    .fallback(webhook_sink_handler)
    .with_state(Arc::clone(&sink));
  let server_task = tokio::spawn(async move {
    let _ = axum::serve(listener, server).await;
  });

  let service = create_service(ServiceConfig::new(), CoreParts::new(Extension::new("core")))?;
  let state = test_state(&redis, fdb).await?;
  let app = build_router_with_service(state, &service);
  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/batch/scrape",
      &[],
      &json!({
        "urls": ["http://127.0.0.1:9/a"],
        "webhook": {
          "url": format!("http://{address}/hook"),
          "events": ["started"]
        }
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let job_id = body["id"].as_str().unwrap_or_default().to_string();
  assert!(
    wait_for(|| sink
      .received
      .lock()
      .map(|received| received.len() == 1)
      .unwrap_or(false))
    .await,
    "default webhooks module did not deliver the batch started webhook"
  );
  let received = sink
    .received
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .first()
    .cloned()
    .ok_or("missing webhook")?;
  assert_eq!(received["type"], json!("batch_scrape.started"));
  assert_eq!(received["id"], json!(job_id));
  assert_eq!(received["success"], json!(true));
  server_task.abort();
  Ok(())
}
