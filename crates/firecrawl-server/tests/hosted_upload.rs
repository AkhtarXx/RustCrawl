use axum::{
  body::{Body, to_bytes},
  extract::{Request as AxumRequest, State},
  http::{Request, StatusCode},
  response::{IntoResponse, Response},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_server::{
  AppState, ServerError, build_router,
  parse::{
    ParseUploadDriver, S3UploadConfig, S3UploadDriver, StoredUploadRef, UploadFuture, UploadTarget,
    install_parse_upload_driver,
  },
  serve,
};
use firecrawl_types::Config;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
  collections::{BTreeMap, HashMap, VecDeque},
  sync::{Arc, Mutex},
};
use tower::ServiceExt;

struct Driver(Arc<Mutex<Vec<String>>>);
impl ParseUploadDriver for Driver {
  fn prepare<'a>(
    &'a self,
    object: &'a StoredUploadRef,
    _type: Option<&'a str>,
    _expiry: i64,
  ) -> UploadFuture<'a, UploadTarget> {
    Box::pin(async move {
      self
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push("prepare".into());
      if object.object_path.ends_with("/failure.html") {
        return Err("fixture prepare failed".into());
      }
      Ok(UploadTarget {
        url: format!("https://storage.invalid/{}", object.upload_id),
        method: "POST".into(),
        headers: BTreeMap::new(),
        fields: Some(BTreeMap::from([("key".into(), object.object_path.clone())])),
      })
    })
  }
  fn read<'a>(&'a self, _object: &'a StoredUploadRef) -> UploadFuture<'a, Vec<u8>> {
    Box::pin(async move {
      let mut events = self.0.lock().unwrap_or_else(|e| e.into_inner());
      if events.last().is_some_and(|event| event == "delete") {
        return Err("gone".into());
      }
      events.push("read".into());
      Ok(b"<html><body><main><h1>Hosted Fixture Marker</h1></main></body></html>".to_vec())
    })
  }
  fn delete<'a>(&'a self, _object: &'a StoredUploadRef) -> UploadFuture<'a, ()> {
    Box::pin(async move {
      self
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push("delete".into());
      Ok(())
    })
  }
}

struct ReadOnlyDriver;
impl ParseUploadDriver for ReadOnlyDriver {
  fn prepare<'a>(
    &'a self,
    object: &'a StoredUploadRef,
    _type: Option<&'a str>,
    _expiry: i64,
  ) -> UploadFuture<'a, UploadTarget> {
    Box::pin(async move {
      Ok(UploadTarget {
        url: format!("https://storage.invalid/{}", object.upload_id),
        method: "PUT".into(),
        headers: BTreeMap::new(),
        fields: None,
      })
    })
  }
  fn read<'a>(&'a self, _object: &'a StoredUploadRef) -> UploadFuture<'a, Vec<u8>> {
    Box::pin(async { Err("not used".into()) })
  }
  fn delete<'a>(&'a self, _object: &'a StoredUploadRef) -> UploadFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

async fn post(
  app: axum::Router,
  path: &str,
  body: Value,
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
  let res = app
    .oneshot(
      Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))?,
    )
    .await?;
  let code = res.status().as_u16();
  Ok((
    code,
    serde_json::from_slice(&to_bytes(res.into_body(), 1_000_000).await?)?,
  ))
}

async fn put_bytes(
  app: axum::Router,
  path: &str,
  content_type: &str,
  body: &[u8],
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
  let res = app
    .oneshot(
      Request::put(path)
        .header("content-type", content_type)
        .body(Body::from(body.to_vec()))?,
    )
    .await?;
  let code = res.status().as_u16();
  let bytes = to_bytes(res.into_body(), 1_000_000).await?;
  let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
  Ok((code, value))
}

async fn test_app(driver_name: &str) -> Result<axum::Router, Box<dyn std::error::Error>> {
  let mut config = Config::from_env();
  config.parse_upload_storage_driver = Some(driver_name.to_string());
  build_test_app(config).await
}

async fn test_app_from_env() -> Result<axum::Router, Box<dyn std::error::Error>> {
  build_test_app(Config::from_env()).await
}

