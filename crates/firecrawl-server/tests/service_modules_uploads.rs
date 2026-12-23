//! Public-entry test proving the `uploads` service module drives core parse
//! upload staging, direct PUT receipt, uploadRef reads and cleanup through the
//! real router, while the default `MemoryUploads` flow keeps working.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use firecrawl_queue::queue::{
  FdbClaimedJob, FdbEnqueueJob, FdbFuture, FdbJobOutcome, FdbJobSnapshot, FdbQueueClient,
  FdbQueueCounts, FdbQueueOptions, FdbSweepSummary,
};
use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_server::service::modules::{
  DirectUploadInput, DirectUploadResult, PrepareUploadInput, PrepareUploadResult, StoredUploadRef,
  UploadDriver, UploadTarget as ModuleUploadTarget, UploadsModule,
};
use firecrawl_server::service::{
  CoreParts, Extension, ModulesConfig, ServiceConfig, create_service,
};
use firecrawl_server::{AppState, build_router, build_router_with_service};
use firecrawl_types::Config;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

#[derive(Default)]
struct FakeRedisState {
  strings: HashMap<String, String>,
  sets: HashMap<String, BTreeSet<String>>,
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
      format!(":{}\r\n", set.len().saturating_sub(before))
    }
    "SREM" => {
      let set = state.sets.entry(key).or_default();
      let before = set.len();
      for member in args.iter().skip(2) {
        set.remove(member);
      }
      format!(":{}\r\n", before.saturating_sub(set.len()))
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
    "SCARD" => format!(
      ":{}\r\n",
      state.sets.get(&key).map(BTreeSet::len).unwrap_or(0)
    ),
    "EVAL" => ":-1\r\n".to_string(),
    "ZREM" | "ZREMRANGEBYSCORE" => ":1\r\n".to_string(),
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

fn test_config(redis_url: &str) -> Config {
  let mut config = Config::from_env();
  config.env = Some("test".into());
  config.test_api_key = None;
  config.bull_auth_key = None;
  config.redis_url = Some(redis_url.to_string());
  config.redis_rate_limit_url = None;
  config.allow_local_webhooks = true;
  config.parse_upload_storage_driver = None;
  config
}

async fn test_state(redis: &FakeRedis) -> Result<AppState, Box<dyn std::error::Error>> {
  let config = test_config(&redis.url());
  let queue = QueueService::connect_fdb(Arc::new(MockFdb), FdbQueueOptions::default());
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

fn json_request(method: Method, uri: &str, body: &Value) -> Request<Body> {
  Request::builder()
    .method(method)
    .uri(uri)
    .header("content-type", "application/json")
    .body(Body::from(serde_json::to_vec(body).unwrap_or_default()))
    .unwrap_or_else(|_| Request::new(Body::empty()))
}

#[derive(Default)]
struct CustomUploadState {
  records: Mutex<HashMap<String, (String, Vec<u8>)>>,
  events: Mutex<Vec<String>>,
}

#[derive(Clone)]
struct CustomUploadDriver {
  state: Arc<CustomUploadState>,
}

impl UploadDriver for CustomUploadDriver {
  fn name(&self) -> &str {
    "custom"
  }

  fn prepare_upload<'a>(
    &'a self,
    input: PrepareUploadInput,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PrepareUploadResult> + Send + 'a>> {
    Box::pin(async move {
      self
        .state
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push("prepare".into());
      let upload_id = input.upload_id.clone();
      let team_id = input.team_id.clone();
      let state = Arc::clone(&self.state);
      let commit = Box::new(move || {
        state
          .events
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .push("commit".into());
        state
          .records
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .insert(upload_id, (team_id, Vec::new()));
      });
      PrepareUploadResult::Ok {
        target: ModuleUploadTarget {
          upload_url: format!(
            "https://uploads.example.test/{}?ref={}",
            input.upload_id, input.upload_ref
          ),
          method: "PUT".to_string(),
          headers: BTreeMap::from([("X-Custom-Upload".to_string(), "1".to_string())]),
          fields: None,
        },
        commit: Some(commit),
      }
    })
  }

  fn supports_direct_upload(&self) -> bool {
    true
  }

  fn receive_upload<'a>(
    &'a self,
    input: DirectUploadInput,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = DirectUploadResult> + Send + 'a>> {
    Box::pin(async move {
      self
        .state
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push("receive".into());
      let mut records = self
        .state
        .records
        .lock()
        .unwrap_or_else(|error| error.into_inner());
      let Some((team_id, bytes)) = records.get_mut(&input.upload_id) else {
        return DirectUploadResult::Failed {
          status: 404,
          code: "NOT_FOUND".to_string(),
          error: "Upload URL not found or expired.".to_string(),
        };
      };
      if team_id.as_str() != input.team_id.as_str() {
        return DirectUploadResult::Failed {
          status: 404,
          code: "NOT_FOUND".to_string(),
          error: "Upload URL not found or expired.".to_string(),
        };
      }
      *bytes = input.body;
      DirectUploadResult::Ok
    })
  }

  fn read<'a>(
    &'a self,
    reference: StoredUploadRef,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, String>> + Send + 'a>> {
    Box::pin(async move {
      self
        .state
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push("read".into());
      let records = self
        .state
        .records
        .lock()
        .unwrap_or_else(|error| error.into_inner());
      let Some((team_id, bytes)) = records.get(&reference.upload_id) else {
        return Err("Uploaded file is not available. Upload the file before parsing.".to_string());
      };
      if team_id != &reference.team_id || bytes.is_empty() {
        return Err("Uploaded file is not available. Upload the file before parsing.".to_string());
      }
      Ok(bytes.clone())
    })
  }

  fn delete<'a>(
    &'a self,
    reference: StoredUploadRef,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
      self
        .state
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push("delete".into());
      self
        .state
        .records
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&reference.upload_id);
      Ok(())
    })
  }
}

