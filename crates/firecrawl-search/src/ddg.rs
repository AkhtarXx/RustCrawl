//! The DuckDuckGo search backend, ported from
//! `apps/api/src/search/v2/ddgsearch.ts`.
//!
//! It scrapes DuckDuckGo's no-JavaScript SERP: the first page GETs
//! `https://html.duckduckgo.com/html?{q,kp,kl,df}` and further pages POST
//! the `Next` button's form back to the same endpoint. Results are read
//! off `.result.web-result` blocks (`.result__a` title link +
//! `.result__snippet`), their `uddg=` redirect wrappers unwrapped, and
//! deduplicated across pages until the requested count is covered.
//!
//! Rate limiting and the anti-bot interstitial answer with an empty
//! response: the original throws `DDGRateLimitError` / `DDGAntiBotError`,
//! which `search/v2/index.ts` catches and turns into `{}`.

use std::collections::HashSet;
use std::time::Duration;

use kuchikiki::NodeRef;
use kuchikiki::iter::NodeIterator;
use kuchikiki::traits::TendrilSink;
use rand::seq::IndexedRandom;

use crate::response::{SearchResponse, WebSearchResult};

/// The no-JavaScript SERP endpoint ddgSearch GETs and POSTs.
const HTML_ENDPOINT: &str = "https://html.duckduckgo.com/html";

/// The rotating user agents of ddgsearch.ts's `USER_AGENTS`, in order.
const USER_AGENTS: &[&str] = &[
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/119.0.0.0 Safari/537.36",
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Safari/605.1.15",
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:120.0) Gecko/20100101 Firefox/120.0",
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:120.0) Gecko/20100101 Firefox/120.0",
  "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
];

/// The first `USER_AGENTS` entry, for when the chooser has nothing to
/// choose from (the list is never empty).
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// How many times the anti-bot interstitial is retried before giving up:
/// the original's `antiBotRetries++ > 3` allows four retries.
const MAX_ANTI_BOT_RETRIES: u32 = 4;

/// The pause between pages, from the original's `setTimeout(resolve, 1000)`.
const PAGE_SLEEP: Duration = Duration::from_millis(1000);

/// Options ddgSearch accepts, from its `SearchOptions` interface. `proxy`
/// is accepted by the original but never used, so this port omits it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DdgOptions {
  pub num_results: u32,
  pub tbs: Option<String>,
  pub lang: Option<String>,
  pub country: Option<String>,
  pub location: Option<String>,
  /// `config.TEST_SUITE_SELF_HOSTED`, which switches the anti-bot dead end
  /// into the dummy test page.
  pub test_suite_self_hosted: bool,
  /// Per-request timeout in milliseconds (`timeout = 5000` default).
  pub timeout: u64,
  /// Test seam: override the DuckDuckGo HTML endpoint with a local fixture.
  pub endpoint: Option<String>,
  /// Test seam: override the one-second pause between SERP pages.
  pub page_sleep_ms: Option<u64>,
}

/// Why a page fetch did not produce HTML.
#[derive(Debug)]
enum FetchError {
  /// HTTP 429: DuckDuckGo rate limiting.
  RateLimit,
  /// Any transport or decoding failure.
  Transport(String),
}

const DDG_MIN_OPEN_DATE: &str = "1970-01-01";

/// `DdgDateFilter` from `search/v2/ddgsearch.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DdgDateFilter {
  None,
  Range(String),
  Empty,
}

fn parse_ddg_cdr_date(raw: &str) -> Option<String> {
  let mut parts = raw.split('/');
  let month_raw = parts.next()?;
  let day_raw = parts.next()?;
  let year_raw = parts.next()?;
  if parts.next().is_some()
    || !(1..=2).contains(&month_raw.len())
    || !(1..=2).contains(&day_raw.len())
    || year_raw.len() != 4
    || !month_raw.bytes().all(|b| b.is_ascii_digit())
    || !day_raw.bytes().all(|b| b.is_ascii_digit())
    || !year_raw.bytes().all(|b| b.is_ascii_digit())
  {
    return None;
  }
  let month = month_raw.parse::<u32>().ok()?;
  let day = day_raw.parse::<u32>().ok()?;
  let year = year_raw.parse::<i32>().ok()?;
  if year < 1000 {
    return None;
  }
  let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
  Some(date.format("%Y-%m-%d").to_string())
}

