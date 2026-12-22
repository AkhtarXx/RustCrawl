use firecrawl_search::{SearchRequest, SearchSource, plan, search};
use firecrawl_types::Config;
use serde_json::json;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn rewrite(
  mut plan: plan::SearchPlan,
  request: &SearchRequest,
) -> Pin<Box<dyn Future<Output = Option<plan::SearchPlan>> + Send + '_>> {
  Box::pin(async move {
    tokio::task::yield_now().await;
    match request.query.as_str() {
      "rewrite-sources" => {
        assert_eq!(
          request.include_domains.as_deref(),
          Some(&["example.org".to_string()][..])
        );
        assert!(matches!(
          request.sources.first(),
          Some(SearchSource::Web { lang: Some(lang), .. }) if lang == "de"
        ));
        plan.query = "planned-sources".into();
        plan.limit = 2;
        plan.sources = vec![plan::Source::News, plan::Source::Web];
        Some(plan)
      }
      "rewrite-same" => {
        plan.query = "planned-same".into();
        plan.limit = 1;
        Some(plan)
      }
      "invalid-plan" => {
        plan.query = " ".into();
        Some(plan)
      }
      _ => None,
    }
  })
}

#[tokio::test]
async fn async_plan_rewrites_query_limit_and_sources_through_search()
-> Result<(), Box<dyn std::error::Error>> {
  assert!(plan::install_async(rewrite).is_ok());
  let listener = TcpListener::bind("127.0.0.1:0").await?;
  let endpoint = format!("http://{}", listener.local_addr()?);
  let requests = Arc::new(Mutex::new(Vec::new()));
  let seen = Arc::clone(&requests);
  let server = tokio::spawn(async move {
    while let Ok((mut stream, _)) = listener.accept().await {
      let mut buffer = Vec::new();
      let mut chunk = [0_u8; 4096];
      loop {
        let read = stream.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
          break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
          break;
        }
      }
      let request = String::from_utf8_lossy(&buffer).to_string();
      let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
      let url = url::Url::parse(&format!("http://localhost{path}"))?;
      let params: std::collections::HashMap<String, String> = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
      seen
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(params.clone());
      let body = if params.get("categories").map(String::as_str) == Some("news") {
        json!({"results": [{"url": "https://news.example.org/1", "title": "News", "content": "Summary", "category": "news"}]}).to_string()
      } else {
        json!({"results": [
          {"url": "https://example.org/1", "title": "One", "content": "Text"},
          {"url": "https://example.org/2", "title": "Two", "content": "Text"},
          {"url": "https://example.org/3", "title": "Three", "content": "Text"}
        ]})
        .to_string()
      };
      let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      );
      let _ = stream.write_all(reply.as_bytes()).await;
    }
    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
  });
  let mut config = Config::from_env();
  config.searxng_endpoint = Some(endpoint);
  config.searxng_engines = None;
  config.searxng_categories = None;

  let request: SearchRequest = serde_json::from_value(json!({
    "query": "rewrite-sources",
    "limit": 5,
    "sources": [
      {"type": "web", "tbs": "qdr:w", "filter": "strict", "lang": "de", "country": "gb", "location": "Berlin"},
      {"type": "news"}
    ],
    "includeDomains": ["example.org"],
    "timeout": 3000
  }))?;
  let response = search(&config, &request).await?;
  let web = response.web.unwrap_or_default();
  assert_eq!(web.len(), 2);
  let news = response.news.unwrap_or_default();
  assert_eq!(news.len(), 1);
  {
    let requests = requests.lock().unwrap_or_else(|error| error.into_inner());
    let web_request = requests
      .iter()
      .find(|params| {
        params.get("categories").map(String::as_str) == Some("")
          && params.get("pageno").map(String::as_str) == Some("1")
      })
      .ok_or("web request")?;
    let q = web_request.get("q").ok_or("q")?;
    assert!(q.contains("planned-sources"), "{q}");
    assert!(q.contains("site:example.org"), "{q}");
    assert_eq!(
      web_request.get("max_results").map(String::as_str),
      Some("4")
    );
    let news_request = requests
      .iter()
      .find(|params| {
        params.get("categories").map(String::as_str) == Some("news")
          && params.get("pageno").map(String::as_str) == Some("1")
      })
      .ok_or("news request")?;
    assert!(
      news_request
        .get("q")
        .is_some_and(|q| q.contains("planned-sources")),
      "{news_request:?}"
    );
  }
  requests
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .clear();

  // Unchanged sources keep their request options and only query/limit change.
  let request: SearchRequest = serde_json::from_value(json!({
    "query": "rewrite-same",
    "limit": 5,
    "sources": [{"type": "web", "lang": "fr"}],
    "timeout": 3000
  }))?;
  let response = search(&config, &request).await?;
  assert_eq!(response.web.map(|rows| rows.len()), Some(1));
  {
    let requests = requests.lock().unwrap_or_else(|error| error.into_inner());
    assert_eq!(requests.len(), 1);
    let params = &requests[0];
    assert!(params.get("q").is_some_and(|q| q.contains("planned-same")));
    assert_eq!(params.get("max_results").map(String::as_str), Some("2"));
    assert_eq!(params.get("categories").map(String::as_str), Some(""));
  }
  requests
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .clear();

  // An invalid plan is ignored and the validated request is used unchanged.
  let request: SearchRequest = serde_json::from_value(json!({
    "query": "invalid-plan",
    "limit": 2,
    "sources": ["web"],
    "timeout": 3000
  }))?;
  let response = search(&config, &request).await?;
  assert_eq!(response.web.map(|rows| rows.len()), Some(2));
  {
    let requests = requests.lock().unwrap_or_else(|error| error.into_inner());
    let params = requests
      .iter()
      .find(|params| params.get("pageno").map(String::as_str) == Some("1"))
      .ok_or("first page request")?;
    assert!(params.get("q").is_some_and(|q| q.contains("invalid-plan")));
    assert_eq!(params.get("max_results").map(String::as_str), Some("4"));
  }
  server.abort();
  Ok(())
}