#[derive(Clone)]
struct CustomUploads {
  driver: CustomUploadDriver,
}

impl UploadsModule for CustomUploads {
  fn driver(&self) -> Arc<dyn UploadDriver> {
    Arc::new(self.driver.clone())
  }
}

fn upload_id_from_ref(upload_ref: &str) -> Result<String, Box<dyn std::error::Error>> {
  let encoded = upload_ref
    .split('.')
    .next()
    .ok_or("missing uploadRef payload")?;
  let decoded = URL_SAFE_NO_PAD.decode(encoded.as_bytes())?;
  let payload: Value = serde_json::from_slice(&decoded)?;
  payload
    .get("uploadId")
    .and_then(Value::as_str)
    .map(str::to_string)
    .ok_or_else(|| "uploadRef payload has no uploadId".into())
}

#[tokio::test]
async fn uploads_module_drives_parse_upload_staging_reads_and_cleanup()
-> Result<(), Box<dyn std::error::Error>> {
  // The parse uploadRef HMAC secret is read from the environment, which this
  // crate cannot mutate in-process (`unsafe_code` is forbidden). Spawn the
  // child test with the secret set before startup, like the hosted upload
  // tests.
  let exe = std::env::current_exe()?;
  let output = tokio::task::spawn_blocking(move || {
    std::process::Command::new(exe)
      .args([
        "--exact",
        "uploads_module_child",
        "--ignored",
        "--nocapture",
      ])
      .env("UPLOADS_MODULE_CHILD", "1")
      .env("PARSE_UPLOAD_REF_SECRET", "service-modules-test-secret")
      .env_remove("PARSE_UPLOAD_PUBLIC_BASE_URL")
      .env_remove("PARSE_UPLOAD_STORAGE_DRIVER")
      .output()
  })
  .await??;
  assert!(
    output.status.success(),
    "uploads module child failed: stdout={} stderr={}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert!(
    String::from_utf8_lossy(&output.stdout).contains("uploads module child ok"),
    "stdout={}",
    String::from_utf8_lossy(&output.stdout)
  );
  Ok(())
}