async fn build_test_app(config: Config) -> Result<axum::Router, Box<dyn std::error::Error>> {
  let queue = QueueService::connect(&config).await?;
  let store = CrawlStore::connect(&config).await?;
  Ok(build_router(AppState {
    config,
    queue,
    store,
    country_db: None,
    service: None,
  }))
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

#[allow(clippy::too_many_arguments)]
fn sign_upload_ref(
  secret: &str,
  driver: &str,
  upload_id: &str,
  team_id: &str,
  object_path: &str,
  filename: &str,
  content_type: Option<&str>,
  expires_at: i64,
  max_bytes: u64,
) -> Result<String, Box<dyn std::error::Error>> {
  let mut payload = serde_json::Map::new();
  payload.insert("v".into(), json!(1));
  payload.insert("driver".into(), json!(driver));
  payload.insert("uploadId".into(), json!(upload_id));
  payload.insert("teamId".into(), json!(team_id));
  payload.insert("objectPath".into(), json!(object_path));
  payload.insert("filename".into(), json!(filename));
  if let Some(content_type) = content_type {
    payload.insert("contentType".into(), json!(content_type));
  }
  payload.insert("expiresAt".into(), json!(expires_at));
  payload.insert("maxBytes".into(), json!(max_bytes));
  let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_string(&Value::Object(payload))?.as_bytes());
  let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())?;
  mac.update(encoded.as_bytes());
  let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
  Ok(format!("{encoded}.{signature}"))
}

fn env_secret() -> Result<String, Box<dyn std::error::Error>> {
  std::env::var("PARSE_UPLOAD_REF_SECRET")
    .ok()
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
    .ok_or_else(|| "PARSE_UPLOAD_REF_SECRET must be set for hosted upload tests".into())
}

#[derive(Default)]
struct MockS3State {
  objects: Mutex<HashMap<String, Vec<u8>>>,
  requests: Mutex<Vec<MockS3Request>>,
  failures: Mutex<VecDeque<MockS3Failure>>,
}

#[derive(Debug, Clone)]
struct MockS3Request {
  method: String,
  path: String,
  authorization: Option<String>,
  body: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct MockS3Failure {
  method: &'static str,
  status: u16,
}

fn push_failure(state: &MockS3State, method: &'static str, status: u16) {
  state
    .failures
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .push_back(MockS3Failure { method, status });
}

async fn mock_s3_handler(State(state): State<Arc<MockS3State>>, request: AxumRequest) -> Response {
  let method = request.method().as_str().to_string();
  let path = request.uri().path().to_string();
  let authorization = request
    .headers()
    .get("authorization")
    .and_then(|value| value.to_str().ok())
    .map(str::to_string);
  let body = to_bytes(request.into_body(), 1024 * 1024)
    .await
    .map(|bytes| bytes.to_vec())
    .unwrap_or_default();
  state
    .requests
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .push(MockS3Request {
      method: method.clone(),
      path: path.clone(),
      authorization,
      body: body.clone(),
    });
  let failure = {
    let mut failures = state
      .failures
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    match failures.front() {
      Some(front) if front.method == method => failures.pop_front(),
      _ => None,
    }
  };
  if let Some(failure) = failure {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    return (status, "mock S3 failure").into_response();
  }
  let key = path
    .strip_prefix("/test-bucket/")
    .map(str::to_string)
    .unwrap_or_else(|| path.trim_start_matches('/').to_string());
  match method.as_str() {
    "PUT" => {
      state
        .objects
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, body);
      StatusCode::OK.into_response()
    }
    "GET" => {
      let object = state
        .objects
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned();
      match object {
        Some(bytes) => (StatusCode::OK, bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
      }
    }
    "DELETE" => {
      state
        .objects
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key);
      StatusCode::NO_CONTENT.into_response()
    }
    _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
  }
}

async fn spawn_mock_s3()
-> Result<(String, Arc<MockS3State>, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
  let state = Arc::new(MockS3State::default());
  let app = axum::Router::new()
    .fallback(mock_s3_handler)
    .with_state(state.clone());
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
  let address = listener.local_addr()?;
  let handle = tokio::spawn(async move {
    let _ = axum::serve(listener, app).await;
  });
  Ok((format!("http://{address}"), state, handle))
}

fn mock_s3_config(endpoint: String) -> S3UploadConfig {
  S3UploadConfig {
    bucket: "test-bucket".to_string(),
    region: "auto".to_string(),
    endpoint: Some(endpoint),
    access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
    secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
    session_token: None,
    url_ttl_seconds: 600,
    request_timeout_ms: 2_000,
    max_attempts: 3,
    retry_base_delay_ms: 1,
    allow_insecure_http: false,
  }
}

