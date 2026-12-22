//! The SearXNG search backend, ported from
//! `apps/api/src/search/v2/searxng.ts`.
//!
//! The backend GETs `{SEARXNG_ENDPOINT}/search` with `format=json`, the
//! configured `engines`/`categories`, the `language` from the request and a
//! 1-based `pageno`, then reads `url`/`title`/`content` off each result
//! (SearXNG also emits a per-result `score`, which the original discards).
//! Pages of 20 results are fetched until the requested count is covered.
//! Pagination shares a single time budget, preserves earlier successful pages
//! and only returns unique, usable results.
//!
//! RustXNG (https://github.com/sahenjp/RustXNG-old) speaks the same JSON API and
//! accepts a few additive query parameters. RustCrawl sends them as well:
//! `max_results`, `include_domains`, `exclude_domains` and `time_range`.
//! SearXNG ignores unknown parameters, so the upstream-compatible behavior is
//! unchanged when the endpoint is a plain SearXNG instance.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use firecrawl_types::Config;
use serde::Deserialize;

use crate::matches_domains;
use crate::response::{ImageSearchResult, NewsSearchResult, SearchResponse, WebSearchResult};

/// `resultsPerPage` in the original.
const RESULTS_PER_PAGE: u32 = 20;

/// Options accepted by the backend, from the `SearchOptions` interface.
/// `tbs`, `filter`, `country` and `location` are accepted but never sent:
/// SearXNG has no parameter for them (the original notes the same).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SearxngOptions {
  pub kind: SearchKind,
  pub num_results: u32,
  pub tbs: Option<String>,
  pub filter: Option<String>,
  pub lang: Option<String>,
  pub country: Option<String>,
  pub location: Option<String>,
  pub safe: Option<bool>,
  pub page: Option<u32>,
  /// Domain filters forwarded to RustXNG's additive query parameters.
  pub include_domains: Vec<String>,
  pub exclude_domains: Vec<String>,
  /// Total remaining search budget in milliseconds, shared by all pages.
  pub timeout: Option<u64>,
  /// `query.legacy` from `service/search-providers.ts`: use the legacy
  /// `search/searxng.ts` request shape (no `safesearch` or RustXNG additive
  /// parameters) and return the plain web result list.
  pub legacy: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SearchKind {
  #[default]
  Web,
  Images,
  News,
  Papers,
}

/// The query handed to the backend: the built query plus its options.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SearxngQuery {
  pub query: String,
  pub options: SearxngOptions,
}

/// One raw entry of SearXNG's `results` array (`SearxngApiResult`).
#[derive(Debug, Default, Deserialize)]
struct SearxngApiResult {
  url: Option<String>,
  title: Option<String>,
  content: Option<String>,
  category: Option<String>,
  #[serde(alias = "image_url", alias = "imageUrl")]
  img_src: Option<String>,
  #[serde(alias = "published_date", alias = "date")]
  #[serde(rename = "publishedDate")]
  published_date: Option<String>,
  thumbnail: Option<String>,
  #[serde(alias = "image_width", alias = "img_width")]
  width: Option<u32>,
  #[serde(alias = "image_height", alias = "img_height")]
  height: Option<u32>,
}

/// SearXNG's JSON reply (`SearxngApiResponse`). `unresponsive_engines` is
/// present in SearXNG and RustXNG responses; it is logged rather than
/// forwarded because the v2 response schema has no field for it.
#[derive(Debug, Deserialize)]
struct SearxngApiResponse {
  results: Option<Vec<serde_json::Value>>,
  #[serde(default)]
  unresponsive_engines: Option<Vec<serde_json::Value>>,
}

/// `fetchPage`'s URL: the endpoint with one trailing slash removed plus
/// `/search`.
fn search_url(endpoint: &str) -> String {
  let base = endpoint.strip_suffix('/').unwrap_or(endpoint);
  format!("{base}/search")
}

/// `Math.ceil(requestedResults / resultsPerPage)` with the 1-page minimum.
fn pages_to_fetch(requested: u32) -> u32 {
  requested.div_ceil(RESULTS_PER_PAGE).max(1)
}

/// Map Google-style `tbs` recency filters to the `time_range` parameter
/// understood by both SearXNG and RustXNG. Other `tbs` values are left to
/// the backend, which is the upstream behavior.
fn time_range_from_tbs(tbs: &str) -> Option<&'static str> {
  match tbs {
    "qdr:d" => Some("day"),
    "qdr:w" => Some("week"),
    "qdr:m" => Some("month"),
    "qdr:y" => Some("year"),
    _ => None,
  }
}

