#![allow(clippy::expect_used)]

use firecrawl_search::{SearchRequest, search};

use firecrawl_types::Config;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const WEB_FIXTURE: &str = include_str!("fixtures/searxng/v2_web.json");
const NEWS_FIXTURE: &str = include_str!("fixtures/searxng/v2_news.json");
const IMAGES_FIXTURE: &str = include_str!("fixtures/searxng/v2_images.json");

type Respond = dyn Fn(&HashMap<String, String>) -> (u16, String) + Send + Sync;

async fn fixture_server(
  respond: impl Fn(&HashMap<String, String>) -> (u16, String) + Send + Sync + 'static,
) -> (
  String,
  Arc<Mutex<Vec<(String, HashMap<String, String>)>>>,
  tokio::task::JoinHandle<()>,
) {
  let listener = TcpListener::bind("127.0.0.1:0")
    .await
    .expect("bind fixture");
  let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
  let requests = Arc::new(Mutex::new(Vec::new()));
  let seen = Arc::clone(&requests);
  let respond: Arc<Respond> = Arc::new(respond);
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
      let params: HashMap<String, String> = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
      seen
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((first_line, params.clone()));
      let (status, body) = respond(&params);
      let reason = if status == 200 { "OK" } else { "Error" };
      let reply = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      );
      let _ = stream.write_all(reply.as_bytes()).await;
    }
  });
  (endpoint, requests, task)
}

fn config_for(endpoint: &str) -> Config {
  let mut config = Config::from_env();
  config.searxng_endpoint = Some(endpoint.to_string());
  config.searxng_engines = None;
  config.searxng_categories = None;
  config
}

async fn search_json(config: &Config, body: Value) -> Result<Value, Box<dyn std::error::Error>> {
  let request: SearchRequest = serde_json::from_value(body)?;
  let response = search(config, &request).await?;
  Ok(serde_json::to_value(response)?)
}

#[tokio::test]
async fn v2_searxng_web_mapping_uses_saved_payload_and_request_params()
-> Result<(), Box<dyn std::error::Error>> {
  let (endpoint, requests, task) =
    fixture_server(
      |params| match params.get("categories").map(String::as_str) {
        Some("news") => (200, NEWS_FIXTURE.to_string()),
        Some("images") => (200, IMAGES_FIXTURE.to_string()),
        _ => (200, WEB_FIXTURE.to_string()),
      },
    )
    .await;
  let config = config_for(&endpoint);

  let data = search_json(
    &config,
    json!({"query":"web","sources":["web"],"limit":10,"lang":"en","safe":true,"tbs":"qdr:w","includeDomains":["example.com"]}),
  )
  .await?;
  let web = data["web"].as_array().ok_or("web group")?;
  assert_eq!(web.len(), 3, "{data}");
  assert_eq!(web[0]["url"], "https://example.com/web-1");
  assert_eq!(web[0]["title"], "Web One");
  assert_eq!(web[0]["description"], "First web result");
  assert_eq!(web[1]["url"], "https://example.com/web-2");
  assert_eq!(web[2]["url"], "https://example.com/web-no-content");
  assert_eq!(web[2]["description"], "");
  assert!(data.get("images").is_none() && data.get("news").is_none());
  {
    let requests = requests.lock().unwrap_or_else(|error| error.into_inner());
    let (_, params) = requests.first().ok_or("request")?;
    let q = params.get("q").map(String::as_str).unwrap_or_default();
    assert!(q.contains("web"), "{q}");
    assert!(q.contains("site:example.com"), "{q}");
    assert_eq!(params.get("language").map(String::as_str), Some("en"));
    assert_eq!(params.get("format").map(String::as_str), Some("json"));
    assert_eq!(params.get("pageno").map(String::as_str), Some("1"));
    assert_eq!(params.get("safesearch").map(String::as_str), Some("2"));
    assert_eq!(params.get("time_range").map(String::as_str), Some("week"));
    assert_eq!(params.get("max_results").map(String::as_str), Some("20"));
    assert_eq!(
      params.get("include_domains").map(String::as_str),
      Some("example.com")
    );
    assert_eq!(params.get("categories").map(String::as_str), Some(""));
  }
  task.abort();
  Ok(())
}