/// The upload contracts share the process-wide Redis connection from
/// `middleware::main_redis`, which is bound to the Tokio runtime that first
/// uses it. One ignored test drives every scenario sequentially so they share
/// one runtime instead of racing across per-test runtimes.
#[tokio::test]
#[ignore = "requires an isolated Redis and a test PARSE_UPLOAD_REF_SECRET"]
async fn hosted_upload_prepares_serves_and_cleans_up() -> Result<(), Box<dyn std::error::Error>> {
  fixture_driver_flow().await?;
  s3_driver_flow().await?;
  local_refs_flow().await?;
  read_only_driver_flow().await?;
  s3_builtin_env_flow().await?;
  Ok(())
}

async fn fixture_driver_flow() -> Result<(), Box<dyn std::error::Error>> {
  let events = Arc::new(Mutex::new(Vec::new()));
  install_parse_upload_driver("fixture", Box::new(Driver(events.clone())))?;
  let mut config = Config::from_env();
  config.parse_upload_storage_driver = Some("fixture".into());
  let queue = QueueService::connect(&config).await?;
  let store = CrawlStore::connect(&config).await?;
  let app = build_router(AppState {
    config,
    queue,
    store,
    country_db: None,
    service: None,
  });
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"hosted.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  assert_eq!(
    response
      .pointer("/data/method")
      .unwrap_or(&serde_json::Value::Null),
    "POST"
  );
  assert!(
    response
      .pointer("/data/fields/key")
      .unwrap_or(&serde_json::Value::Null)
      .is_string()
  );
  let upload_ref = response
    .pointer("/data/uploadRef")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadRef")?;
  let body = json!({"uploadRef":upload_ref,"formats":["markdown"]});
  let (code, document) = post(app.clone(), "/v2/parse", body.clone()).await?;
  assert_eq!(code, 200, "{document}");
  assert!(
    document
      .pointer("/data/markdown")
      .unwrap_or(&serde_json::Value::Null)
      .as_str()
      .is_some_and(|text| text.contains("Hosted Fixture Marker"))
  );
  let (code, _) = post(app.clone(), "/v2/parse", body).await?;
  assert_eq!(code, 400);
  assert_eq!(
    *events.lock().unwrap_or_else(|e| e.into_inner()),
    ["prepare", "read", "delete"]
  );
  let (code, error) = post(
    app,
    "/v2/parse/upload-url",
    json!({
      "filename":"failure.html", "contentType":"text/html"
    }),
  )
  .await?;
  assert_eq!(code, 503, "{error}");
  assert_eq!(
    error.pointer("/code").unwrap_or(&serde_json::Value::Null),
    "PARSE_UPLOAD_STORAGE_UNAVAILABLE"
  );
  assert_eq!(
    *events.lock().unwrap_or_else(|e| e.into_inner()),
    ["prepare", "read", "delete", "prepare", "delete"]
  );
  Ok(())
}

