//! Public-entry tests proving `/v2/crawl`, `/v2/batch/scrape`, `/v2/map` and
//! `/v2/search` route their request bodies through the service request
//! registry: contributed fields are accepted and stripped before core strict
//! validation, cross-field rules apply implied defaults (honoring explicit
//! caller options), rule rejections and unknown fields answer 400, request
//! hooks/context fire, and `request.responding` transforms the response.

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use firecrawl_queue::queue::{
  FdbClaimedJob, FdbEnqueueJob, FdbFuture, FdbJobOutcome, FdbJobSnapshot, FdbQueueClient,
  FdbQueueCounts, FdbQueueOptions, FdbSweepSummary,
};
use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_scrape::EngineScrapeResult;
use firecrawl_search::SearchKind;
use firecrawl_server::service::search_providers::web_response;
use firecrawl_server::service::{
  Engine, EngineRequest, Extension, HookHandlers, HookPoint, RequestContributions, RequestKind,
  SearchProvider, ServiceConfig, core_parts, create_service,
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
}

struct FakeRedis {
  addr: SocketAddr,
}

impl FakeRedis {
  async fn start() -> std::io::Result<Self> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = Arc::new(Mutex::new(FakeRedisState::default()));
    tokio::spawn(async move {
      while let Ok((stream, _)) = listener.accept().await {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
          let _ = serve_redis_connection(stream, state).await;
        });
      }
    });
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
// Minimal FDB queue double.
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Service state, HTTP helpers.
// ---------------------------------------------------------------------------

async fn test_state(redis: &FakeRedis) -> Result<AppState, Box<dyn std::error::Error>> {
  let mut config = Config::from_env();
  config.env = Some("test".into());
  config.test_api_key = None;
  config.bull_auth_key = None;
  config.redis_url = Some(redis.url());
  config.redis_rate_limit_url = None;
  config.allow_local_webhooks = true;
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
  app: Router,
  request: Request<Body>,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
  let response = app.oneshot(request).await?;
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), 2_000_000).await?;
  let value = serde_json::from_slice(&bytes)
    .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
  Ok((status, value))
}

fn json_request(uri: &str, body: &Value) -> Request<Body> {
  Request::builder()
    .method(Method::POST)
    .uri(uri)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(serde_json::to_vec(body).unwrap_or_default()))
    .unwrap_or_else(|_| Request::new(Body::empty()))
}

/// Tiny local site serving robots.txt, a two-URL sitemap and a plain page.
async fn spawn_local_site()
-> Result<(String, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
  let listener = TcpListener::bind("127.0.0.1:0").await?;
  let addr = listener.local_addr()?;
  let base = format!("http://{addr}");
  let sitemap = format!(
    r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"><url><loc>{base}/a</loc></url><url><loc>{base}/b</loc></url></urlset>"#
  );
  let handle = tokio::spawn(async move {
    loop {
      let Ok((mut stream, _)) = listener.accept().await else {
        break;
      };
      let sitemap = sitemap.clone();
      tokio::spawn(async move {
        let mut buffer = vec![0u8; 8192];
        let Ok(read) = stream.read(&mut buffer).await else {
          return;
        };
        let request = String::from_utf8_lossy(buffer.get(..read).unwrap_or_default());
        let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
        let (content_type, body) = if path.starts_with("/robots.txt") {
          ("text/plain", "User-agent: *\nAllow: /\n".to_string())
        } else if path.starts_with("/sitemap.xml") {
          ("application/xml", sitemap)
        } else {
          (
            "text/html",
            "<html><body><h1>ok</h1></body></html>".to_string(),
          )
        };
        let response = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
      });
    }
  });
  Ok((base, handle))
}

