use firecrawl_search::{
  SearchKind, SearchQuery, SearchRequest, SearchResponse, WebSearchResult,
  providers::{self, ProviderFuture, SearchProvider},
  search,
};
use firecrawl_types::Config;
use std::sync::{Arc, Mutex};

struct Provider {
  name: &'static str,
  priority: i32,
  enabled: bool,
  url: &'static str,
  calls: Arc<Mutex<Vec<&'static str>>>,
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
      assert_eq!(query.query, "fixture site:allowed.example");
      self
        .calls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(self.name);
      Some(SearchResponse::with_web(vec![WebSearchResult::new(
        self.url.into(),
        self.name.into(),
        "Description".into(),
      )]))
    })
  }
}

#[tokio::test]
async fn registration_priority_and_fallback_use_the_normal_search_path()
-> Result<(), Box<dyn std::error::Error>> {
  let calls = Arc::new(Mutex::new(Vec::new()));
  let provider = |name, priority, enabled, url| -> Box<dyn SearchProvider> {
    Box::new(Provider {
      name,
      priority,
      enabled,
      url,
      calls: calls.clone(),
    })
  };
  assert!(
    providers::install(vec![provider(
      "duckduckgo",
      100,
      true,
      "https://allowed.example/"
    ),])
    .is_err()
  );
  providers::install(vec![
    provider("winner", 300, true, "https://allowed.example/winner"),
    provider("disabled", 500, false, "https://allowed.example/disabled"),
    provider("blocked", 400, true, "https://excluded.example/"),
    provider("after-tie", 300, true, "https://allowed.example/later"),
  ])?;
  let request: SearchRequest =
    serde_json::from_str(r#"{"query":"fixture","includeDomains":["allowed.example"],"limit":2}"#)?;
  let result = search(&Config::from_env(), &request).await?;
  let web = result.web.ok_or("expected web group")?;
  assert_eq!(web.first().map(|row| row.title.as_str()), Some("winner"));
  assert_eq!(
    *calls.lock().unwrap_or_else(|e| e.into_inner()),
    ["blocked", "winner"]
  );

  // Registry selection APIs: registration order, enabled/priority selection
  // for one source, and disabled fallback.
  assert_eq!(
    providers::all()
      .iter()
      .map(|provider| provider.name())
      .collect::<Vec<_>>(),
    vec!["winner", "disabled", "blocked", "after-tie"]
  );
  assert_eq!(
    providers::enabled(SearchKind::Web)
      .iter()
      .map(|provider| provider.name())
      .collect::<Vec<_>>(),
    vec!["blocked", "winner", "after-tie"]
  );
  assert!(providers::enabled(SearchKind::Images).is_empty());
  assert_eq!(
    providers::get("winner").map(|provider| provider.name()),
    Some("winner")
  );
  assert_eq!(
    providers::get("disabled").map(|provider| provider.name()),
    Some("disabled")
  );
  assert!(providers::get("missing").is_none());
  Ok(())
}