async fn s3_driver_flow() -> Result<(), Box<dyn std::error::Error>> {
  let (endpoint, state, server) = spawn_mock_s3().await?;
  let driver = S3UploadDriver::new(mock_s3_config(endpoint.clone()))?;
  install_parse_upload_driver("s3-mock", Box::new(driver))?;
  let app = test_app("s3-mock").await?;
  let client = reqwest::Client::builder().no_proxy().build()?;

  // Staged upload via the presigned PUT URL returned by upload-url.
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"hosted.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  assert_eq!(
    response
      .pointer("/data/method")
      .unwrap_or(&serde_json::Value::Null),
    "PUT"
  );
  assert!(
    response
      .pointer("/data/fields")
      .unwrap_or(&serde_json::Value::Null)
      .is_null()
  );
  assert_eq!(
    response
      .pointer("/data/headers/Content-Type")
      .unwrap_or(&serde_json::Value::Null),
    "text/html"
  );
  let upload_url = response
    .pointer("/data/uploadUrl")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadUrl")?
    .to_string();
  assert!(
    upload_url.starts_with(&format!("{endpoint}/test-bucket/parse-uploads/bypass/")),
    "{upload_url}"
  );
  assert!(upload_url.contains("X-Amz-Signature="), "{upload_url}");
  let upload_ref = response
    .pointer("/data/uploadRef")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();

  // Parsing before any bytes were uploaded reports a missing object.
  let parse_body = json!({"uploadRef": upload_ref, "formats": ["markdown"]});
  let (code, missing) = post(app.clone(), "/v2/parse", parse_body.clone()).await?;
  assert_eq!(code, 400, "{missing}");
  assert!(
    missing
      .pointer("/error")
      .unwrap_or(&serde_json::Value::Null)
      .as_str()
      .is_some_and(|message| message.contains("not available")),
    "{missing}"
  );

  // The first two reads fail transiently (503/500); the driver retries.
  push_failure(&state, "GET", 503);
  push_failure(&state, "GET", 500);
  let put = client
    .put(&upload_url)
    .header("content-type", "text/html")
    .body("<html><body><main><h1>S3 Hosted Marker</h1></main></body></html>")
    .send()
    .await?;
  assert_eq!(put.status().as_u16(), 200);
  let (code, document) = post(app.clone(), "/v2/parse", parse_body.clone()).await?;
  assert_eq!(code, 200, "{document}");
  assert!(
    document
      .pointer("/data/markdown")
      .unwrap_or(&serde_json::Value::Null)
      .as_str()
      .is_some_and(|text| text.contains("S3 Hosted Marker")),
    "{document}"
  );

  // Cleanup deleted the object, so replaying the same uploadRef fails.
  let (code, replay) = post(app.clone(), "/v2/parse", parse_body).await?;
  assert_eq!(code, 400, "{replay}");
  assert!(
    state
      .objects
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .is_empty()
  );
  {
    let requests = state
      .requests
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(
      requests
        .iter()
        .filter(|request| request.method == "GET")
        .count(),
      5
    );
    assert_eq!(
      requests
        .iter()
        .filter(|request| request.method == "DELETE")
        .count(),
      1
    );
    assert!(
      requests
        .iter()
        .filter(|request| request.method == "GET" || request.method == "DELETE")
        .all(|request| request
          .authorization
          .as_deref()
          .is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256 Credential=")))
    );
    assert!(requests.iter().any(|request| {
      request.method == "PUT"
        && request.path.ends_with("/hosted.html")
        && String::from_utf8_lossy(&request.body).contains("S3 Hosted Marker")
    }));
  }

  // Direct upload through the API server uses the driver's receive handler.
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"direct.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  let upload_ref = response
    .pointer("/data/uploadRef")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();
  let upload_id = upload_id_from_ref(&upload_ref)?;
  let encoded_ref = url::form_urlencoded::byte_serialize(upload_ref.as_bytes()).collect::<String>();
  let (code, stored) = put_bytes(
    app.clone(),
    &format!("/v2/parse/upload/{upload_id}?uploadRef={encoded_ref}"),
    "text/html",
    b"<html><body><main><h1>S3 Direct Marker</h1></main></body></html>",
  )
  .await?;
  assert_eq!(code, 200, "{stored}");
  assert!(
    state
      .objects
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .contains_key(&format!("parse-uploads/bypass/{upload_id}/direct.html"))
  );
  let parse_body = json!({"uploadRef": upload_ref, "formats": ["markdown"]});
  let (code, document) = post(app.clone(), "/v2/parse", parse_body.clone()).await?;
  assert_eq!(code, 200, "{document}");
  assert!(
    document
      .pointer("/data/markdown")
      .unwrap_or(&serde_json::Value::Null)
      .as_str()
      .is_some_and(|text| text.contains("S3 Direct Marker")),
    "{document}"
  );
  let (code, _) = post(app.clone(), "/v2/parse", parse_body).await?;
  assert_eq!(code, 400);

  // Cleanup retries a transient DELETE failure and still removes the object.
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"retry.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  let upload_url = response
    .pointer("/data/uploadUrl")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadUrl")?
    .to_string();
  let upload_ref = response
    .pointer("/data/uploadRef")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();
  let put = client
    .put(&upload_url)
    .header("content-type", "text/html")
    .body("<html><body><main><h1>Delete Retry Marker</h1></main></body></html>")
    .send()
    .await?;
  assert_eq!(put.status().as_u16(), 200);
  push_failure(&state, "DELETE", 500);
  let (code, document) = post(
    app.clone(),
    "/v2/parse",
    json!({"uploadRef": upload_ref, "formats": ["markdown"]}),
  )
  .await?;
  assert_eq!(code, 200, "{document}");
  assert!(
    state
      .objects
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .is_empty()
  );
  assert_eq!(
    state
      .requests
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .iter()
      .filter(|request| request.method == "DELETE")
      .count(),
    4
  );
  server.abort();
  Ok(())
}

