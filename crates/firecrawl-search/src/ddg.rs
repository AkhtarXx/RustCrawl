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
}

/// Why a page fetch did not produce HTML.
#[derive(Debug)]
enum FetchError {
  /// HTTP 429: DuckDuckGo rate limiting.
  RateLimit,
  /// Any transport or decoding failure.
  Transport(String),
}

/// The query string of the first page, from the original's `params`:
/// `q`, `kp: 1`, the region `kl`, and the `df` date filter.
fn first_page_params(term: &str, options: &DdgOptions) -> Vec<(String, String)> {
  let mut params: Vec<(String, String)> = vec![
    ("q".to_string(), term.to_string()),
    ("kp".to_string(), "1".to_string()),
  ];
  if let Some(location) = options.location.as_deref() {
    params.push(("kl".to_string(), location.to_string()));
  } else if let (Some(country), Some(lang)) = (options.country.as_deref(), options.lang.as_deref())
  {
    params.push((
      "kl".to_string(),
      format!("{}-{}", country.to_lowercase(), lang.to_lowercase()),
    ));
  }
  if let Some(tbs) = options.tbs.as_deref()
    && let Some(range) = ddg_date_filter(tbs)
  {
    params.push(("df".to_string(), range));
  }
  params
}

fn ddg_date_filter(tbs: &str) -> Option<String> {
  if is_df_tbs(tbs) {
    return Some(tbs.to_string());
  }
  if !tbs.split(',').any(|s| s == "cdr:1") {
    return None;
  }
  let field = |key: &str| {
    tbs
      .split(',')
      .find_map(|s| s.strip_prefix(key))
      .filter(|s| !s.is_empty())
  };
  let (start, end) = (field("cd_min:"), field("cd_max:"));
  if start.is_none() && end.is_none() {
    return None;
  }
  let date = |s: &str| chrono::NaiveDate::parse_from_str(s, "%m/%d/%Y").ok();
  let from = date(start.unwrap_or("01/01/1970"))?;
  let to = match end {
    Some(v) => date(v)?,
    None => chrono::Utc::now().date_naive(),
  };
  (from <= to).then(|| format!("{from}..{to}"))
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
  first_page: bool,
  params: &[(String, String)],
  user_agent: &str,
  timeout: u64,
) -> Result<String, FetchError> {
  let mut request = if first_page {
    client.get(format!("{HTML_ENDPOINT}?{}", encode_form(params)))
  } else {
    client
      .post(HTML_ENDPOINT)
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
/// results in; anything else passes through untouched.
fn clean_url(href: &str) -> String {
  let Some(tail) = href.split("uddg=").nth(1) else {
    return href.to_string();
  };
  let value = tail.split('&').next().unwrap_or_default();
  percent_decode(value)
}

/// Percent-decoding with `URLSearchParams` semantics (`+` decodes to a
/// space); invalid escapes are kept literally.
fn percent_decode(value: &str) -> String {
  let mut out: Vec<u8> = Vec::with_capacity(value.len());
  let mut chars = value.chars();
  let mut buffer = [0u8; 4];
  while let Some(c) = chars.next() {
    match c {
      '+' => out.push(b' '),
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
  let Some(client) = init_client() else {
    return empty;
  };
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
  let mut next_page_data: Option<Vec<(String, String)>> = Some(first_page_params(term, options));
  let mut anti_bot_retries: u32 = 0;

  loop {
    if results.len() >= requested {
      break;
    }
    let Some(params) = next_page_data.clone() else {
      break;
    };

    match fetch_page(&client, first_page, &params, user_agent, options.timeout).await {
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

    tokio::time::sleep(PAGE_SLEEP).await;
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
  fn only_known_date_filters_become_df() {
    assert_eq!(
      ddg_date_filter("cdr:1,cd_min:01/02/2024,cd_max:02/29/2024").as_deref(),
      Some("2024-01-02..2024-02-29")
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
    // No wrapper: pass the href through.
    assert_eq!(
      clean_url("https://example.com/direct"),
      "https://example.com/direct"
    );
  }

  #[test]
  fn percent_decode_handles_searchparams_semantics() {
    assert_eq!(
      percent_decode("https%3A%2F%2Fexample.com%2F"),
      "https://example.com/"
    );
    // `+` decodes to a space, like URLSearchParams.
    assert_eq!(percent_decode("a+b%21"), "a b!");
    // Invalid escapes survive literally.
    assert_eq!(percent_decode("100%"), "100%");
    assert_eq!(percent_decode("%zz"), "%zz");
    // Multi-byte UTF-8 survives.
    assert_eq!(percent_decode("caf%C3%A9"), "café");
  }

  /// A trimmed-down `html.duckduckgo.com/html` results page.
  const SERP_FIXTURE: &str = r##"<html><body>
    <div class="result web-result">
      <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&amp;rut=1">Example - a</a>
      <a class="result__snippet" href="#">First result snippet text</a>
    </div>
    <div class="result web-result">
      <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Ffirecrawl.dev%2F&amp;rut=2">Firecrawl</a>
      <a class="result__snippet" href="#">Second result snippet text</a>
    </div>
    <div class="result web-result">
      <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&amp;rut=3">Duplicate</a>
      <a class="result__snippet" href="#">A duplicate URL that dedupe drops</a>
    </div>
    <div class="result web-result">
      <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fno-snippet.dev%2F">No snippet here</a>
    </div>
    <form class="result--more" method="post" action="/html">
      <input type="hidden" name="s" value="40">
      <input type="hidden" name="dc" value="20">
      <input type="hidden" name="x" value="">
      <input type="submit" class="btn btn--alt" value="Next">
    </form>
  </body></html>"##;

  #[test]
  fn results_are_extracted_and_deduplicated() {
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
      ]
    );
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
}