// ---------------------------------------------------------------------------
// Tests.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn crawl_routes_through_request_registry_rules_and_context()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let (base, server) = spawn_local_site().await?;
  let accepted = Arc::new(Mutex::new(Vec::<Value>::new()));
  let accepted_sink = Arc::clone(&accepted);
  let hooks = HookHandlers::new().on_await(HookPoint::RequestAccepted, move |payload| {
    let sink = Arc::clone(&accepted_sink);
    async move {
      if let Ok(mut entries) = sink.lock() {
        entries.push(payload);
      }
      Ok(())
    }
  });
  let service = create_service(
    ServiceConfig::new().extension(
      Extension::new("ext")
        .request(
          RequestContributions::new()
            .field("crawl", "customCrawlFlag")
            .field("scrapeOptions", "customScrapeOption")
            .rule("crawl-rule", |body, kind| {
              if kind != RequestKind::Crawl {
                return Ok(());
              }
              if body.get("customCrawlFlag").and_then(Value::as_str) == Some("reject") {
                return Err("crawl rule rejected".to_string());
              }
              if let Some(map) = body.as_object_mut() {
                if map.get("customCrawlFlag").and_then(Value::as_bool) == Some(true) {
                  map.entry("limit".to_string()).or_insert(json!(3));
                }
                if map
                  .get("scrapeOptions")
                  .and_then(|options| options.get("customScrapeOption"))
                  .and_then(Value::as_str)
                  == Some("relax")
                  && let Some(Value::Object(options)) = map.get_mut("scrapeOptions")
                {
                  options.insert("onlyMainContent".to_string(), json!(false));
                }
              }
              Ok(())
            }),
        )
        .hooks(hooks),
    ),
    core_parts(),
  )?;
  let state = test_state(&redis).await?;
  let store = CrawlStore::connect(&state.config).await?;
  let app = build_router_with_service(state, &service);

  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/crawl",
      &json!({
        "url": format!("{base}/"),
        "customCrawlFlag": true,
        "scrapeOptions": { "customScrapeOption": "relax", "onlyMainContent": true }
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let id = body["id"].as_str().unwrap_or_default().to_string();
  let stored = store.get_crawl(&id).await?.ok_or("missing stored crawl")?;
  assert_eq!(
    stored.crawler_options.as_ref().and_then(|o| o.limit),
    Some(3)
  );
  assert!(!stored.scrape_options.only_main_content);

  // An explicit caller limit is not overridden by the rule default.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/crawl",
      &json!({
        "url": format!("{base}/"),
        "customCrawlFlag": true,
        "limit": 5
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let id = body["id"].as_str().unwrap_or_default().to_string();
  let stored = store.get_crawl(&id).await?.ok_or("missing stored crawl")?;
  assert_eq!(
    stored.crawler_options.as_ref().and_then(|o| o.limit),
    Some(5)
  );

  // A rule failure rejects the request with its message.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/crawl",
      &json!({ "url": format!("{base}/"), "customCrawlFlag": "reject" }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("crawl rule rejected"), "{body}");

  // Unknown fields still fail core strict validation.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/crawl",
      &json!({ "url": format!("{base}/"), "bogus": 1 }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("bogus"), "{body}");

  let entries = accepted.lock().map(|v| v.clone()).unwrap_or_default();
  assert!(
    entries.iter().any(|entry| entry["kind"] == "crawl"),
    "{entries:?}"
  );
  server.abort();
  Ok(())
}

#[tokio::test]
async fn batch_scrape_routes_through_request_registry_rules_and_context()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let service = create_service(
    ServiceConfig::new().extension(
      Extension::new("ext").request(
        RequestContributions::new()
          .field("batchScrape", "customBatchFlag")
          .field("scrapeOptions", "customBatchOption")
          .rule("batch-rule", |body, kind| {
            if kind != RequestKind::BatchScrape {
              return Ok(());
            }
            if body.get("customBatchFlag").and_then(Value::as_str) == Some("reject") {
              return Err("batch rule rejected".to_string());
            }
            if let Some(map) = body.as_object_mut()
              && map.get("customBatchFlag").and_then(Value::as_bool) == Some(true)
            {
              map.entry("maxConcurrency".to_string()).or_insert(json!(7));
            }
            Ok(())
          }),
      ),
    ),
    core_parts(),
  )?;
  let state = test_state(&redis).await?;
  let store = CrawlStore::connect(&state.config).await?;
  let app = build_router_with_service(state, &service);

  // The scrapeOptions bucket field is flattened next to batch fields.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/batch/scrape",
      &json!({
        "urls": ["https://example.test/a"],
        "customBatchFlag": true,
        "customBatchOption": "kept"
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let id = body["id"].as_str().unwrap_or_default().to_string();
  let stored = store.get_crawl(&id).await?.ok_or("missing stored batch")?;
  assert_eq!(stored.max_concurrency, Some(7));

  // Explicit maxConcurrency wins over the rule default.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/batch/scrape",
      &json!({
        "urls": ["https://example.test/a"],
        "customBatchFlag": true,
        "maxConcurrency": 2
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  let id = body["id"].as_str().unwrap_or_default().to_string();
  let stored = store.get_crawl(&id).await?.ok_or("missing stored batch")?;
  assert_eq!(stored.max_concurrency, Some(2));

  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/batch/scrape",
      &json!({
        "urls": ["https://example.test/a"],
        "customBatchFlag": "reject"
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("batch rule rejected"), "{body}");

  let (status, body) = send(
    app,
    json_request(
      "/v2/batch/scrape",
      &json!({ "urls": ["https://example.test/a"], "bogus": 1 }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("bogus"), "{body}");
  Ok(())
}

#[tokio::test]
async fn map_routes_through_request_registry_rules_and_responding_hooks()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let (base, server) = spawn_local_site().await?;
  let hooks =
    HookHandlers::new().transform(HookPoint::RequestResponding, |mut value, info| async move {
      if info.get("kind").and_then(Value::as_str) == Some("map") {
        value["hookMarker"] = json!(true);
      }
      Ok(Some(value))
    });
  let service = create_service(
    ServiceConfig::new().extension(
      Extension::new("ext")
        .request(
          RequestContributions::new()
            .field("map", "customMapFlag")
            .rule("map-rule", |body, kind| {
              if kind != RequestKind::Map {
                return Ok(());
              }
              if body.get("customMapFlag").and_then(Value::as_str) == Some("reject") {
                return Err("map rule rejected".to_string());
              }
              if let Some(map) = body.as_object_mut()
                && map.get("customMapFlag").and_then(Value::as_bool) == Some(true)
              {
                map.entry("limit".to_string()).or_insert(json!(1));
              }
              Ok(())
            }),
        )
        .hooks(hooks),
    ),
    core_parts(),
  )?;
  let state = test_state(&redis).await?;
  let app = build_router_with_service(state, &service);

  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/map",
      &json!({ "url": format!("{base}/"), "customMapFlag": true }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["links"].as_array().map(Vec::len), Some(1), "{body}");
  assert_eq!(body["hookMarker"], json!(true), "{body}");

  // Explicit limit wins over the rule default.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/map",
      &json!({
        "url": format!("{base}/"),
        "customMapFlag": true,
        "limit": 2
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["links"].as_array().map(Vec::len), Some(2), "{body}");

  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/map",
      &json!({ "url": format!("{base}/"), "customMapFlag": "reject" }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("map rule rejected"), "{body}");

  let (status, body) = send(
    app,
    json_request("/v2/map", &json!({ "url": format!("{base}/"), "bogus": 1 })),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("bogus"), "{body}");
  server.abort();
  Ok(())
}

#[tokio::test]
async fn search_routes_through_request_registry_rules_and_responding_hooks()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let accepted = Arc::new(Mutex::new(Vec::<Value>::new()));
  let accepted_sink = Arc::clone(&accepted);
  let captured_limits = Arc::new(Mutex::new(Vec::<u32>::new()));
  let captured_sink = Arc::clone(&captured_limits);
  let provider = SearchProvider::new(
    "test-provider",
    100,
    vec![SearchKind::Web],
    move |_source, query| {
      let captured = Arc::clone(&captured_sink);
      let limit = query.num_results;
      async move {
        if let Ok(mut limits) = captured.lock() {
          limits.push(limit);
        }
        Some(web_response("https://result.test/", "Result"))
      }
    },
  );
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
    .transform(HookPoint::RequestResponding, |mut value, info| async move {
      if info.get("kind").and_then(Value::as_str) == Some("search") {
        value["searchMarker"] = json!(true);
      }
      Ok(Some(value))
    });
  let service = create_service(
    ServiceConfig::new().extension(
      Extension::new("ext")
        .request(
          RequestContributions::new()
            .field("search", "customSearchFlag")
            .rule("search-rule", |body, kind| {
              if kind != RequestKind::Search {
                return Ok(());
              }
              if body.get("customSearchFlag").and_then(Value::as_str) == Some("reject") {
                return Err("search rule rejected".to_string());
              }
              if let Some(map) = body.as_object_mut()
                && map.get("customSearchFlag").and_then(Value::as_bool) == Some(true)
              {
                map.entry("limit".to_string()).or_insert(json!(2));
              }
              Ok(())
            }),
        )
        .search_provider(provider)
        .hooks(hooks),
    ),
    core_parts(),
  )?;
  let state = test_state(&redis).await?;
  let app = build_router_with_service(state, &service);

  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/search",
      &json!({ "query": "rust", "customSearchFlag": true }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["success"], json!(true), "{body}");
  assert_eq!(body["searchMarker"], json!(true), "{body}");
  // The search query planner buffers `limit * 2` results for the provider.
  assert_eq!(
    captured_limits
      .lock()
      .map(|limits| limits.last().copied())
      .unwrap_or(None),
    Some(4)
  );

  // Explicit limit wins over the rule default.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/search",
      &json!({ "query": "rust", "customSearchFlag": true, "limit": 5 }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(
    captured_limits
      .lock()
      .map(|limits| limits.last().copied())
      .unwrap_or(None),
    Some(10)
  );

  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/search",
      &json!({ "query": "rust", "customSearchFlag": "reject" }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("search rule rejected"), "{body}");

  let (status, body) = send(
    app,
    json_request("/v2/search", &json!({ "query": "rust", "bogus": 1 })),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert!(body.to_string().contains("bogus"), "{body}");

  let entries = accepted.lock().map(|v| v.clone()).unwrap_or_default();
  assert!(
    entries.iter().any(|entry| entry["kind"] == "search"),
    "{entries:?}"
  );
  Ok(())
}

#[tokio::test]
async fn validation_replay_regressions_match_original_public_responses()
-> Result<(), Box<dyn std::error::Error>> {
  let redis = FakeRedis::start().await?;
  let engine_urls = Arc::new(Mutex::new(Vec::<String>::new()));
  let seen_urls = Arc::clone(&engine_urls);
  let engine_calls = Arc::new(AtomicUsize::new(0));
  let calls = Arc::clone(&engine_calls);
  let engine = Engine::new(
    "recording-test",
    1000,
    || true,
    move |request: EngineRequest| {
      let seen = Arc::clone(&seen_urls);
      let calls = Arc::clone(&calls);
      async move {
        calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut urls) = seen.lock() {
          urls.push(request.url.clone());
        }
        Ok(EngineScrapeResult {
          url: request.url,
          html: "<html><body><main><h1>ok</h1><p>enough readable text for scrape</p></main></body></html>".to_string(),
          status_code: 200,
          ..EngineScrapeResult::default()
        })
      }
    },
  );
  let service = create_service(
    ServiceConfig::new().extension(Extension::new("ext").engine(engine)),
    core_parts(),
  )?;
  let state = test_state(&redis).await?;
  let app = build_router_with_service(state, &service);

  // Scheme-less host:port/path is normalized to http:// and scraped.
  let (status, body) = send(
    app.clone(),
    json_request("/v2/scrape", &json!({ "url": "example.test:8080/a" })),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["success"], json!(true), "{body}");
  assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
  assert!(
    engine_urls
      .lock()
      .map(|urls| urls.iter().any(|url| url == "http://example.test:8080/a"))
      .unwrap_or(false),
    "engine should receive the normalized URL"
  );

  // Invalid URL / unsupported protocol / bad webhook URL render the generic
  // validationErrorHandler envelope.
  for (uri, payload) in [
    ("/v2/scrape", json!({ "url": "not a url" })),
    ("/v2/scrape", json!({ "url": "ftp://example.com/x" })),
    (
      "/v2/crawl",
      json!({ "url": "https://example.test/a", "webhook": "nope" }),
    ),
  ] {
    let (status, body) = send(app.clone(), json_request(uri, &payload)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    assert_eq!(body["success"], json!(false), "{uri}: {body}");
    assert_eq!(body["code"], json!("BAD_REQUEST"), "{uri}: {body}");
    assert_eq!(body["error"], json!("Bad Request"), "{uri}: {body}");
    assert_eq!(
      body["details"][0]["code"],
      json!("invalid_format"),
      "{uri}: {body}"
    );
  }

  // `/v2/search` parse errors use the route's no-code envelope.
  for payload in [json!({ "query": "x", "limitt": 1 }), json!({})] {
    let (status, body) = send(app.clone(), json_request("/v2/search", &payload)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["success"], json!(false), "{body}");
    assert!(body.get("code").is_none(), "{body}");
    assert_eq!(body["error"], json!("Invalid request body"), "{body}");
    assert!(
      body["details"]
        .as_array()
        .is_some_and(|issues| !issues.is_empty()),
      "{body}"
    );
  }

  // `ignoreInvalidURLs: true` partitions invalid URLs and completes the valid
  // ones; an explicit `false` validates upfront and rejects the batch.
  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/batch/scrape",
      &json!({
        "urls": ["https://example.test/a", "nope nope"],
        "ignoreInvalidURLs": true
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(body["success"], json!(true), "{body}");
  assert!(body["id"].as_str().is_some(), "{body}");
  assert_eq!(body["invalidURLs"], json!(["nope nope"]), "{body}");

  let (status, body) = send(
    app.clone(),
    json_request(
      "/v2/batch/scrape",
      &json!({
        "urls": ["https://example.test/a", "nope nope"],
        "ignoreInvalidURLs": false
      }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert_eq!(body["code"], json!("BAD_REQUEST"), "{body}");
  assert_eq!(body["error"], json!("Bad Request"), "{body}");

  let (status, body) = send(
    app,
    json_request(
      "/v2/batch/scrape",
      &json!({ "urls": ["nope nope"], "ignoreInvalidURLs": true }),
    ),
  )
  .await?;
  assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  assert_eq!(body["success"], json!(false), "{body}");
  assert!(body.get("code").is_none(), "{body}");
  assert_eq!(body["error"], json!("No valid URLs provided"), "{body}");

  Ok(())
}