/// `formatDdgDateFilter` from `search/v2/ddgsearch.ts`, with an injectable
/// "now" for deterministic open-ended ranges.
pub(crate) fn format_ddg_date_filter(tbs: Option<&str>, now: chrono::NaiveDate) -> DdgDateFilter {
  let Some(tbs) = tbs else {
    return DdgDateFilter::None;
  };
  if is_df_tbs(tbs) {
    return DdgDateFilter::Range(tbs.to_string());
  }
  let parts: Vec<&str> = tbs.split(',').collect();
  if !parts.contains(&"cdr:1") {
    return DdgDateFilter::None;
  }
  let field = |name: &str| {
    let prefix = format!("{name}:");
    parts.iter().find_map(|part| part.strip_prefix(&prefix))
  };
  let raw_min = field("cd_min");
  let raw_max = field("cd_max");
  let has_min = raw_min.is_some_and(|value| !value.is_empty());
  let has_max = raw_max.is_some_and(|value| !value.is_empty());
  if !has_min && !has_max {
    return DdgDateFilter::None;
  }
  let parsed_min = has_min.then(|| parse_ddg_cdr_date(raw_min.unwrap_or_default()));
  let parsed_max = has_max.then(|| parse_ddg_cdr_date(raw_max.unwrap_or_default()));
  if parsed_min.as_ref().is_some_and(Option::is_none)
    || parsed_max.as_ref().is_some_and(Option::is_none)
  {
    return DdgDateFilter::None;
  }
  let from = parsed_min
    .flatten()
    .unwrap_or_else(|| DDG_MIN_OPEN_DATE.to_string());
  let to = parsed_max
    .flatten()
    .unwrap_or_else(|| now.format("%Y-%m-%d").to_string());
  if from <= to {
    DdgDateFilter::Range(format!("{from}..{to}"))
  } else {
    DdgDateFilter::Empty
  }
}

/// The query string of the first page, from the original's `params`:
/// `q`, `kp: 1`, the region `kl`, and the `df` date filter.
fn first_page_params_at(
  term: &str,
  options: &DdgOptions,
  now: chrono::NaiveDate,
) -> Vec<(String, String)> {
  let mut params: Vec<(String, String)> = vec![
    ("q".to_string(), term.to_string()),
    ("kp".to_string(), "1".to_string()),
  ];
  if let Some(location) = options.location.as_deref() {
    params.push(("kl".to_string(), location.to_string()));
  } else {
    let country = options.country.as_deref().unwrap_or("us");
    let lang = options.lang.as_deref().unwrap_or("en");
    params.push((
      "kl".to_string(),
      format!("{}-{}", country.to_lowercase(), lang.to_lowercase()),
    ));
  }
  if let DdgDateFilter::Range(range) = format_ddg_date_filter(options.tbs.as_deref(), now) {
    params.push(("df".to_string(), range));
  }
  params
}

#[cfg(test)]
fn first_page_params(term: &str, options: &DdgOptions) -> Vec<(String, String)> {
  first_page_params_at(term, options, chrono::Utc::now().date_naive())
}

/// The original's guard: `["d", "w", "m", "y"].includes(tbs) || tbs.includes("..")`.
fn is_df_tbs(tbs: &str) -> bool {
  matches!(tbs, "d" | "w" | "m" | "y") || tbs.contains("..")
}

/// URL-encode parameter pairs like `URLSearchParams.toString()`.
fn encode_form(params: &[(String, String)]) -> String {
  let mut serializer = url::form_urlencoded::Serializer::new(String::new());
  for (name, value) in params {
    serializer.append_pair(name, value);
  }
  serializer.finish()
}

fn init_client() -> Option<reqwest::Client> {
  match reqwest::Client::builder().build() {
    Ok(client) => Some(client),
    Err(error) => {
      tracing::error!(%error, "DuckDuckGo search error");
      None
    }
  }
}

