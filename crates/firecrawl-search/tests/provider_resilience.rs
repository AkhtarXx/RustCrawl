use firecrawl_search::{SearchRequest, SearchResponse, search};
use firecrawl_types::Config;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

struct Fixture {
  config: Config,
  task: JoinHandle<()>,
}

impl Fixture {
  async fn start() -> Result<Self, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut config = Config::from_env();
    config.searxng_endpoint = Some(format!("http://{}", listener.local_addr()?));
    config.searxng_engines = None;
    config.searxng_categories = None;
    let task = tokio::spawn(async move {
      while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(async move {
          let _ = reply(stream).await;
        });
      }
    });
    Ok(Self { config, task })
  }

  async fn search(&self, request: Value) -> Result<SearchResponse, Box<dyn std::error::Error>> {
    let request: SearchRequest = serde_json::from_value(request)?;
    Ok(search(&self.config, &request).await?)
  }
}

impl Drop for Fixture {
  fn drop(&mut self) {
    self.task.abort();
  }
}

async fn reply(stream: TcpStream) -> Result<(), Box<dyn std::error::Error>> {
  let mut reader = BufReader::new(stream);
  let mut line = String::new();
  reader.read_line(&mut line).await?;
  let path = line.split_whitespace().nth(1).unwrap_or("/");
  let url = url::Url::parse(&format!("http://localhost{path}"))?;
  let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
  let query = params.get("q").map_or("", |value| value.as_ref());
  let page: usize = params
    .get("pageno")
    .map_or("1", |value| value.as_ref())
    .parse()?;
  let category = params.get("categories").map_or("", |value| value.as_ref());
  let mut headers = String::new();
  loop {
    headers.clear();
    if reader.read_line(&mut headers).await? == 0 || headers == "\r\n" {
      break;
    }
  }
  let mut stream = reader.into_inner();
  if query == "deadline" {
    tokio::time::sleep(Duration::from_millis(300)).await;
  }
  if query == "partial" && page == 2 {
    stream
      .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
      .await?;
    return Ok(());
  }
  if query == "outage" && category == "news" {
    stream
      .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
      .await?;
    return Ok(());
  }
  let results = if query == "mixed" {
    match category {
      "images" => vec![
        json!({"url":"https://shared.example/item","title":"Shared image","category":"images","img_src":"https://cdn.example/shared.jpg"}),
        json!({"url":"https://images.example/1","title":"Image 1","category":"images","img_src":"https://cdn.example/1.jpg"}),
        json!({"url":"https://shared.example/item","title":"Duplicate image","category":"images","img_src":"https://cdn.example/dup.jpg"}),
        json!({"url":"https://images.example/2","title":"Image 2","category":"images","img_src":"https://cdn.example/2.jpg"}),
        json!({"url":"https://images.example/3","title":"Image 3","category":"images","img_src":"https://cdn.example/3.jpg"}),
      ],
      "news" => vec![
        json!({"url":"https://shared.example/item","title":"Shared news","category":"news","content":"Summary","publishedDate":"2026-12-16"}),
        json!({"url":"https://news.example/1","title":"News 1","category":"news","content":"Summary","publishedDate":"2026-12-16"}),
        json!({"url":"https://shared.example/item","title":"Duplicate news","category":"news","content":"Summary","publishedDate":"2026-12-16"}),
        json!({"url":"https://news.example/2","title":"News 2","category":"news","content":"Summary","publishedDate":"2026-12-16"}),
        json!({"url":"https://news.example/3","title":"News 3","category":"news","content":"Summary","publishedDate":"2026-12-16"}),
      ],
      _ => vec![
        json!({"url":"https://shared.example/item","title":"Shared web"}),
        json!({"url":"https://web.example/1","title":"Web 1"}),
        json!({"url":"https://shared.example/item","title":"Duplicate web"}),
        json!({"url":"https://web.example/2","title":"Web 2"}),
        json!({"url":"https://web.example/3","title":"Web 3"}),
      ],
    }
  } else {
    match category {
      "images" => vec![
        json!({"url":"https://example.com/photo","title":"Photo","category":"images","img_src":"https://example.com/picture.jpg","width":1200,"height":900}),
        json!({"url":"https://example.com/wrong","title":"No image data"}),
      ],
      "news" => vec![
        json!({"url":"https://example.com/news","title":"Article","category":"news","content":"Summary","publishedDate":"2026-12-16"}),
        json!({"url":"https://news.ycombinator.com/item?id=1","title":"Dated news","category":"","publishedDate":"2026-12-17T12:00:00Z"}),
        json!({"url":"https://example.com/wrong","title":"Web result","category":"general","publishedDate":"2026-12-16"}),
        json!({"url":"https://example.com/undated","title":"Unclassified result"}),
      ],
      _ if query == "calendar" => vec![
        json!({"url":"https://example.com/early","title":"Old","published_date":"2024-02-28"}),
        json!({"url":"https://example.com/unknown","title":"No date"}),
        json!({"url":"https://example.com/hit","title":"Leap day","date":"2024-02-29T23:00:00Z"}),
        json!({"url":"https://example.com/late","title":"Late","publishedDate":"2024-03-01"}),
      ],
      _ if query == "malformed" => vec![
        json!({}),
        json!({"url":42,"title":"Invalid"}),
        json!({"url":"file:///tmp/example","title":"Invalid"}),
        json!({"url":"https://example.com/ok","title":"Valid"}),
      ],
      _ => {
        let start = if query == "duplicates" {
          0
        } else {
          page.saturating_sub(1).saturating_mul(20)
        };
        (start..start.saturating_add(20)).map(|index| json!({"url":format!("https://example.com/{index}"),"title":format!("Result {index}")})).collect()
      }
    }
  };
  let body = json!({"results": results}).to_string();
  let reply = format!(
    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  stream.write_all(reply.as_bytes()).await?;
  Ok(())
}

#[tokio::test]
async fn repeated_hits_and_malformed_entries_are_filtered() -> Result<(), Box<dyn std::error::Error>>
{
  let fixture = Fixture::start().await?;
  let hits = fixture
    .search(json!({"query":"duplicates","limit":25}))
    .await?
    .web
    .unwrap_or_default();
  assert_eq!(hits.len(), 20);
  assert_eq!(
    hits
      .iter()
      .map(|hit| &hit.url)
      .collect::<HashSet<_>>()
      .len(),
    hits.len()
  );
  let hits = fixture
    .search(json!({"query":"malformed","limit":5}))
    .await?
    .web
    .unwrap_or_default();
  assert_eq!(hits.len(), 1);
  assert_eq!(
    hits.first().map(|hit| hit.url.as_str()),
    Some("https://example.com/ok")
  );
  Ok(())
}

#[tokio::test]
async fn deadlines_and_later_errors_preserve_partial_results()
-> Result<(), Box<dyn std::error::Error>> {
  let fixture = Fixture::start().await?;
  let start = Instant::now();
  let hits = fixture
    .search(json!({"query":"deadline","limit":25,"timeout":500}))
    .await?
    .web
    .unwrap_or_default();
  assert_eq!(hits.len(), 20);
  assert!(
    start.elapsed() < Duration::from_millis(750),
    "elapsed: {:?}",
    start.elapsed()
  );
  let hits = fixture
    .search(json!({"query":"partial","limit":25,"timeout":500}))
    .await?
    .web
    .unwrap_or_default();
  assert_eq!(hits.len(), 20);
  Ok(())
}

#[tokio::test]
async fn image_and_news_sources_are_dispatched_separately() -> Result<(), Box<dyn std::error::Error>>
{
  let fixture = Fixture::start().await?;
  let response = fixture
    .search(json!({"query":"photo","sources":["images","news"],"limit":5}))
    .await?;
  assert!(response.web.is_none());
  let images = response.images.unwrap_or_default();
  assert_eq!(images.len(), 1);
  assert_eq!(
    images.first().and_then(|image| image.image_url.as_deref()),
    Some("https://example.com/picture.jpg")
  );
  assert_eq!(
    images.first().and_then(|image| image.image_width),
    Some(1200)
  );
  let news = response.news.unwrap_or_default();
  assert_eq!(news.len(), 2);
  assert_eq!(
    news.first().and_then(|article| article.date.as_deref()),
    Some("2026-12-16")
  );
  Ok(())
}

#[tokio::test]
async fn custom_calendar_filters_local_provider_before_fallback()
-> Result<(), Box<dyn std::error::Error>> {
  let fixture = Fixture::start().await?;
  let hits = fixture
    .search(json!({"query":"calendar","date":{"from":"2024-02-29","to":"2024-02-29"}}))
    .await?
    .web
    .unwrap_or_default();
  assert_eq!(hits.len(), 1);
  assert_eq!(
    hits.first().map(|h| h.url.as_str()),
    Some("https://example.com/hit")
  );
  let absent = fixture
    .search(json!({"query":"calendar","date":{"from":"2025-01-01"}}))
    .await?;
  assert!(absent.web.unwrap_or_default().is_empty());
  Ok(())
}

#[tokio::test]
async fn mixed_sources_allocate_limit_per_group_and_deduplicate_within_groups()
-> Result<(), Box<dyn std::error::Error>> {
  let fixture = Fixture::start().await?;
  let response = fixture
    .search(json!({
      "query": "mixed",
      "sources": ["web", "news", "images"],
      "limit": 2
    }))
    .await?;
  let web = response.web.unwrap_or_default();
  assert_eq!(
    web.iter().map(|hit| hit.url.as_str()).collect::<Vec<_>>(),
    vec!["https://shared.example/item", "https://web.example/1"]
  );
  let news = response.news.unwrap_or_default();
  assert_eq!(
    news
      .iter()
      .filter_map(|hit| hit.url.as_deref())
      .collect::<Vec<_>>(),
    vec!["https://shared.example/item", "https://news.example/1"]
  );
  let images = response.images.unwrap_or_default();
  assert_eq!(
    images
      .iter()
      .filter_map(|hit| hit.url.as_deref())
      .collect::<Vec<_>>(),
    vec!["https://shared.example/item", "https://images.example/1"]
  );

  let response = fixture
    .search(json!({
      "query": "mixed",
      "sources": ["web", "news", "images"],
      "limit": 3
    }))
    .await?;
  assert_eq!(response.web.unwrap_or_default().len(), 3);
  assert_eq!(response.news.unwrap_or_default().len(), 3);
  assert_eq!(response.images.unwrap_or_default().len(), 3);
  Ok(())
}

#[tokio::test]
async fn partial_provider_outage_keeps_the_healthy_source_group()
-> Result<(), Box<dyn std::error::Error>> {
  let fixture = Fixture::start().await?;
  let response = fixture
    .search(json!({
      "query": "outage",
      "sources": ["web", "news"],
      "limit": 2,
      "timeout": 2000
    }))
    .await?;
  let web = response.web.unwrap_or_default();
  assert!(!web.is_empty());
  assert_eq!(web.len(), 2);
  assert!(response.news.unwrap_or_default().is_empty());
  Ok(())
}