async fn local_refs_flow() -> Result<(), Box<dyn std::error::Error>> {
  let secret = env_secret()?;
  let app = test_app("local").await?;
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"expired.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  let upload_ref = response
    .pointer("/data/uploadRef")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();
  let upload_id = upload_id_from_ref(&upload_ref)?;
  let object_path = format!("parse-uploads/bypass/{upload_id}/expired.html");
  let now = chrono::Utc::now().timestamp_millis();
  let expired_ref = sign_upload_ref(
    &secret,
    "local",
    &upload_id,
    "bypass",
    &object_path,
    "expired.html",
    Some("text/html"),
    now.saturating_sub(1_000),
    50 * 1024 * 1024,
  )?;

  // Expired refs are refused by parse and by the direct upload route.
  let (code, error) = post(app.clone(), "/v2/parse", json!({"uploadRef": expired_ref})).await?;
  assert_eq!(code, 400, "{error}");
  assert_eq!(
    error.pointer("/error").unwrap_or(&serde_json::Value::Null),
    "uploadRef has expired."
  );
  let encoded_expired =
    url::form_urlencoded::byte_serialize(expired_ref.as_bytes()).collect::<String>();
  let (code, error) = put_bytes(
    app.clone(),
    &format!("/v2/parse/upload/{upload_id}?uploadRef={encoded_expired}"),
    "text/html",
    b"<p>late</p>",
  )
  .await?;
  assert_eq!(code, 400, "{error}");
  assert_eq!(
    error.pointer("/error").unwrap_or(&serde_json::Value::Null),
    "uploadRef has expired."
  );

  // A validly signed ref whose upload ID was never committed (or expired)
  // answers 404 on the direct upload route.
  let unknown_id = "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b4";
  let future = now.saturating_add(600_000);
  let unknown_path = format!("parse-uploads/bypass/{unknown_id}/unknown.html");
  let unknown_ref = sign_upload_ref(
    &secret,
    "local",
    unknown_id,
    "bypass",
    &unknown_path,
    "unknown.html",
    Some("text/html"),
    future,
    50 * 1024 * 1024,
  )?;
  let encoded_unknown =
    url::form_urlencoded::byte_serialize(unknown_ref.as_bytes()).collect::<String>();
  let (code, error) = put_bytes(
    app.clone(),
    &format!("/v2/parse/upload/{unknown_id}?uploadRef={encoded_unknown}"),
    "text/html",
    b"<p>x</p>",
  )
  .await?;
  assert_eq!(code, 404, "{error}");
  assert_eq!(
    error.pointer("/error").unwrap_or(&serde_json::Value::Null),
    "Upload URL not found or expired."
  );

  // Refs minted for another driver are refused.
  let other_driver_ref = sign_upload_ref(
    &secret,
    "other-driver",
    unknown_id,
    "bypass",
    &unknown_path,
    "unknown.html",
    Some("text/html"),
    future,
    50 * 1024 * 1024,
  )?;
  let encoded_other =
    url::form_urlencoded::byte_serialize(other_driver_ref.as_bytes()).collect::<String>();
  let (code, error) = put_bytes(
    app.clone(),
    &format!("/v2/parse/upload/{unknown_id}?uploadRef={encoded_other}"),
    "text/html",
    b"<p>x</p>",
  )
  .await?;
  assert_eq!(code, 400, "{error}");
  assert_eq!(
    error.pointer("/error").unwrap_or(&serde_json::Value::Null),
    "uploadRef does not match this upload URL."
  );
  let (code, error) = post(
    app.clone(),
    "/v2/parse",
    json!({"uploadRef": other_driver_ref}),
  )
  .await?;
  assert_eq!(code, 400, "{error}");
  assert_eq!(
    error.pointer("/error").unwrap_or(&serde_json::Value::Null),
    "uploadRef does not match configured upload storage."
  );

  // The original minted ref is still usable after the rejected attempts.
  let encoded_ref = url::form_urlencoded::byte_serialize(upload_ref.as_bytes()).collect::<String>();
  let (code, stored) = put_bytes(
    app.clone(),
    &format!("/v2/parse/upload/{upload_id}?uploadRef={encoded_ref}"),
    "text/html",
    b"<html><body><main><h1>Local Marker</h1></main></body></html>",
  )
  .await?;
  assert_eq!(code, 200, "{stored}");
  let (code, document) = post(
    app.clone(),
    "/v2/parse",
    json!({"uploadRef": upload_ref.clone(), "formats": ["markdown"]}),
  )
  .await?;
  assert_eq!(code, 200, "{document}");
  assert!(
    document
      .pointer("/data/markdown")
      .unwrap_or(&serde_json::Value::Null)
      .as_str()
      .is_some_and(|text| text.contains("Local Marker")),
    "{document}"
  );
  let (code, replay) = post(app.clone(), "/v2/parse", json!({"uploadRef": upload_ref})).await?;
  assert_eq!(code, 400, "{replay}");
  assert!(
    replay
      .pointer("/error")
      .unwrap_or(&serde_json::Value::Null)
      .as_str()
      .is_some_and(|message| message.contains("not available")),
    "{replay}"
  );
  Ok(())
}

