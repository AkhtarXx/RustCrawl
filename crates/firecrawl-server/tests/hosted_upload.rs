use axum::{
  body::{Body, to_bytes},
  http::Request,
};
use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_server::{
  AppState, build_router,
  parse::{
    ParseUploadDriver, StoredUploadRef, UploadFuture, UploadTarget, install_parse_upload_driver,
  },
};
use firecrawl_types::Config;
use serde_json::{Value, json};
use std::{
  collections::BTreeMap,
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

#[tokio::test]
#[ignore = "requires an isolated Redis and a test PARSE_UPLOAD_REF_SECRET"]
async fn hosted_upload_prepares_serves_and_cleans_up() -> Result<(), Box<dyn std::error::Error>> {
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
  });
  let (code, response) = post(
    app.clone(),
    "/v2/parse/upload-url",
    json!({"filename":"hosted.html","contentType":"text/html"}),
  )
  .await?;
  assert_eq!(code, 200, "{response}");
  assert_eq!(response["data"]["method"], "POST");
  assert!(response["data"]["fields"]["key"].is_string());
  let upload_ref = response["data"]["uploadRef"]
    .as_str()
    .ok_or("missing uploadRef")?;
  let body = json!({"uploadRef":upload_ref,"formats":["markdown"]});
  let (code, document) = post(app.clone(), "/v2/parse", body.clone()).await?;
  assert_eq!(code, 200, "{document}");
  assert!(
    document["data"]["markdown"]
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
  assert_eq!(error["code"], "PARSE_UPLOAD_STORAGE_UNAVAILABLE");
  assert_eq!(
    *events.lock().unwrap_or_else(|e| e.into_inner()),
    ["prepare", "read", "delete", "prepare", "delete"]
  );
  Ok(())
}