/// Query parameters for one page. The first five keep the upstream order;
/// the additive parameters are ignored by a stock SearXNG instance and
/// understood by RustXNG.
fn search_params(
  config: &Config,
  query: &str,
  options: &SearxngOptions,
  page: u32,
) -> Vec<(&'static str, String)> {
  let (engines, categories) = match options.kind {
    SearchKind::Web => (
      config.searxng_engines.clone().unwrap_or_default(),
      config.searxng_categories.clone().unwrap_or_default(),
    ),
    SearchKind::Images => (String::new(), "images".to_string()),
    SearchKind::News => (String::new(), "news".to_string()),
    SearchKind::Papers => (String::new(), String::new()),
  };
  if options.legacy {
    // `search/searxng.ts`: q, language, engines, categories, pageno, format.
    // The legacy endpoint has no safesearch or RustXNG additive parameters.
    let mut params: Vec<(&'static str, String)> = vec![("q", query.to_string())];
    if let Some(lang) = options.lang.as_deref() {
      params.push(("language", lang.to_string()));
    }
    params.extend([
      ("engines", engines),
      ("categories", categories),
      ("pageno", page.to_string()),
      ("format", "json".to_string()),
    ]);
    return params;
  }
  let mut params: Vec<(&'static str, String)> = vec![
    ("q", query.to_string()),
    ("engines", engines),
    ("categories", categories),
    ("pageno", page.to_string()),
    ("format", "json".to_string()),
  ];
  if let Some(lang) = options.lang.as_deref() {
    params.push(("language", lang.to_string()));
  }
  // 2 = strict; omitted otherwise so the instance default applies.
  if options.safe == Some(true) {
    params.push(("safesearch", "2".to_string()));
  }
  if options.num_results > 0 {
    // RustXNG caps max_results at 200; clamp so the parameter is valid there.
    params.push(("max_results", options.num_results.clamp(1, 200).to_string()));
  }
  if !options.include_domains.is_empty() {
    params.push(("include_domains", options.include_domains.join(",")));
  }
  if !options.exclude_domains.is_empty() {
    params.push(("exclude_domains", options.exclude_domains.join(",")));
  }
  if let Some(time_range) = options.tbs.as_deref().and_then(time_range_from_tbs) {
    params.push(("time_range", time_range.to_string()));
  }
  params
}

/// Parse a usable HTTP URL and discard its fragment for duplicate detection.
pub(crate) fn result_key(value: &str) -> Option<String> {
  let mut url = url::Url::parse(value).ok()?;
  if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
    return None;
  }
  url.set_fragment(None);
  Some(url.to_string())
}

