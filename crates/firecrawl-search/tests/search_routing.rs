#![allow(clippy::expect_used)]

use firecrawl_search::{
  PaperSearchResult, SearchKind, SearchQuery, SearchRequest, SearchResponse,
  providers::{self, ProviderFuture, SearchProvider},
  search,
};

use firecrawl_types::Config;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct PapersProvider {
  calls: Arc<Mutex<Vec<SearchKind>>>,
}

fn paper(id: &str, created: Option<&str>, updated: Option<&str>) -> PaperSearchResult {
  PaperSearchResult {
    paper_id: id.to_string(),
    primary_id: format!("arxiv:{id}"),
    ids: None,
    title: format!("Paper {id}"),
    abstract_text: format!("Abstract {id}"),
    authors: Some(vec!["Ada".to_string()]),
    created_date: created.map(str::to_string),
    update_date: updated.map(str::to_string),
    score: 0.9,
    signals: None,
  }
}

impl SearchProvider for PapersProvider {
  fn name(&self) -> &str {
    "fixture-papers"
  }
  fn priority(&self) -> i32 {
    100
  }
  fn enabled(&self, source: SearchKind) -> bool {
    matches!(source, SearchKind::Papers)
  }
  fn search(&self, source: SearchKind, _query: SearchQuery) -> ProviderFuture<'_> {
    Box::pin(async move {
      self
        .calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(source);
      Some(SearchResponse {
        papers: Some(vec![
          paper("in-range", Some("2024-02-29T12:00:00Z"), None),
          paper("undated", None, None),
          paper("out-of-range", Some("2024-03-02"), None),
          paper("early", Some("2024-02-28"), None),
          paper("updated-in-range", None, Some("2024-02-29")),
        ]),
        ..SearchResponse::default()
      })
    })
  }
}

async fn fixture_server() -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
  let listener = TcpListener::bind("127.0.0.1:0")
    .await
    .expect("bind fixture");
  let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
  let requests = Arc::new(Mutex::new(Vec::new()));
  let seen = Arc::clone(&requests);
  let task = tokio::spawn(async move {
    while let Ok((mut stream, _)) = listener.accept().await {
      let mut buffer = Vec::new();
      let mut chunk = [0_u8; 4096];
      loop {
        let read = stream.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
          break;
        }
        buffer.extend_from_slice(chunk.get(..read).unwrap_or_default());
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
          break;
        }
      }
      let request = String::from_utf8_lossy(&buffer).to_string();
      let first_line = request.lines().next().unwrap_or_default().to_string();
      let path = first_line.split_whitespace().nth(1).unwrap_or("/");
      let url = url::Url::parse(&format!("http://localhost{path}")).expect("request url");
      let params: std::collections::HashMap<String, String> = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
      seen
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(format!(
          "{} categories={} q={}",
          first_line,
          params.get("categories").map(String::as_str).unwrap_or(""),
          params.get("q").map(String::as_str).unwrap_or("")
        ));
      let results = match params.get("categories").map(String::as_str).unwrap_or("") {
        "news" => vec![
          json!({"url": "https://news.example/in", "title": "News In", "content": "Summary", "category": "news", "publishedDate": "2024-02-29T23:00:00-05:00"}),
          json!({"url": "https://news.example/undated", "title": "News Undated", "content": "Summary", "category": "news"}),
          json!({"url": "https://news.example/out", "title": "News Out", "content": "Summary", "category": "news", "publishedDate": "2024-03-01"}),
          json!({"url": "https://news.example/early", "title": "News Early", "content": "Summary", "category": "news", "published_date": "2024-02-28"}),
        ],
        _ => vec![
          json!({"url": "https://web.example/in", "title": "Web In", "content": "Summary", "published_date": "2024-02-29"}),
          json!({"url": "https://web.example/undated", "title": "Web Undated", "content": "Summary"}),
          json!({"url": "https://web.example/out", "title": "Web Out", "content": "Summary", "publishedDate": "2024-03-01"}),
          json!({"url": "https://web.example/early", "title": "Web Early", "content": "Summary", "date": "2024-02-28"}),
        ],
      };
      let body = json!({"results": results}).to_string();
      let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      );
      let _ = stream.write_all(reply.as_bytes()).await;
    }
  });
  (endpoint, requests, task)
}

#[tokio::test]
async fn mixed_web_news_papers_respect_calendar_bounds_and_mixed_sources()
-> Result<(), Box<dyn std::error::Error>> {
  let calls = Arc::new(Mutex::new(Vec::new()));
  providers::install(vec![Box::new(PapersProvider {
    calls: Arc::clone(&calls),
  })])?;
  let (endpoint, requests, task) = fixture_server().await;
  let mut config = Config::from_env();
  config.searxng_endpoint = Some(endpoint);
  config.searxng_engines = None;
  config.searxng_categories = None;

  let request: SearchRequest = serde_json::from_str(
    r#"{"query":"mixed","date":{"from":"2024-02-29","to":"2024-02-29"},"sources":["web",{"type":"news"},{"type":"papers"}],"limit":10}"#,
  )?;
  let response = search(&config, &request).await?;
  let web = response.web.unwrap_or_default();
  assert_eq!(
    web.iter().map(|hit| hit.url.as_str()).collect::<Vec<_>>(),
    vec!["https://web.example/in"]
  );
  let news = response.news.unwrap_or_default();
  assert_eq!(
    news
      .iter()
      .filter_map(|hit| hit.url.as_deref())
      .collect::<Vec<_>>(),
    vec!["https://news.example/in"]
  );
  let papers = response.papers.unwrap_or_default();
  assert_eq!(
    papers
      .iter()
      .map(|paper| paper.paper_id.as_str())
      .collect::<Vec<_>>(),
    vec!["in-range", "updated-in-range"]
  );
  assert_eq!(
    *calls.lock().unwrap_or_else(|error| error.into_inner()),
    [SearchKind::Papers]
  );
  let requests = requests
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .clone();
  assert!(
    requests
      .iter()
      .any(|line| line.contains("categories=news") && line.contains("pageno=1")),
    "{requests:?}"
  );
  assert!(
    requests
      .iter()
      .any(|line| line.contains("categories= ") && line.contains("pageno=1")),
    "{requests:?}"
  );
  assert!(requests.iter().all(|line| line.contains("q=mixed")));

  task.abort();

  // Papers-only source routes to the contributed provider without querying
  // SearXNG, and the response limit applies to the papers group.
  let (endpoint, requests, task) = fixture_server().await;
  config.searxng_endpoint = Some(endpoint);
  let request: SearchRequest =
    serde_json::from_str(r#"{"query":"papers-only","sources":["papers"],"limit":2}"#)?;
  let response = search(&config, &request).await?;
  assert!(response.web.is_none());
  assert!(response.news.is_none());
  let papers = response.papers.unwrap_or_default();
  assert_eq!(papers.len(), 2);
  assert_eq!(papers[0].paper_id, "in-range");
  assert_eq!(papers[1].paper_id, "undated");
  assert_eq!(
    *calls.lock().unwrap_or_else(|error| error.into_inner()),
    [SearchKind::Papers, SearchKind::Papers]
  );
  assert!(
    requests
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .is_empty()
  );
  task.abort();
  Ok(())
}