/// Fetch one SERP page: the first page GETs the query string, later pages
/// POST the `Next` form. Mirrors the original's undici fetch headers.
async fn fetch_page(
  client: &reqwest::Client,
  endpoint: &str,
  first_page: bool,
  params: &[(String, String)],
  user_agent: &str,
  timeout: u64,
) -> Result<String, FetchError> {
  let mut request = if first_page {
    client.get(format!("{endpoint}?{}", encode_form(params)))
  } else {
    client
      .post(endpoint)
      .header(
        reqwest::header::CONTENT_TYPE,
        "application/x-www-form-urlencoded",
      )
      .body(encode_form(params))
  };
  request = request
    .header(reqwest::header::USER_AGENT, user_agent)
    .header(
      reqwest::header::ACCEPT,
      "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    )
    .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.5")
    .header("Upgrade-Insecure-Requests", "1")
    .timeout(Duration::from_millis(timeout));
  let response = request
    .send()
    .await
    .map_err(|error| FetchError::Transport(error.to_string()))?;
  if response.status().as_u16() == 429 {
    return Err(FetchError::RateLimit);
  }
  response
    .text()
    .await
    .map_err(|error| FetchError::Transport(error.to_string()))
}

/// `cleanUrl`: unwrap the `uddg=` redirect target DuckDuckGo wraps organic
/// results in; anything else passes through untouched. `URLSearchParams.get`
/// decodes the query value once, then the original calls
/// `decodeURIComponent` on that already-decoded value.
fn clean_url(href: &str) -> String {
  if !href.contains("uddg=") {
    return href.to_string();
  }
  let Ok(base) = url::Url::parse("https://duckduckgo.com") else {
    return href.to_string();
  };
  let Ok(parsed) = base.join(href) else {
    return href.to_string();
  };
  let Some(uddg) = parsed
    .query_pairs()
    .find_map(|(name, value)| (name == "uddg").then(|| value.into_owned()))
  else {
    return href.to_string();
  };
  if uddg.is_empty() {
    return href.to_string();
  }
  decode_uri_component(&uddg)
}

/// `decodeURIComponent` semantics: percent escapes are decoded, but `+`
/// stays a literal plus.
fn decode_uri_component(value: &str) -> String {
  let mut out: Vec<u8> = Vec::with_capacity(value.len());
  let mut chars = value.chars();
  let mut buffer = [0u8; 4];
  while let Some(c) = chars.next() {
    match c {
      '%' => {
        let high = chars.next();
        let low = chars.next();
        let byte = high
          .and_then(|h| h.to_digit(16))
          .zip(low.and_then(|l| l.to_digit(16)))
          .and_then(|(h, l)| h.checked_mul(16)?.checked_add(l))
          .and_then(|v| u8::try_from(v).ok());
        match byte {
          Some(byte) => out.push(byte),
          None => {
            // Not a valid escape: the `%` and whatever followed it
            // survive literally, so the consumed characters are put back.
            out.push(b'%');
            for consumed in [high, low].into_iter().flatten() {
              out.extend_from_slice(consumed.encode_utf8(&mut buffer).as_bytes());
            }
          }
        }
      }
      c => {
        out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
      }
    }
  }
  String::from_utf8_lossy(&out).into_owned()
}

/// `extractResults`: the anti-bot interstitial is an error, each
/// `.result.web-result` block needs both a title link and a snippet, and
/// URLs are deduplicated across pages through `seen_urls`.
fn extract_results(
  document: &NodeRef,
  seen_urls: &mut HashSet<String>,
) -> Result<Vec<WebSearchResult>, ()> {
  if document
    .select(".anomaly-modal__modal")
    .ok()
    .is_some_and(|mut found| found.next().is_some())
  {
    return Err(());
  }

  let mut results = Vec::new();
  let Ok(blocks) = document.select(".result.web-result") else {
    return Ok(results);
  };
  for block in blocks {
    let title_link = block
      .as_node()
      .select(".result__a")
      .ok()
      .and_then(|mut found| found.next());
    let snippet = block
      .as_node()
      .select(".result__snippet")
      .ok()
      .and_then(|mut found| found.next());
    let (Some(title_link), Some(snippet)) = (title_link, snippet) else {
      continue;
    };

    let attributes = title_link.attributes.borrow();
    let raw_url = attributes.get("href").map(str::trim).unwrap_or_default();
    let title_text = title_link.text_contents();
    let snippet_text = snippet.text_contents();
    let title = title_text.trim();
    let description = snippet_text.trim();
    if raw_url.is_empty() || title.is_empty() || description.is_empty() {
      continue;
    }

    let url = clean_url(raw_url);
    if seen_urls.insert(url.clone()) {
      results.push(WebSearchResult::new(
        url,
        title.to_string(),
        description.to_string(),
      ));
    }
  }
  Ok(results)
}

/// `getNextPageData`: the `Next` submit button's form, reduced to its
/// input name/value pairs.
fn next_page_form_data(document: &NodeRef) -> Option<Vec<(String, String)>> {
  let submit = document
    .select("input[type=\"submit\"][class=\"btn btn--alt\"][value=\"Next\"]")
    .ok()?
    .next()?;
  let form = submit
    .as_node()
    .ancestors()
    .elements()
    .find(|element| element.name.local.as_ref().eq_ignore_ascii_case("form"))?;
  let mut data: Vec<(String, String)> = Vec::new();
  for input in form.as_node().descendants().elements() {
    if !input.name.local.as_ref().eq_ignore_ascii_case("input") {
      continue;
    }
    let attributes = input.attributes.borrow();
    let Some(name) = attributes.get("name") else {
      continue;
    };
    // `value !== null`: a present-but-empty value still counts.
    if let Some(value) = attributes.get("value") {
      data.push((name.to_string(), value.to_string()));
    }
  }
  Some(data)
}

/// The anti-bot dead end: the original throws `DDGAntiBotError`, which the
/// dispatcher catches into an empty response — except under
/// `TEST_SUITE_SELF_HOSTED`, where a dummy page keeps the test suite
/// moving.
fn anti_bot_response(options: &DdgOptions) -> SearchResponse {
  if options.test_suite_self_hosted {
    tracing::warn!(
      "DuckDuckGo: Blocked by anti-bot measures, returning dummy page for test suite..."
    );
    let mut result = WebSearchResult::new(
      "https://example.com".to_string(),
      "DDG Anti-Bot Test Page".to_string(),
      "DDG Anti-Bot triggered, returning dummy page for test suite".to_string(),
    );
    result.position = Some(1);
    result.category = Some("web".to_string());
    result.html = Some("<html><body><h1>Hello, World!</h1></body></html>".to_string());
    result.raw_html = Some(
      "<html><head><title>Hello!</title></head><body><h1>Hello, World!</h1></body></html>"
        .to_string(),
    );
    result.links = Some(Vec::new());
    return SearchResponse::with_web(vec![result]);
  }
  tracing::error!("DuckDuckGo: Blocked by anti-bot measures");
  SearchResponse::default()
}

/// Runs one DuckDuckGo search, ported from `ddgSearch`. Never fails: every
/// terminal error of the original is thrown upward and caught by
/// `search/v2/index.ts`, which answers `{}` — this backend logs and
/// returns the same empty response itself.
pub(crate) async fn ddg_search(term: &str, options: &DdgOptions) -> SearchResponse {
  let empty = SearchResponse::default();
  let now = chrono::Utc::now().date_naive();
  let date_filter = format_ddg_date_filter(options.tbs.as_deref(), now);
  // `formatDdgDateFilter` returns `empty` for a valid date range outside the
  // supported span; the original returns `{}` without querying DuckDuckGo.
  if date_filter == DdgDateFilter::Empty {
    return empty;
  }
  let Some(client) = init_client() else {
    return empty;
  };
  let endpoint = options.endpoint.as_deref().unwrap_or(HTML_ENDPOINT);
  let requested = usize::try_from(options.num_results).unwrap_or(usize::MAX);
  // Scoped so the !Send ThreadRng temporary drops before the first await:
  // execute_search requires the backend futures to be Send.
  let user_agent = USER_AGENTS
    .choose(&mut rand::rng())
    .copied()
    .unwrap_or(DEFAULT_USER_AGENT);

  let mut results: Vec<WebSearchResult> = Vec::new();
  let mut seen_urls: HashSet<String> = HashSet::new();
  let mut first_page = true;
  let mut next_page_data: Option<Vec<(String, String)>> =
    Some(first_page_params_at(term, options, now));
  let mut anti_bot_retries: u32 = 0;
  let page_sleep = options
    .page_sleep_ms
    .map(Duration::from_millis)
    .unwrap_or(PAGE_SLEEP);

  loop {
    if results.len() >= requested {
      break;
    }
    let Some(params) = next_page_data.clone() else {
      break;
    };

    match fetch_page(
      &client,
      endpoint,
      first_page,
      &params,
      user_agent,
      options.timeout,
    )
    .await
    {
      Err(FetchError::RateLimit) => {
        // `if (results.length > 0) break; throw new DDGRateLimitError(...)`.
        if !results.is_empty() {
          break;
        }
        tracing::warn!("DuckDuckGo: Too many requests, try again later.");
        return empty;
      }
      Err(FetchError::Transport(error)) => {
        tracing::error!(%error, %term, "DuckDuckGo search error");
        return empty;
      }
      Ok(html) => {
        let document = kuchikiki::parse_html().one(html).document_node;
        match extract_results(&document, &mut seen_urls) {
          Err(()) => {
            anti_bot_retries = anti_bot_retries.saturating_add(1);
            if anti_bot_retries > MAX_ANTI_BOT_RETRIES {
              return anti_bot_response(options);
            }
            tracing::warn!(
              attempt = anti_bot_retries,
              %term,
              "DuckDuckGo: Encountered anti-bot measures, retrying..."
            );
          }
          Ok(new_results) => {
            first_page = false;
            anti_bot_retries = 0;
            let page_was_empty = new_results.is_empty();
            results.extend(new_results);
            if page_was_empty {
              break;
            }
            next_page_data = next_page_form_data(&document);
          }
        }
      }
    }

    tokio::time::sleep(page_sleep).await;
  }

  if results.is_empty() {
    tracing::warn!(%term, "DuckDuckGo: No results found");
    return empty;
  }
  results.truncate(requested);
  SearchResponse::with_web(results)
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
  };

  #[test]
  fn first_page_params_mirror_the_original() {
    let options = DdgOptions {
      tbs: Some("w".to_string()),
      lang: Some("en".to_string()),
      country: Some("us".to_string()),
      location: None,
      ..DdgOptions::default()
    };
    let params = first_page_params("firecrawl", &options);
    assert_eq!(
      params,
      vec![
        ("q".to_string(), "firecrawl".to_string()),
        ("kp".to_string(), "1".to_string()),
        ("kl".to_string(), "us-en".to_string()),
        ("df".to_string(), "w".to_string()),
      ]
    );

    // `location` wins over the country/lang pair.
    let located = DdgOptions {
      location: Some("de-de".to_string()),
      ..options.clone()
    };
    let params = first_page_params("firecrawl", &located);
    assert!(
      params
        .iter()
        .any(|(name, value)| name == "kl" && value == "de-de")
    );
  }

  #[test]
  fn date_filter_matches_the_upstream_cases() {
    let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).expect("fixed date");
    assert_eq!(
      format_ddg_date_filter(Some("d"), now),
      DdgDateFilter::Range("d".into())
    );
    assert_eq!(
      format_ddg_date_filter(Some("w"), now),
      DdgDateFilter::Range("w".into())
    );
    assert_eq!(
      format_ddg_date_filter(Some("2024-01-01..2024-12-31"), now),
      DdgDateFilter::Range("2024-01-01..2024-12-31".into())
    );
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1,cd_min:01/05/2024,cd_max:12/31/2024"), now),
      DdgDateFilter::Range("2024-01-05..2024-12-31".into())
    );
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1,cd_min:01/01/2026"), now),
      DdgDateFilter::Range("2026-01-01..2026-12-16".into())
    );
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1,cd_max:06/30/2025"), now),
      DdgDateFilter::Range("1970-01-01..2025-06-30".into())
    );
    assert_eq!(format_ddg_date_filter(None, now), DdgDateFilter::None);
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1"), now),
      DdgDateFilter::None
    );
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1,cd_min:02/29/2025,cd_max:12/31/2025"), now),
      DdgDateFilter::None
    );
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1,cd_min:01/01/2027"), now),
      DdgDateFilter::Empty
    );
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1,cd_max:12/31/1969"), now),
      DdgDateFilter::Empty
    );
    assert_eq!(
      format_ddg_date_filter(Some("cdr:1,cd_min:12/31/2025,cd_max:01/01/2025"), now),
      DdgDateFilter::Empty
    );
    assert_eq!(
      format_ddg_date_filter(Some("qdr:w"), now),
      DdgDateFilter::None
    );
    assert!(is_df_tbs("d"));
    assert!(is_df_tbs("y"));
    assert!(is_df_tbs("w..2026-01-01"));
    assert!(!is_df_tbs("qdr:w"));
    assert!(!is_df_tbs(""));
  }

  #[test]
  fn forms_encode_like_urlsearchparams() {
    let encoded = encode_form(&[
      ("q".to_string(), "firecrawl rust".to_string()),
      ("kp".to_string(), "1".to_string()),
    ]);
    assert_eq!(encoded, "q=firecrawl+rust&kp=1");
  }

  #[test]
  fn clean_url_unwraps_uddg_redirects() {
    assert_eq!(
      clean_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&rut=abc"),
      "https://example.com/a"
    );
    assert_eq!(
      clean_url("https://duckduckgo.com/l/?uddg=https%3A%2F%2Ffirecrawl.dev%2F"),
      "https://firecrawl.dev/"
    );
    // URLSearchParams decodes once and decodeURIComponent decodes again.
    assert_eq!(
      clean_url("//duckduckgo.com/l/?uddg=https%253A%252F%252Fdouble.example%252Fpath"),
      "https://double.example/path"
    );
    // No wrapper: pass the href through.
    assert_eq!(
      clean_url("https://example.com/direct"),
      "https://example.com/direct"
    );
  }

  #[test]
  fn decode_uri_component_keeps_plus_and_invalid_escapes_literal() {
    assert_eq!(
      decode_uri_component("https%3A%2F%2Fexample.com%2F"),
      "https://example.com/"
    );
    assert_eq!(decode_uri_component("a+b%21"), "a+b!");
    // Invalid escapes survive literally.
    assert_eq!(decode_uri_component("100%"), "100%");
    assert_eq!(decode_uri_component("%zz"), "%zz");
    // Multi-byte UTF-8 survives.
    assert_eq!(decode_uri_component("caf%C3%A9"), "café");
  }

  /// Saved `html.duckduckgo.com/html` normal results page.
  const SERP_FIXTURE: &str = include_str!("../tests/fixtures/ddg/normal.html");
  const EMPTY_FIXTURE: &str = include_str!("../tests/fixtures/ddg/empty.html");
  const MALFORMED_FIXTURE: &str = include_str!("../tests/fixtures/ddg/malformed.html");
  const ANTIBOT_FIXTURE: &str = include_str!("../tests/fixtures/ddg/antibot.html");

  #[test]
  fn saved_normal_payload_is_extracted_and_deduplicated() {
    let document = kuchikiki::parse_html()
      .one(SERP_FIXTURE.to_string())
      .document_node;
    let mut seen = HashSet::new();
    let results = extract_results(&document, &mut seen).expect("no anti-bot modal");
    assert_eq!(
      results,
      vec![
        WebSearchResult::new(
          "https://example.com/a".to_string(),
          "Example - a".to_string(),
          "First result snippet text".to_string(),
        ),
        WebSearchResult::new(
          "https://firecrawl.dev/".to_string(),
          "Firecrawl".to_string(),
          "Second result snippet text".to_string(),
        ),
        WebSearchResult::new(
          "https://double.example/path".to_string(),
          "Double encoded".to_string(),
          "Double encoded redirect target".to_string(),
        ),
      ]
    );
  }

  #[test]
  fn saved_empty_and_malformed_payloads_fall_back_cleanly() {
    let empty = kuchikiki::parse_html()
      .one(EMPTY_FIXTURE.to_string())
      .document_node;
    let mut seen = HashSet::new();
    assert!(
      extract_results(&empty, &mut seen)
        .expect("empty page is not anti-bot")
        .is_empty()
    );
    assert!(next_page_form_data(&empty).is_none());

    let malformed = kuchikiki::parse_html()
      .one(MALFORMED_FIXTURE.to_string())
      .document_node;
    let mut seen = HashSet::new();
    let results = extract_results(&malformed, &mut seen).expect("no anti-bot modal");
    assert_eq!(
      results,
      vec![WebSearchResult::new(
        "https://valid.example/ok".to_string(),
        "Valid result".to_string(),
        "Kept despite malformed neighbours".to_string(),
      )]
    );
    assert!(next_page_form_data(&malformed).is_none());

    let antibot = kuchikiki::parse_html()
      .one(ANTIBOT_FIXTURE.to_string())
      .document_node;
    assert!(extract_results(&antibot, &mut HashSet::new()).is_err());
  }

  #[test]
  fn next_page_form_data_captures_the_next_form() {
    let document = kuchikiki::parse_html()
      .one(SERP_FIXTURE.to_string())
      .document_node;
    let data = next_page_form_data(&document).expect("the fixture has a next form");
    assert_eq!(
      data,
      vec![
        ("s".to_string(), "40".to_string()),
        ("dc".to_string(), "20".to_string()),
        ("x".to_string(), String::new()),
      ]
    );
  }

  #[test]
  fn the_anomaly_modal_signals_the_anti_bot_wall() {
    let html = r#"<html><body><div class="anomaly-modal__modal">If this persists, please let us know</div></body></html>"#;
    let document = kuchikiki::parse_html().one(html.to_string()).document_node;
    let mut seen = HashSet::new();
    assert!(extract_results(&document, &mut seen).is_err());
  }

  #[test]
  fn the_test_suite_dummy_page_is_only_for_the_test_suite() {
    let plain = anti_bot_response(&DdgOptions::default());
    assert_eq!(plain, SearchResponse::default());

    let dummy = anti_bot_response(&DdgOptions {
      test_suite_self_hosted: true,
      ..DdgOptions::default()
    });
    let web = dummy.web.expect("the dummy response has a web group");
    assert_eq!(web.len(), 1);
    assert_eq!(
      web.first().map(|result| result.url.as_str()),
      Some("https://example.com")
    );
    assert_eq!(web.first().and_then(|result| result.position), Some(1));
  }

  async fn fixture_server(
    status: u16,
    body: &'static str,
  ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let task = tokio::spawn(async move {
      while let Ok((mut stream, _)) = listener.accept().await {
        seen.fetch_add(1, Ordering::SeqCst);
        let mut buffer = [0_u8; 4096];
        let _ = stream.read(&mut buffer).await;
        let reason = if status == 200 { "OK" } else { "Error" };
        let reply = format!(
          "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
      }
    });
    (endpoint, count, task)
  }

  fn fixture_options(endpoint: String) -> DdgOptions {
    DdgOptions {
      num_results: 2,
      lang: Some("en".into()),
      country: Some("us".into()),
      timeout: 1_000,
      endpoint: Some(endpoint),
      page_sleep_ms: Some(0),
      ..DdgOptions::default()
    }
  }

  #[tokio::test]
  async fn ddg_search_uses_saved_payloads_through_the_fixture_endpoint() {
    let (endpoint, requests, task) = fixture_server(200, SERP_FIXTURE).await;
    let response = ddg_search("firecrawl", &fixture_options(endpoint)).await;
    let web = response.web.expect("web group");
    assert_eq!(web.len(), 2);
    assert_eq!(web[0].url, "https://example.com/a");
    assert_eq!(web[1].url, "https://firecrawl.dev/");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    task.abort();

    let (endpoint, _, task) = fixture_server(200, EMPTY_FIXTURE).await;
    let response = ddg_search("firecrawl", &fixture_options(endpoint)).await;
    assert_eq!(response, SearchResponse::default());
    task.abort();

    let (endpoint, _, task) = fixture_server(200, MALFORMED_FIXTURE).await;
    let mut options = fixture_options(endpoint);
    options.num_results = 5;
    let response = ddg_search("firecrawl", &options).await;
    let web = response.web.expect("web group");
    assert_eq!(web.len(), 1);
    assert_eq!(web[0].url, "https://valid.example/ok");
    task.abort();

    let (endpoint, _, task) = fixture_server(429, "Too Many Requests").await;
    let response = ddg_search("firecrawl", &fixture_options(endpoint)).await;
    assert_eq!(response, SearchResponse::default());
    task.abort();
  }

  #[tokio::test]
  async fn ddg_search_retries_anti_bot_and_uses_the_test_suite_fallback() {
    let (endpoint, requests, task) = fixture_server(200, ANTIBOT_FIXTURE).await;
    let mut options = fixture_options(endpoint);
    options.test_suite_self_hosted = true;
    let response = ddg_search("firecrawl", &options).await;
    let web = response.web.expect("dummy web group");
    assert_eq!(web.len(), 1);
    assert_eq!(web[0].url, "https://example.com");
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    task.abort();
  }

  #[tokio::test]
  async fn empty_translated_date_range_does_not_query_duckduckgo() {
    let (endpoint, requests, task) = fixture_server(200, SERP_FIXTURE).await;
    let mut options = fixture_options(endpoint);
    options.tbs = Some("cdr:1,cd_min:01/01/2999".into());
    let response = ddg_search("firecrawl", &options).await;
    assert_eq!(response, SearchResponse::default());
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    task.abort();
  }
}