async fn read_only_driver_flow() -> Result<(), Box<dyn std::error::Error>> {
  install_parse_upload_driver("read-only-fixture", Box::new(ReadOnlyDriver))?;
  let app = test_app("read-only-fixture").await?;
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"readonly.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  let upload_ref = response
    .pointer("/data/uploadRef")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();
  let upload_id = upload_id_from_ref(&upload_ref)?;
  let encoded_ref = url::form_urlencoded::byte_serialize(upload_ref.as_bytes()).collect::<String>();
  let (code, error) = put_bytes(
    app.clone(),
    &format!("/v2/parse/upload/{upload_id}?uploadRef={encoded_ref}"),
    "text/html",
    b"<p>x</p>",
  )
  .await?;
  assert_eq!(code, 404, "{error}");
  assert_eq!(
    error.pointer("/code").unwrap_or(&serde_json::Value::Null),
    "NOT_FOUND"
  );
  assert_eq!(
    error.pointer("/error").unwrap_or(&serde_json::Value::Null),
    "Local parse upload storage is disabled."
  );
  Ok(())
}

const S3_ENV_NAMES: [&str; 10] = [
  "PARSE_UPLOAD_S3_BUCKET",
  "PARSE_UPLOAD_S3_REGION",
  "PARSE_UPLOAD_S3_ENDPOINT",
  "PARSE_UPLOAD_S3_ACCESS_KEY_ID",
  "PARSE_UPLOAD_S3_SECRET_ACCESS_KEY",
  "PARSE_UPLOAD_S3_SESSION_TOKEN",
  "PARSE_UPLOAD_S3_URL_TTL_SECONDS",
  "PARSE_UPLOAD_S3_REQUEST_TIMEOUT_MS",
  "PARSE_UPLOAD_S3_MAX_ATTEMPTS",
  "PARSE_UPLOAD_S3_RETRY_BASE_DELAY_MS",
];

fn child_command(exe: &std::path::Path) -> std::process::Command {
  let mut command = std::process::Command::new(exe);
  command.args([
    "--exact",
    "s3_builtin_env_child",
    "--ignored",
    "--nocapture",
  ]);
  for name in S3_ENV_NAMES {
    command.env_remove(name);
  }
  command
    .env("UPLOAD_CONTRACTS_S3_CHILD", "1")
    .env("PARSE_UPLOAD_STORAGE_DRIVER", "s3");
  command
}