/// For calendar filters require evidence of a publication date. Use the
/// publisher's date in its stated offset, including both range boundaries.
pub(crate) fn in_date_range(tbs: &str, published: Option<&str>) -> bool {
  let Some(bounds) = tbs.strip_prefix("cdr:1,") else {
    return true;
  };
  let Some(raw) = published.map(str::trim) else {
    return false;
  };
  let Ok(day) = chrono::DateTime::parse_from_rfc3339(raw)
    .map(|v| v.date_naive())
    .or_else(|_| chrono::DateTime::parse_from_rfc2822(raw).map(|v| v.date_naive()))
    .or_else(|_| chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").map(|v| v.date()))
    .or_else(|_| chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d"))
  else {
    return false;
  };
  bounds.split(',').all(|part| {
    let Some((key, value)) = part.split_once(':') else {
      return false;
    };
    let Ok(limit) = chrono::NaiveDate::parse_from_str(value, "%m/%d/%Y") else {
      return false;
    };
    match key {
      "cd_min" => day >= limit,
      "cd_max" => day <= limit,
      _ => false,
    }
  })
}

impl SearxngApiResult {
  fn key(&self, options: &SearxngOptions) -> Option<String> {
    if options
      .tbs
      .as_deref()
      .is_some_and(|tbs| !in_date_range(tbs, self.published_date.as_deref()))
    {
      return None;
    }
    let url = self.url.as_deref()?;
    result_key(url)?;
    if self.title.as_deref()?.trim().is_empty()
      || !matches_domains(
        Some(url),
        &options.include_domains,
        &options.exclude_domains,
      )
    {
      return None;
    }
    // RustXNG engines such as Hacker News may leave category blank even for
    // a news-only request. A publication date still identifies those hits.
    let category = self
      .category
      .as_deref()
      .filter(|value| !value.trim().is_empty());
    match options.kind {
      SearchKind::Web if matches!(category, Some("images" | "news")) => None,
      SearchKind::Images => result_key(self.img_src.as_deref()?),
      SearchKind::News
        if category != Some("news")
          && (category.is_some()
            || self
              .published_date
              .as_deref()
              .is_none_or(|date| date.trim().is_empty())) =>
      {
        None
      }
      SearchKind::Papers => None,
      _ => result_key(url),
    }
  }
}

fn map_results(kind: SearchKind, results: Vec<SearxngApiResult>) -> SearchResponse {
  match kind {
    SearchKind::Web => SearchResponse::with_web(
      results
        .into_iter()
        .map(|result| {
          WebSearchResult::new(
            result.url.unwrap_or_default(),
            result.title.unwrap_or_default(),
            result.content.unwrap_or_default(),
          )
        })
        .collect(),
    ),
    SearchKind::Images => SearchResponse {
      images: Some(
        results
          .into_iter()
          .map(|result| ImageSearchResult {
            title: result.title,
            image_url: result.img_src,
            image_width: result.width,
            image_height: result.height,
            url: result.url,
            ..Default::default()
          })
          .collect(),
      ),
      ..Default::default()
    },
    SearchKind::News => SearchResponse {
      news: Some(
        results
          .into_iter()
          .map(|result| NewsSearchResult {
            title: result.title,
            url: result.url,
            snippet: result.content,
            date: result.published_date,
            image_url: result
              .img_src
              .filter(|url| result_key(url).is_some())
              .or_else(|| result.thumbnail.filter(|url| result_key(url).is_some())),
            ..Default::default()
          })
          .collect(),
      ),
      ..Default::default()
    },
    SearchKind::Papers => SearchResponse::default(),
  }
}

fn init_client() -> Option<&'static reqwest::Client> {
  static CLIENT: std::sync::OnceLock<Result<reqwest::Client, reqwest::Error>> =
    std::sync::OnceLock::new();
  match CLIENT.get_or_init(|| {
    reqwest::Client::builder()
      .pool_max_idle_per_host(64)
      .build()
  }) {
    Ok(client) => Some(client),
    Err(error) => {
      tracing::error!(%error, "There was an error searching for content");
      None
    }
  }
}

async fn fetch_page(
  client: &reqwest::Client,
  url: &str,
  config: &Config,
  query: &str,
  options: &SearxngOptions,
  page: u32,
  remaining: Duration,
) -> Result<Vec<SearxngApiResult>, reqwest::Error> {
  let params = search_params(config, query, options, page);
  let request = client
    .get(url)
    .header(reqwest::header::CONTENT_TYPE, "application/json")
    .query(&params)
    .timeout(remaining);

  let response = request.send().await?.error_for_status()?;
  let data: SearxngApiResponse = response.json().await?;
  if let Some(unresponsive) = data
    .unresponsive_engines
    .as_ref()
    .filter(|engines| !engines.is_empty())
  {
    tracing::warn!(
      count = unresponsive.len(),
      "Search backend reported unresponsive engines"
    );
    tracing::debug!(?unresponsive, "Unresponsive search engines");
  }
  Ok(
    data
      .results
      .unwrap_or_default()
      .into_iter()
      .filter_map(|result| serde_json::from_value(result).ok())
      .collect(),
  )
}

/// Runs one SearXNG search, ported from `searxng_search`. Never fails: the
/// original catches every error and answers with an empty response.
pub(crate) async fn searxng_search(config: &Config, query: SearxngQuery) -> SearchResponse {
  let empty = SearchResponse::default();
  // `if (!url) return {}` — the caller normally gates on the endpoint, but
  // the backend keeps the original's own guard.
  if config.searxng_endpoint.is_none() {
    return empty;
  }
  let requested = query.options.num_results;
  if requested == 0 {
    return empty;
  }
  let Some(client) = init_client() else {
    return empty;
  };
  let url = search_url(config.searxng_endpoint.as_deref().unwrap_or_default());
  let start_page = query.options.page.unwrap_or(1);
  let requested_size = usize::try_from(requested).unwrap_or(usize::MAX);

  let started = Instant::now();
  let budget = Duration::from_millis(query.options.timeout.unwrap_or(60_000));
  let mut results = Vec::new();
  let mut seen = HashSet::new();
  let mut stagnant_pages = 0_u32;
  // Extra bounded pages can replace duplicate or invalid entries while leaving
  // providers enough room to return fewer hits than the requested limit.
  for page_offset in 0..pages_to_fetch(requested).saturating_mul(2) {
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
      break;
    }
    let page = start_page.saturating_add(page_offset);
    match fetch_page(
      client,
      &url,
      config,
      &query.query,
      &query.options,
      page,
      remaining,
    )
    .await
    {
      Ok(page_results) => {
        if page_results.is_empty() {
          break;
        }
        let previous = results.len();
        results.extend(page_results.into_iter().filter(|result| {
          result
            .key(&query.options)
            .is_some_and(|key| seen.insert(key))
        }));
        stagnant_pages = if results.len() == previous {
          stagnant_pages.saturating_add(1)
        } else {
          0
        };
        if results.len() >= requested_size || stagnant_pages >= 2 {
          break;
        }
      }
      Err(error) => {
        tracing::error!(%error, "There was an error searching for content");
        break;
      }
    }
  }

  if results.is_empty() {
    empty
  } else {
    results.truncate(requested_size);
    map_results(query.options.kind, results)
  }
}