#[tokio::test]
async fn v2_searxng_news_and_images_map_missing_dates_and_fields()
-> Result<(), Box<dyn std::error::Error>> {
  let (endpoint, requests, task) =
    fixture_server(
      |params| match params.get("categories").map(String::as_str) {
        Some("news") => (200, NEWS_FIXTURE.to_string()),
        Some("images") => (200, IMAGES_FIXTURE.to_string()),
        _ => (200, WEB_FIXTURE.to_string()),
      },
    )
    .await;
  let config = config_for(&endpoint);

  let data = search_json(
    &config,
    json!({"query":"news","sources":["news"],"limit":20}),
  )
  .await?;
  let news = data["news"].as_array().ok_or("news group")?;
  assert_eq!(news.len(), 7, "{data}");
  let by_url = |url: &str| {
    news
      .iter()
      .find(|row| row["url"].as_str() == Some(url))
      .cloned()
  };
  assert_eq!(
    by_url("https://news.example/dated").unwrap()["date"],
    "2026-12-16T10:00:00Z"
  );
  assert_eq!(
    by_url("https://news.example/snake").unwrap()["date"],
    "2026-12-17"
  );
  assert_eq!(
    by_url("https://news.example/date-alias").unwrap()["date"],
    "2026-12-18"
  );
  let undated = by_url("https://news.example/undated").ok_or("undated news")?;
  assert!(undated.get("date").is_none(), "{undated}");
  assert!(undated.get("imageUrl").is_none(), "{undated}");
  assert_eq!(
    by_url("https://news.example/unclassified-dated").unwrap()["date"],
    "2026-12-17T12:00:00Z"
  );
  assert!(by_url("https://news.example/unclassified-undated").is_none());
  assert!(by_url("https://news.example/general").is_none());
  assert!(by_url("https://news.example/no-title").is_none());
  assert!(by_url("https://news.example/no-url").is_none());
  let image_news = by_url("https://news.example/image").ok_or("news image")?;
  assert_eq!(image_news["imageUrl"], "https://cdn.example/image.jpg");
  assert_eq!(
    by_url("https://news.example/thumbnail").unwrap()["imageUrl"],
    "https://cdn.example/thumb.jpg"
  );
  assert!(
    requests
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .iter()
      .any(|(_, params)| params.get("categories").map(String::as_str) == Some("news"))
  );

  let data = search_json(
    &config,
    json!({"query":"images","sources":["images"],"limit":20}),
  )
  .await?;
  let images = data["images"].as_array().ok_or("images group")?;
  assert_eq!(images.len(), 3, "{data}");
  let image = images
    .iter()
    .find(|row| row["url"].as_str() == Some("https://example.com/photo"))
    .ok_or("photo")?;
  assert_eq!(image["imageUrl"], "https://cdn.example/photo.jpg");
  assert_eq!(image["imageWidth"], 1200);
  assert_eq!(image["imageHeight"], 900);
  let alias = images
    .iter()
    .find(|row| row["url"].as_str() == Some("https://example.com/photo-alias"))
    .ok_or("alias")?;
  assert_eq!(alias["imageUrl"], "https://cdn.example/alias.jpg");
  assert_eq!(alias["imageWidth"], 800);
  assert_eq!(alias["imageHeight"], 600);
  let no_dims = images
    .iter()
    .find(|row| row["url"].as_str() == Some("https://example.com/photo-no-dims"))
    .ok_or("no dims")?;
  assert_eq!(no_dims["imageUrl"], "https://cdn.example/no-dims.jpg");
  assert!(no_dims.get("imageWidth").is_none(), "{no_dims}");
  assert!(no_dims.get("imageHeight").is_none(), "{no_dims}");
  assert!(images.iter().all(|row| {
    !matches!(
      row["url"].as_str(),
      Some(
        "https://example.com/no-image"
          | "https://example.com/bad-image"
          | "https://example.com/no-title"
      )
    )
  }));
  assert!(
    requests
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .iter()
      .any(|(_, params)| params.get("categories").map(String::as_str) == Some("images"))
  );
  task.abort();
  Ok(())
}

#[tokio::test]
async fn v2_searxng_paginates_and_returns_empty_on_provider_errors()
-> Result<(), Box<dyn std::error::Error>> {
  let (endpoint, requests, task) = fixture_server(|params| {
    if params.get("q").map(String::as_str) == Some("error") {
      return (500, "provider exploded".to_string());
    }
    if params.get("q").map(String::as_str) == Some("invalid-json") {
      return (200, "not json".to_string());
    }
    let page: u32 = params
      .get("pageno")
      .and_then(|value| value.parse().ok())
      .unwrap_or(1);
    let start = if page == 1 { 0 } else { 20 };
    let count = if page == 1 { 20 } else { 22 };
    let results: Vec<Value> = (start..start + count)
      .map(|index| {
        json!({"url": format!("https://example.com/{index}"), "title": format!("Result {index}"), "content": "Text"})
      })
      .collect();
    (200, json!({"results": results}).to_string())
  })
  .await;
  let config = config_for(&endpoint);

  let data = search_json(
    &config,
    json!({"query":"paged","sources":["web"],"limit":21,"lang":"de","safe":true,"tbs":"qdr:w"}),
  )
  .await?;
  let web = data["web"].as_array().ok_or("web group")?;
  assert_eq!(web.len(), 21);
  assert_eq!(web[20]["url"], "https://example.com/20");
  {
    let requests = requests.lock().unwrap_or_else(|error| error.into_inner());
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].1.get("pageno").map(String::as_str), Some("1"));
    assert_eq!(requests[1].1.get("pageno").map(String::as_str), Some("2"));
    assert_eq!(
      requests[0].1.get("language").map(String::as_str),
      Some("de")
    );
    assert_eq!(
      requests[0].1.get("safesearch").map(String::as_str),
      Some("2")
    );
    assert_eq!(
      requests[0].1.get("time_range").map(String::as_str),
      Some("week")
    );
  }
  requests
    .lock()
    .unwrap_or_else(|error| error.into_inner())
    .clear();

  // News has no DuckDuckGo fallback, so a provider error answers with an
  // empty news group instead of surfacing an error or trying another backend.
  let data = search_json(
    &config,
    json!({"query":"error","sources":["news"],"limit":5,"timeout":2000}),
  )
  .await?;
  assert_eq!(data["news"], json!([]));
  let data = search_json(
    &config,
    json!({"query":"invalid-json","sources":["news"],"limit":5,"timeout":2000}),
  )
  .await?;
  assert_eq!(data["news"], json!([]));

  // A dated web request skips the undated DuckDuckGo fallback, so a provider
  // error also answers with an empty web group.
  let data = search_json(
    &config,
    json!({"query":"error","sources":["web"],"date":{"from":"2024-02-29"},"limit":5,"timeout":2000}),
  )
  .await?;
  assert_eq!(data["web"], json!([]));
  task.abort();
  Ok(())
}
