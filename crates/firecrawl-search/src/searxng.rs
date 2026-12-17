//! The SearXNG search backend, ported from
//! `apps/api/src/search/v2/searxng.ts`.
//!
//! The backend GETs `{SEARXNG_ENDPOINT}/search` with `format=json`, the
//! configured `engines`/`categories`, the `language` from the request and a
//! 1-based `pageno`, then reads `url`/`title`/`content` off each result
//! (SearXNG also emits a per-result `score`, which the original discards).
//! Pages of 20 results are fetched until the requested count is covered.
//! Any transport, status or parse failure is logged and answered with an
//! empty response, exactly like the original's try/catch.

use firecrawl_types::Config;
use serde::Deserialize;

use crate::response::{SearchResponse, WebSearchResult};

/// `resultsPerPage` in the original.
const RESULTS_PER_PAGE: u32 = 20;

/// Options accepted by the backend, from the `SearchOptions` interface.
/// `tbs`, `filter`, `country` and `location` are accepted but never sent:
/// SearXNG has no parameter for them (the original notes the same).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SearxngOptions {
  pub num_results: u32,
  pub tbs: Option<String>,
  pub filter: Option<String>,
  pub lang: Option<String>,
  pub country: Option<String>,
  pub location: Option<String>,
  pub safe: Option<bool>,
  pub page: Option<u32>,
}

/// The query handed to the backend: the built query plus its options.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SearxngQuery {
  pub query: String,
  pub options: SearxngOptions,
}

/// One raw entry of SearXNG's `results` array (`SearxngApiResult`).
#[derive(Debug, Deserialize)]
struct SearxngApiResult {
  url: Option<String>,
  title: Option<String>,
  content: Option<String>,
  /// Present in SearXNG's JSON but unused by the original; tolerated here.
  #[serde(default)]
  _score: Option<f64>,
}

/// SearXNG's JSON reply (`SearxngApiResponse`).
#[derive(Debug, Deserialize)]
struct SearxngApiResponse {
  results: Option<Vec<SearxngApiResult>>,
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

fn map_results(results: Vec<SearxngApiResult>) -> Vec<WebSearchResult> {
  results
    .into_iter()
    .map(|result| {
      WebSearchResult::new(
        result.url.unwrap_or_default(),
        result.title.unwrap_or_default(),
        result.content.unwrap_or_default(),
      )
    })
    .collect()
}

fn init_client() -> Option<reqwest::Client> {
  match reqwest::Client::builder().build() {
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
) -> Result<Vec<WebSearchResult>, reqwest::Error> {
  // Param order mirrors the original: q, language, engines, categories,
  // pageno, format, [safesearch]. Empty engines/categories are sent as
  // empty values, exactly like axios serializes `""`.
  let mut params: Vec<(&str, String)> = vec![
    ("q", query.to_string()),
    (
      "engines",
      config.searxng_engines.clone().unwrap_or_default(),
    ),
    (
      "categories",
      config.searxng_categories.clone().unwrap_or_default(),
    ),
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

  let response = client
    .get(url)
    .header(reqwest::header::CONTENT_TYPE, "application/json")
    .query(&params)
    .send()
    .await?
    .error_for_status()?;
  let data: SearxngApiResponse = response.json().await?;
  Ok(map_results(data.results.unwrap_or_default()))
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

  let mut web_results: Vec<WebSearchResult> = Vec::new();
  for page_offset in 0..pages_to_fetch(requested) {
    let page = start_page.saturating_add(page_offset);
    match fetch_page(&client, &url, config, &query.query, &query.options, page).await {
      Ok(page_results) => {
        if page_results.is_empty() {
          break;
        }
        web_results.extend(page_results);
        if web_results.len() >= requested_size {
          break;
        }
      }
      Err(error) => {
        tracing::error!(%error, "There was an error searching for content");
        return empty;
      }
    }
  }

  if web_results.is_empty() {
    empty
  } else {
    web_results.truncate(requested_size);
    SearchResponse::with_web(web_results)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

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
  fn maps_raw_results_onto_web_results() {
    let mapped = map_results(vec![
      SearxngApiResult {
        url: Some("https://example.com".to_string()),
        title: Some("Example".to_string()),
        content: Some("An example page.".to_string()),
        _score: Some(1.5),
      },
      SearxngApiResult {
        url: None,
        title: None,
        content: None,
        _score: None,
      },
    ]);
    assert_eq!(mapped.len(), 2);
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
}