/// Legacy `searxng_search` from `search/searxng.ts`: the legacy endpoint
/// takes only `q`, `language`, `engines`, `categories`, `pageno` and
/// `format`, returns a plain web result list, ignores `tbs`/`safe`, and does
/// not apply domain filters itself (the provider handles the result list).
pub(crate) async fn searxng_search_legacy(
  config: &Config,
  mut query: SearxngQuery,
) -> Vec<WebSearchResult> {
  query.options.legacy = true;
  query.options.kind = SearchKind::Web;
  query.options.tbs = None;
  query.options.safe = None;
  query.options.include_domains.clear();
  query.options.exclude_domains.clear();
  searxng_search(config, query).await.web.unwrap_or_default()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn calendar_range_checks_both_bounds_and_rejects_unknown_publication_dates() {
    let range = "cdr:1,cd_min:2/29/2024,cd_max:03/01/2024";
    for raw in [
      "2024-02-29",
      "Fri, 01 Mar 2024 00:00:00 +0000",
      "2024-03-01T23:59:59-08:00",
      "2024-03-01 12:10:00",
    ] {
      assert!(in_date_range(range, Some(raw)));
    }
    for raw in [
      None,
      Some("2024-02-28"),
      Some("2024-03-02"),
      Some("2024-02-31"),
    ] {
      assert!(!in_date_range(range, raw));
    }
    assert!(in_date_range("qdr:w", None));
    assert!(in_date_range("cdr:1,cd_min:2/29/2024", Some("2024-04-01")));
    assert!(in_date_range("cdr:1,cd_max:2/29/2024", Some("2024-02-01")));
  }

  fn config_with(endpoint: Option<&str>) -> Config {
    let mut config = Config::from_env();
    config.searxng_endpoint = endpoint.map(str::to_string);
    config
  }

  #[test]
  fn search_url_strips_exactly_one_trailing_slash() {
    assert_eq!(
      search_url("http://searxng.test"),
      "http://searxng.test/search"
    );
    assert_eq!(
      search_url("http://searxng.test/"),
      "http://searxng.test/search"
    );
    assert_eq!(
      search_url("http://searxng.test//"),
      "http://searxng.test//search"
    );
  }

  #[test]
  fn pages_to_fetch_covers_the_requested_results() {
    assert_eq!(pages_to_fetch(1), 1);
    assert_eq!(pages_to_fetch(20), 1);
    assert_eq!(pages_to_fetch(21), 2);
    assert_eq!(pages_to_fetch(50), 3);
    assert_eq!(pages_to_fetch(100), 5);
  }

  #[tokio::test]
  async fn returns_an_empty_response_without_an_endpoint() {
    let config = config_with(None);
    let response = searxng_search(
      &config,
      SearxngQuery {
        query: "firecrawl".to_string(),
        options: SearxngOptions {
          num_results: 5,
          ..SearxngOptions::default()
        },
      },
    )
    .await;
    assert_eq!(response, SearchResponse::default());
  }

  #[tokio::test]
  async fn returns_an_empty_response_for_a_zero_limit() {
    let config = config_with(Some("http://searxng.invalid"));
    let response = searxng_search(
      &config,
      SearxngQuery {
        query: "firecrawl".to_string(),
        options: SearxngOptions::default(),
      },
    )
    .await;
    assert_eq!(response, SearchResponse::default());
  }

  #[test]
  fn search_params_include_rustxng_additive_options() {
    let mut config = config_with(Some("http://rustxng.test"));
    config.searxng_engines = Some("wikipedia".to_string());
    config.searxng_categories = Some("general".to_string());
    let options = SearxngOptions {
      num_results: 250,
      tbs: Some("qdr:w".to_string()),
      lang: Some("en".to_string()),
      safe: Some(true),
      include_domains: vec!["example.com".to_string(), "docs.rs".to_string()],
      exclude_domains: vec!["blocked.example".to_string()],
      timeout: Some(1_500),
      ..SearxngOptions::default()
    };
    let params = search_params(&config, "rust", &options, 2);
    let get = |name: &str| {
      params
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
    };
    assert_eq!(get("q"), Some("rust"));
    assert_eq!(get("engines"), Some("wikipedia"));
    assert_eq!(get("categories"), Some("general"));
    assert_eq!(get("pageno"), Some("2"));
    assert_eq!(get("format"), Some("json"));
    assert_eq!(get("language"), Some("en"));
    assert_eq!(get("safesearch"), Some("2"));
    // RustXNG caps max_results at 200.
    assert_eq!(get("max_results"), Some("200"));
    assert_eq!(get("include_domains"), Some("example.com,docs.rs"));
    assert_eq!(get("exclude_domains"), Some("blocked.example"));
    assert_eq!(get("time_range"), Some("week"));
  }

  #[test]
  fn unknown_tbs_values_are_not_forwarded() {
    assert_eq!(time_range_from_tbs("qdr:d"), Some("day"));
    assert_eq!(time_range_from_tbs("qdr:w"), Some("week"));
    assert_eq!(time_range_from_tbs("qdr:m"), Some("month"));
    assert_eq!(time_range_from_tbs("qdr:y"), Some("year"));
    assert_eq!(time_range_from_tbs("cdr:1,cd_min:1/1/2024"), None);
  }

  #[test]
  fn unresponsive_engines_are_tolerated_in_the_response() -> Result<(), serde_json::Error> {
    let parsed: SearxngApiResponse = serde_json::from_str(
      r#"{
        "results": [{"url": "https://example.com", "title": "Example", "content": "Text"}],
        "unresponsive_engines": [["wikipedia", "Timeout"], ["mdn", "Timeout"]]
      }"#,
    )?;
    assert_eq!(parsed.results.map(|results| results.len()), Some(1));
    assert_eq!(
      parsed.unresponsive_engines.map(|engines| engines.len()),
      Some(2)
    );
    Ok(())
  }

  #[test]
  fn maps_raw_results_onto_web_results() {
    let options = SearxngOptions::default();
    let results = vec![
      SearxngApiResult {
        url: Some("https://example.com".to_string()),
        title: Some("Example".to_string()),
        content: Some("An example page.".to_string()),
        ..Default::default()
      },
      SearxngApiResult::default(),
    ];
    let mapped = map_results(
      SearchKind::Web,
      results
        .into_iter()
        .filter(|result| result.key(&options).is_some())
        .collect(),
    )
    .web
    .unwrap_or_default();
    assert_eq!(mapped.len(), 1);
    assert_eq!(
      mapped.first().map(|r| r.url.as_str()),
      Some("https://example.com")
    );
    assert!(
      mapped
        .first()
        .is_some_and(|r| r.position.is_none() && r.category.is_none())
    );
  }

  #[test]
  fn legacy_request_params_match_search_searxng_ts() {
    let mut config = config_with(Some("http://searxng.test"));
    config.searxng_engines = Some("wikipedia".to_string());
    config.searxng_categories = Some("general".to_string());
    let options = SearxngOptions {
      kind: SearchKind::Web,
      num_results: 50,
      tbs: Some("qdr:w".to_string()),
      lang: Some("fr".to_string()),
      safe: Some(true),
      include_domains: vec!["example.com".to_string()],
      exclude_domains: vec!["blocked.example".to_string()],
      legacy: true,
      ..SearxngOptions::default()
    };
    let params = search_params(&config, "rust", &options, 3);
    let names: Vec<&str> = params.iter().map(|(name, _)| *name).collect();
    assert_eq!(
      names,
      vec!["q", "language", "engines", "categories", "pageno", "format"]
    );
    let get = |name: &str| {
      params
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
    };
    assert_eq!(get("q"), Some("rust"));
    assert_eq!(get("engines"), Some("wikipedia"));
    assert_eq!(get("categories"), Some("general"));
    assert_eq!(get("pageno"), Some("3"));
    assert_eq!(get("format"), Some("json"));
    assert_eq!(get("language"), Some("fr"));
    assert_eq!(get("safesearch"), None);
    assert_eq!(get("max_results"), None);
    assert_eq!(get("include_domains"), None);
    assert_eq!(get("exclude_domains"), None);
    assert_eq!(get("time_range"), None);
  }

  async fn fixture_endpoint(
    respond: impl Fn(usize) -> (u16, String) + Send + Sync + 'static,
  ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&requests);
    let respond = std::sync::Arc::new(respond);
    tokio::spawn(async move {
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
        let first_line = request.lines().next().unwrap_or_default();
        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
        let url = url::Url::parse(&format!("http://localhost{path}")).expect("request url");
        let page: usize = url
          .query_pairs()
          .find_map(|(name, value)| (name == "pageno").then(|| value.parse().ok()).flatten())
          .unwrap_or(1);
        seen
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .push(request);
        let (status, body) = respond(page);
        let reason = if status == 200 { "OK" } else { "Error" };
        let reply = format!(
          "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
      }
    });
    (endpoint, requests)
  }

  #[tokio::test]
  async fn legacy_search_paginates_and_drops_missing_urls() {
    let (endpoint, requests) = fixture_endpoint(|page| {
      if page == 1 {
        let results: Vec<_> = (0..20)
          .map(|index| {
            serde_json::json!({
              "url": format!("https://example.com/{index}"),
              "title": format!("Result {index}"),
              "content": "Text"
            })
          })
          .collect();
        (200, serde_json::json!({"results": results}).to_string())
      } else {
        (
          200,
          serde_json::json!({"results": [
            {"url": "https://example.com/20", "title": "Result 20", "content": "Text"},
            {"url": "https://example.com/20", "title": "Duplicate", "content": "Text"},
            {"title": "Missing URL", "content": "Text"}
          ]})
          .to_string(),
        )
      }
    })
    .await;
    let config = config_with(Some(&endpoint));
    let results = searxng_search_legacy(
      &config,
      SearxngQuery {
        query: "rust".to_string(),
        options: SearxngOptions {
          num_results: 21,
          lang: Some("de".to_string()),
          timeout: Some(2_000),
          ..SearxngOptions::default()
        },
      },
    )
    .await;
    assert_eq!(results.len(), 21);
    assert_eq!(results[20].url, "https://example.com/20");
    let requests = requests.lock().unwrap_or_else(|error| error.into_inner());
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("language=de"), "{}", requests[0]);
    assert!(requests[0].contains("pageno=1"), "{}", requests[0]);
    assert!(requests[1].contains("pageno=2"), "{}", requests[1]);
    assert!(!requests[0].contains("safesearch"), "{}", requests[0]);
    assert!(!requests[0].contains("max_results"), "{}", requests[0]);
  }

  #[tokio::test]
  async fn legacy_search_returns_empty_on_missing_urls_and_provider_errors() {
    let legacy_fixture = include_str!("../tests/fixtures/searxng/legacy.json");
    let (endpoint, _) = fixture_endpoint(move |_| (200, legacy_fixture.to_string())).await;
    let config = config_with(Some(&endpoint));
    let results = searxng_search_legacy(
      &config,
      SearxngQuery {
        query: "rust".to_string(),
        options: SearxngOptions {
          num_results: 10,
          timeout: Some(2_000),
          ..SearxngOptions::default()
        },
      },
    )
    .await;
    assert_eq!(
      results
        .iter()
        .map(|result| result.url.as_str())
        .collect::<Vec<_>>(),
      vec!["https://example.com/a", "https://example.com/b"]
    );

    let (endpoint, _) = fixture_endpoint(|_| (500, "provider exploded".to_string())).await;
    let config = config_with(Some(&endpoint));
    let results = searxng_search_legacy(
      &config,
      SearxngQuery {
        query: "rust".to_string(),
        options: SearxngOptions {
          num_results: 5,
          timeout: Some(2_000),
          ..SearxngOptions::default()
        },
      },
    )
    .await;
    assert!(results.is_empty());

    let (endpoint, _) = fixture_endpoint(|_| (200, "not json".to_string())).await;
    let config = config_with(Some(&endpoint));
    let results = searxng_search_legacy(
      &config,
      SearxngQuery {
        query: "rust".to_string(),
        options: SearxngOptions {
          num_results: 5,
          timeout: Some(2_000),
          ..SearxngOptions::default()
        },
      },
    )
    .await;
    assert!(results.is_empty());
  }
}
