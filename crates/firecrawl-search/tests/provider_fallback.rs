use firecrawl_search::{
  SearchKind, SearchQuery, SearchRequest, SearchResponse, WebSearchResult,
  providers::{self, ProviderFuture, SearchProvider},
  search,
};
use firecrawl_types::Config;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Provider {
  name: &'static str,
  priority: i32,
  enabled: bool,
  delay_ms: Option<u64>,
  succeed: bool,
  calls: Arc<Mutex<Vec<&'static str>>>,
  timeouts: Arc<Mutex<Vec<u64>>>,
}

impl SearchProvider for Provider {
  fn name(&self) -> &str {
    self.name
  }
  fn priority(&self) -> i32 {
    self.priority
  }
  fn enabled(&self, source: SearchKind) -> bool {
    self.enabled && matches!(source, SearchKind::Web)
  }
  fn search(&self, _source: SearchKind, query: SearchQuery) -> ProviderFuture<'_> {
    Box::pin(async move {
      self
        .calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(self.name);
      self
        .timeouts
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(query.timeout);
      if let Some(delay) = self.delay_ms {
        tokio::time::sleep(Duration::from_millis(delay)).await;
      }
      self.succeed.then(|| {
        SearchResponse::with_web(vec![WebSearchResult::new(
          format!("https://{}.example/result", self.name),
          self.name.to_string(),
          "Description".to_string(),
        )])
      })
    })
  }
}

#[tokio::test]
async fn execute_registered_providers_with_deterministic_fallback()
-> Result<(), Box<dyn std::error::Error>> {
  let calls = Arc::new(Mutex::new(Vec::new()));
  let timeouts = Arc::new(Mutex::new(Vec::new()));
  let provider = |name, priority, enabled, delay_ms, succeed| -> Box<dyn SearchProvider> {
    Box::new(Provider {
      name,
      priority,
      enabled,
      delay_ms,
      succeed,
      calls: Arc::clone(&calls),
      timeouts: Arc::clone(&timeouts),
    })
  };
  providers::install(vec![
    provider("disabled", 500, false, None, true),
    provider("slow", 400, true, Some(60), false),
    provider("empty", 300, true, None, false),
    provider("second", 200, true, None, true),
  ])?;
  let mut config = Config::from_env();
  config.searxng_endpoint = None;

  // Slow first provider returns null after its delay; the empty provider
  // also declines; the second provider succeeds.
  let request: SearchRequest =
    serde_json::from_str(r#"{"query":"slow","timeout":1000,"limit":2}"#)?;
  let result = search(&config, &request).await?;
  let web = result.web.ok_or("expected web group")?;
  assert_eq!(web.first().map(|row| row.title.as_str()), Some("second"));
  assert_eq!(
    *calls.lock().unwrap_or_else(|error| error.into_inner()),
    ["slow", "empty", "second"]
  );

  // A provider that outlives the request budget is cancelled at the
  // deadline and no later provider runs with an exhausted budget.
  calls
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .clear();
  timeouts
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .clear();
  let request: SearchRequest = serde_json::from_str(r#"{"query":"hang","timeout":60,"limit":2}"#)?;
  // Make the slow provider hang for this request by using a long delay: the
  // shared provider sleeps 60ms, so use a 10ms budget to force cancellation.
  let request = SearchRequest {
    timeout: 10,
    ..request
  };
  let started = Instant::now();
  let result = search(&config, &request).await?;
  assert!(result.web.unwrap_or_default().is_empty());
  assert!(
    started.elapsed() < Duration::from_millis(400),
    "elapsed: {:?}",
    started.elapsed()
  );
  assert_eq!(
    *calls.lock().unwrap_or_else(|error| error.into_inner()),
    ["slow"]
  );
  assert!(
    timeouts
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .iter()
      .all(|timeout| *timeout > 0)
  );
  Ok(())
}