async fn s3_builtin_env_flow() -> Result<(), Box<dyn std::error::Error>> {
  let exe = std::env::current_exe()?;

  // Selecting s3 without its configuration rejects startup.
  let mut missing = child_command(&exe);
  missing.env("UPLOAD_CONTRACTS_S3_CHILD_MODE", "startup_missing");
  let output = tokio::task::spawn_blocking(move || missing.output()).await??;
  assert!(
    output.status.success(),
    "startup child failed: stdout={} stderr={}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert!(
    String::from_utf8_lossy(&output.stdout).contains("child startup rejection ok"),
    "stdout={}",
    String::from_utf8_lossy(&output.stdout)
  );

  // The built-in driver selected by PARSE_UPLOAD_STORAGE_DRIVER=s3 and
  // configured only through PARSE_UPLOAD_S3_* serves a staged upload.
  let (endpoint, state, server) = spawn_mock_s3().await?;
  let mut flow = child_command(&exe);
  flow
    .env("UPLOAD_CONTRACTS_S3_CHILD_MODE", "flow")
    .env("PARSE_UPLOAD_S3_BUCKET", "test-bucket")
    .env("PARSE_UPLOAD_S3_REGION", "auto")
    .env("PARSE_UPLOAD_S3_ENDPOINT", &endpoint)
    .env("PARSE_UPLOAD_S3_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE")
    .env(
      "PARSE_UPLOAD_S3_SECRET_ACCESS_KEY",
      "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    )
    .env("PARSE_UPLOAD_S3_MAX_ATTEMPTS", "2")
    .env("PARSE_UPLOAD_S3_RETRY_BASE_DELAY_MS", "1");
  let output = tokio::task::spawn_blocking(move || flow.output()).await??;
  assert!(
    output.status.success(),
    "flow child failed: stdout={} stderr={}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert!(
    String::from_utf8_lossy(&output.stdout).contains("child s3 flow ok"),
    "stdout={}",
    String::from_utf8_lossy(&output.stdout)
  );
  assert!(
    state
      .objects
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .is_empty()
  );
  let requests = state
    .requests
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  assert!(requests.iter().any(|request| request.method == "PUT"));
  assert!(
    requests
      .iter()
      .filter(|request| request.method == "GET" || request.method == "DELETE")
      .all(|request| request
        .authorization
        .as_deref()
        .is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256 Credential=")))
  );
  drop(requests);
  server.abort();
  Ok(())
}

#[tokio::test]
#[ignore = "internal child process for s3_builtin_env_flow"]
async fn s3_builtin_env_child() -> Result<(), Box<dyn std::error::Error>> {
  if std::env::var("UPLOAD_CONTRACTS_S3_CHILD").as_deref() != Ok("1") {
    return Ok(());
  }
  let mode = std::env::var("UPLOAD_CONTRACTS_S3_CHILD_MODE").unwrap_or_default();
  if mode == "startup_missing" {
    let result = serve(Config::from_env()).await;
    assert!(
      matches!(result, Err(ServerError::UploadStorage(_))),
      "{result:?}"
    );
    println!("child startup rejection ok");
    return Ok(());
  }
  let endpoint = std::env::var("PARSE_UPLOAD_S3_ENDPOINT")?;
  let app = test_app_from_env().await?;
  let client = reqwest::Client::builder().no_proxy().build()?;
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"builtin.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  let upload_url = response
    .pointer("/data/uploadUrl")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadUrl")?
    .to_string();
  assert!(
    upload_url.starts_with(&format!("{endpoint}/test-bucket/parse-uploads/bypass/")),
    "{upload_url}"
  );
  let upload_ref = response
    .pointer("/data/uploadRef")
    .unwrap_or(&serde_json::Value::Null)
    .as_str()
    .ok_or("missing uploadRef")?
    .to_string();
  let put = client
    .put(&upload_url)
    .header("content-type", "text/html")
    .body("<html><body><main><h1>Builtin S3 Env Marker</h1></main></body></html>")
    .send()
    .await?;
  assert_eq!(put.status().as_u16(), 200);
  let parse_body = json!({"uploadRef": upload_ref, "formats": ["markdown"]});
  let (code, document) = post(app.clone(), "/v2/parse", parse_body.clone()).await?;
  assert_eq!(code, 200, "{document}");
  assert!(
    document
      .pointer("/data/markdown")
      .unwrap_or(&serde_json::Value::Null)
      .as_str()
      .is_some_and(|text| text.contains("Builtin S3 Env Marker")),
    "{document}"
  );
  let (code, replay) = post(app.clone(), "/v2/parse", parse_body).await?;
  assert_eq!(code, 400, "{replay}");
  println!("child s3 flow ok");
  Ok(())
}

#[tokio::test]
async fn startup_rejects_unregistered_upload_storage_drivers() {
  for driver in ["unregistered-upload-driver", "gcs"] {
    let mut config = Config::from_env();
    config.parse_upload_storage_driver = Some(driver.to_string());
    let result = serve(config).await;
    assert!(
      matches!(result, Err(ServerError::UploadStorage(_))),
      "{driver}: {result:?}"
    );
  }
}
