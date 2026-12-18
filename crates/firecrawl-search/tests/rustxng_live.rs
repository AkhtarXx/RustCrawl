//! Live integration checks against a running RustXNG instance.
//!
//! Run with:
//! `RUSTXNG_ENDPOINT=http://127.0.0.1:29483 cargo test -p firecrawl-search --locked rustxng_live -- --ignored`

use firecrawl_search::{SearchRequest, search};
use firecrawl_types::Config;

fn config_for(endpoint: String) -> Config {
  let mut config = Config::from_env();
  config.searxng_endpoint = Some(endpoint);
  config.searxng_engines = None;
  config.searxng_categories = None;
  config
}

#[tokio::test]
#[ignore = "requires a running RustXNG at RUSTXNG_ENDPOINT"]
async fn rustxng_live_search_returns_results() -> Result<(), Box<dyn std::error::Error>> {
  let endpoint = std::env::var("RUSTXNG_ENDPOINT")?;
  let config = config_for(endpoint);
  let request: SearchRequest =
    serde_json::from_str(r#"{"query":"Attention Is All You Need","limit":5}"#)?;
  let response = search(&config, &request).await?;
  let web = response.web.ok_or("response did not include web results")?;
  assert!(!web.is_empty(), "RustXNG returned no web results");
  assert!(web.len() <= 5, "limit was not respected: {}", web.len());
  assert!(
    web
      .iter()
      .all(|result| !result.url.is_empty() && !result.title.is_empty())
  );
  Ok(())
}

#[tokio::test]
#[ignore = "requires a running RustXNG at RUSTXNG_ENDPOINT"]
async fn rustxng_live_respects_domain_filter() -> Result<(), Box<dyn std::error::Error>> {
  let endpoint = std::env::var("RUSTXNG_ENDPOINT")?;
  let config = config_for(endpoint);
  let request: SearchRequest = serde_json::from_str(
    r#"{"query":"rust programming language","limit":5,"includeDomains":["rust-lang.org"]}"#,
  )?;
  let response = search(&config, &request).await?;
  let web = response.web.unwrap_or_default();
  assert!(!web.is_empty(), "RustXNG returned no filtered results");
  assert!(web.iter().all(|result| {
    url::Url::parse(&result.url)
      .ok()
      .and_then(|url| url.host_str().map(str::to_string))
      .is_some_and(|host| host == "rust-lang.org" || host.ends_with(".rust-lang.org"))
  }));
  Ok(())
}

#[tokio::test]
#[ignore = "requires a running RustXNG standard profile with live image and news providers"]
async fn rustxng_live_categorizes_images_and_news() -> Result<(), Box<dyn std::error::Error>> {
  let config = config_for(std::env::var("RUSTXNG_ENDPOINT")?);
  let request: SearchRequest =
    serde_json::from_str(r#"{"query":"Eiffel Tower","sources":["images"],"limit":5}"#)?;
  let response = search(&config, &request).await?;
  assert!(response.web.is_none());
  let images = response.images.unwrap_or_default();
  assert!(!images.is_empty());
  assert!(images.iter().all(|result| {
    result
      .image_url
      .as_deref()
      .is_some_and(|url| url.starts_with("http"))
  }));
  let request: SearchRequest =
    serde_json::from_str(r#"{"query":"science research","sources":["news"],"limit":5}"#)?;
  let response = search(&config, &request).await?;
  assert!(response.web.is_none());
  let news = response.news.unwrap_or_default();
  assert!(!news.is_empty());
  assert!(news.iter().all(|result| {
    result
      .title
      .as_deref()
      .is_some_and(|title| !title.is_empty())
  }));
  Ok(())
}