#[tokio::test]
#[ignore = "internal child process for uploads_module_drives_parse_upload_staging_reads_and_cleanup"]
async fn uploads_module_child() -> Result<(), Box<dyn std::error::Error>> {
  if std::env::var("UPLOADS_MODULE_CHILD").as_deref() != Ok("1") {
    return Ok(());
  }
  let redis = FakeRedis::start().await?;
  let upload_state = Arc::new(CustomUploadState::default());
  let service = create_service(
    ServiceConfig::new().modules(ModulesConfig::new().uploads(CustomUploads {
      driver: CustomUploadDriver {
        state: Arc::clone(&upload_state),
      },
    })),
    CoreParts::new(Extension::new("core")),
  )?;
  let state = test_state(&redis).await?;
  let app = build_router_with_service(state, &service);

  // Stage via the custom module driver.
  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/parse/upload-url",
      &json!({"filename": "custom.html", "contentType": "text/html"}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert!(
    body["data"]["uploadUrl"]
      .as_str()
      .is_some_and(|url| url.starts_with("https://uploads.example.test/")),
    "{body}"
  );
  assert_eq!(body["data"]["headers"]["X-Custom-Upload"], json!("1"));
  let upload_ref = body["data"]["uploadRef"]
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();
  let upload_id = upload_id_from_ref(&upload_ref)?;

  // Direct PUT is routed to the custom driver's receive_upload.
  let encoded_ref = url::form_urlencoded::byte_serialize(upload_ref.as_bytes()).collect::<String>();
  let html = "<html><body><main><h1>Custom Upload Marker</h1></main></body></html>";
  let response = app
    .clone()
    .oneshot(
      Request::builder()
        .method(Method::PUT)
        .uri(format!(
          "/v2/parse/upload/{upload_id}?uploadRef={encoded_ref}"
        ))
        .header("content-type", "text/html")
        .body(Body::from(html))?,
    )
    .await?;
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  let stored_body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
  assert_eq!(status, StatusCode::OK, "{stored_body}");

  // Parsing the staged ref reads the bytes from the custom driver and
  // cleans up through its delete handler.
  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/parse",
      &json!({"uploadRef": upload_ref, "formats": ["markdown"]}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let markdown = body["data"]["markdown"].as_str().unwrap_or_default();
  assert!(markdown.contains("Custom Upload Marker"), "{markdown}");
  let events = upload_state
    .events
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .clone();
  assert_eq!(
    events,
    vec!["prepare", "commit", "receive", "read", "delete"]
  );

  // Replaying the deleted ref fails through the custom driver.
  let (status, body) = send(
    &app,
    json_request(
      Method::POST,
      "/v2/parse",
      &json!({"uploadRef": upload_ref, "formats": ["markdown"]}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

  // Default service keeps the local MemoryUploads flow working end to end.
  let state = test_state(&redis).await?;
  let default_app = build_router(state);
  let (status, body) = send(
    &default_app,
    json_request(
      Method::POST,
      "/v2/parse/upload-url",
      &json!({"filename": "local.html", "contentType": "text/html"}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let upload_url = body["data"]["uploadUrl"]
    .as_str()
    .ok_or("missing uploadUrl")?
    .to_string();
  assert!(upload_url.contains("/v2/parse/upload/"), "{upload_url}");
  let upload_ref = body["data"]["uploadRef"]
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();
  let upload_id = upload_id_from_ref(&upload_ref)?;
  let encoded_ref = url::form_urlencoded::byte_serialize(upload_ref.as_bytes()).collect::<String>();
  let response = default_app
    .clone()
    .oneshot(
      Request::builder()
        .method(Method::PUT)
        .uri(format!(
          "/v2/parse/upload/{upload_id}?uploadRef={encoded_ref}"
        ))
        .header("content-type", "text/html")
        .body(Body::from(
          "<html><body><main><h1>Default Local Marker</h1></main></body></html>",
        ))?,
    )
    .await?;
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
  let stored_body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
  assert_eq!(status, StatusCode::OK, "{stored_body}");
  let (status, body) = send(
    &default_app,
    json_request(
      Method::POST,
      "/v2/parse",
      &json!({"uploadRef": upload_ref, "formats": ["markdown"]}),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let markdown = body["data"]["markdown"].as_str().unwrap_or_default();
  assert!(markdown.contains("Default Local Marker"), "{markdown}");
  println!("uploads module child ok");
  Ok(())
}
