//! `POST /v2/search`, ported from `controllers/v2/search.ts` with the
//! per-result scraping of `search/scrape.ts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::response::{IntoResponse, Json, Response};
use firecrawl_scrape::internal::InternalOptions;
use firecrawl_search::SearchRequest;
use firecrawl_types::ScrapeOptions;
use firecrawl_types::options::ValidationIssue;
use futures::StreamExt;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::controllers::validate_scrape_options;
use crate::country::{ClientIp, check_country};
use crate::middleware::{ApiError, AppJson};
use crate::state::{AppState, TEAM_ID};

/// Result pages scraped at once. The original starts them all together; a
/// single process is kinder to its memory with a bound.
const SCRAPE_CONCURRENCY: usize = 10;

pub async fn search_controller(
  State(state): State<Arc<AppState>>,
  ip: ClientIp,
  AppJson(mut body): AppJson<Value>,
) -> Result<Response, ApiError> {
  check_country(&state, &ip, &body)?;
  validate_search_wire(&mut body)?;
  let mut request: SearchRequest = match serde_json::from_value(body) {
    Ok(request) => request,
    Err(error) => {
      return Err(ApiError::Validation {
        issues: vec![ValidationIssue::custom(vec![], error.to_string())],
      });
    }
  };
  if let Some(options) = request.scrape_options.as_mut() {
    validate_scrape_options(options)?;
    options.apply_request_transforms();
  }

  let started = Instant::now();
  let response = firecrawl_search::search(&state.config, &request)
    .await
    .map_err(ApiError::from)?;
  let mut data = serde_json::to_value(&response).map_err(|error| ApiError::Internal {
    message: error.to_string(),
  })?;
  if let Some(options) = request.scrape_options.as_ref()
    && !options.formats.is_empty()
  {
    let remaining = Duration::from_millis(request.timeout).saturating_sub(started.elapsed());
    scrape_results(&state, &mut data, options, remaining).await;
  }

  let id = Uuid::now_v7().to_string();
  Ok(Json(json!({ "success": true, "data": data, "id": id })).into_response())
}

/// Drops the agent metadata fields the original strips before parsing, then
/// runs the pinned `searchRequestSchema` wire validation and aggregates every
/// issue with its field path (`validation-error-handler.ts` shape).
pub(crate) fn validate_search_wire(body: &mut Value) -> Result<(), ApiError> {
  // Agent metadata some clients send; the original drops it before parsing.
  if let Some(fields) = body.as_object_mut() {
    fields.remove("objective");
    fields.remove("clientModel");
  }
  let issues = firecrawl_types::options::validate_search_request_wire(body);
  if issues.is_empty() {
    Ok(())
  } else {
    Err(ApiError::Validation { issues })
  }
}

/// `getItemsToScrape` + `scrapeSearchResults` + `mergeScrapedContent`: scrapes
/// every result URL once and lays the document over its result entries.
async fn scrape_results(
  state: &AppState,
  data: &mut Value,
  options: &ScrapeOptions,
  budget: Duration,
) {
  let retention = SearchScrapeRetention::default();
  scrape_results_with_retention(
    data,
    options,
    budget,
    &retention,
    |url, options| async move { scrape_result(state, &url, &options).await },
  )
  .await;
}

/// Retention inputs from `search/scrape.ts`: the request context's
/// `zeroDataRetention`/`lockdown` and team flags that force ZDR
/// (`scrapeZDR: "forced"`, `forceZDR: true` or `allowZDR: "forced"`).
#[derive(Debug, Clone, Default)]
pub(crate) struct SearchScrapeRetention {
  pub zero_data_retention: bool,
  pub lockdown: bool,
  pub flags: Option<Value>,
}

impl SearchScrapeRetention {
  pub(crate) fn effective_zero_data_retention(&self) -> bool {
    self.zero_data_retention || self.lockdown || forced_scrape_zdr(self.flags.as_ref())
  }

  /// The child context of `scrapeSearchResults` with forced ZDR propagated
  /// into `zeroDataRetention`.
  pub(crate) fn child(&self) -> Self {
    let mut child = self.clone();
    child.zero_data_retention = self.effective_zero_data_retention();
    child
  }
}

fn forced_scrape_zdr(flags: Option<&Value>) -> bool {
  let Some(flags) = flags.and_then(Value::as_object) else {
    return false;
  };
  flags.get("scrapeZDR").and_then(Value::as_str) == Some("forced")
    || flags.get("forceZDR").and_then(Value::as_bool) == Some(true)
    || flags.get("allowZDR").and_then(Value::as_str) == Some("forced")
}

struct ScrapeOutcome {
  document: Value,
  error: Option<String>,
}

/// The scrape/merge loop with an injectable scrape function so the search
/// controller's logging and retention policy can be exercised against local
/// fixture hits.
async fn scrape_results_with_retention<F, Fut>(
  data: &mut Value,
  options: &ScrapeOptions,
  budget: Duration,
  retention: &SearchScrapeRetention,
  scrape: F,
) where
  F: Fn(String, ScrapeOptions) -> Fut + Send + Sync,
  Fut: std::future::Future<Output = ScrapeOutcome> + Send,
{
  let mut urls: Vec<String> = Vec::new();
  for result in results_mut(data) {
    if let Some(url) = result.get("url").and_then(Value::as_str)
      && !url.is_empty()
      && !urls.iter().any(|known| known == url)
    {
      urls.push(url.to_string());
    }
  }

  let child = retention.child();
  let zero_data_retention = child.effective_zero_data_retention();
  if !zero_data_retention {
    tracing::info!(
      count = urls.len(),
      "Starting {} concurrent scrapes for search results",
      urls.len()
    );
  }

  let started = Instant::now();
  let jobs: Vec<(String, String)> = urls
    .into_iter()
    .map(|url| (url, Uuid::now_v7().to_string()))
    .collect();
  let scrape_ref = &scrape;
  let mut pending = futures::stream::iter(jobs)
    .map(|(url, scrape_id)| {
      let options = options.clone();
      let scrape = scrape_ref;
      async move {
        if !zero_data_retention {
          tracing::debug!(
            scrape_id = %scrape_id,
            url = %url,
            team_id = TEAM_ID,
            origin = "api",
            zero_data_retention = false,
            "Starting direct scrape for search result"
          );
        }
        let outcome = scrape(url.clone(), options).await;
        if !zero_data_retention {
          if let Some(error) = &outcome.error {
            tracing::error!(
              scrape_id = %scrape_id,
              url = %url,
              team_id = TEAM_ID,
              error = %error,
              "Error in scrapeSearchResultDirect"
            );
          } else {
            tracing::debug!(
              scrape_id = %scrape_id,
              url = %url,
              "Direct scrape completed for search result"
            );
          }
        }
        (url, outcome)
      }
    })
    .buffer_unordered(SCRAPE_CONCURRENCY);
  let mut documents = HashMap::new();
  loop {
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
      break;
    }
    match tokio::time::timeout(remaining, pending.next()).await {
      Ok(Some((url, outcome))) => {
        documents.insert(url, outcome.document);
      }
      _ => break,
    }
  }
  drop(pending);

  if !zero_data_retention {
    tracing::info!(
      count = documents.len(),
      "Completed {} concurrent scrapes for search results",
      documents.len()
    );
  }

  for result in results_mut(data) {
    let document = result
      .get("url")
      .and_then(Value::as_str)
      .and_then(|url| documents.get(url))
      .and_then(Value::as_object);
    if let (Some(document), Some(fields)) = (document, result.as_object_mut()) {
      fields.extend(document.clone());
    }
  }
}

fn results_mut(data: &mut Value) -> impl Iterator<Item = &mut Value> {
  data
    .as_object_mut()
    .into_iter()
    .flat_map(|groups| groups.values_mut())
    .filter_map(Value::as_array_mut)
    .flatten()
}

/// `scrapeSearchResultDirect`: one page's document, or metadata saying why it
/// has none. A failed page never fails the search.
async fn scrape_result(state: &AppState, url: &str, options: &ScrapeOptions) -> ScrapeOutcome {
  let internal = InternalOptions {
    team_id: TEAM_ID.to_string(),
    ..InternalOptions::default()
  };
  let scraped = firecrawl_scrape::scrape(
    Uuid::now_v7().to_string(),
    url.to_string(),
    options.clone(),
    internal,
    &state.config,
  )
  .await;
  match scraped {
    Ok(mut document) => {
      if !options.has_format("rawHtml") {
        document.raw_html = None;
      }
      ScrapeOutcome {
        document: serde_json::to_value(document).unwrap_or_else(|_| json!({})),
        error: None,
      }
    }
    Err(failure) => {
      let message = failure.message().to_string();
      ScrapeOutcome {
        document: json!({
          "metadata": {
            "statusCode": 500,
            "error": message,
            "proxyUsed": "basic",
          },
        }),
        error: Some(message),
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Write;
  use std::sync::{Arc, Mutex};
  use tracing_subscriber::fmt::MakeWriter;

  #[test]
  fn results_cover_every_group_and_skip_missing_ones() {
    let mut data = json!({
      "web": [{ "url": "https://a.example" }, { "url": "https://b.example" }],
      "news": [{ "url": "https://c.example" }],
    });
    assert_eq!(results_mut(&mut data).count(), 3);
    assert_eq!(results_mut(&mut json!({})).count(), 0);
  }

  #[derive(Clone, Default)]
  struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

  struct CapturedWriter(Arc<Mutex<Vec<u8>>>);

  impl Write for CapturedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
      self
        .0
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .extend_from_slice(bytes);
      Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  impl<'a> MakeWriter<'a> for CapturedLogs {
    type Writer = CapturedWriter;

    fn make_writer(&'a self) -> Self::Writer {
      CapturedWriter(Arc::clone(&self.0))
    }
  }

  impl CapturedLogs {
    fn text(&self) -> String {
      String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|error| error.into_inner()))
        .into_owned()
    }

    fn clear(&self) {
      self
        .0
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    }
  }

  #[test]
  fn retention_propagates_forced_zero_data_retention_flags() {
    let plain = SearchScrapeRetention::default();
    assert!(!plain.effective_zero_data_retention());
    assert!(
      SearchScrapeRetention {
        zero_data_retention: true,
        ..SearchScrapeRetention::default()
      }
      .effective_zero_data_retention()
    );
    assert!(
      SearchScrapeRetention {
        lockdown: true,
        ..SearchScrapeRetention::default()
      }
      .effective_zero_data_retention()
    );
    for flags in [
      json!({"scrapeZDR": "forced"}),
      json!({"forceZDR": true}),
      json!({"allowZDR": "forced", "other": 1}),
    ] {
      let retention = SearchScrapeRetention {
        flags: Some(flags),
        ..SearchScrapeRetention::default()
      };
      assert!(retention.effective_zero_data_retention());
      assert!(retention.child().zero_data_retention);
    }
    for flags in [
      json!({"scrapeZDR": "allowed"}),
      json!({"forceZDR": false}),
      json!({"other": true}),
      json!(null),
    ] {
      let retention = SearchScrapeRetention {
        flags: Some(flags),
        ..SearchScrapeRetention::default()
      };
      assert!(!retention.effective_zero_data_retention());
      assert!(!retention.child().zero_data_retention);
    }
  }

  async fn fixture_scrape(url: String, _options: ScrapeOptions) -> ScrapeOutcome {
    if url.contains("/bad") {
      ScrapeOutcome {
        document: json!({
          "metadata": {
            "statusCode": 500,
            "error": "fixture failure",
            "proxyUsed": "basic"
          }
        }),
        error: Some("fixture failure".to_string()),
      }
    } else {
      ScrapeOutcome {
        document: json!({
          "markdown": "Fixture body",
          "metadata": {
            "statusCode": 200,
            "proxyUsed": "basic"
          }
        }),
        error: None,
      }
    }
  }

  #[tokio::test(flavor = "current_thread")]
  async fn search_scrape_logs_mixed_good_and_bad_hits_unless_zero_data_retention()
  -> Result<(), Box<dyn std::error::Error>> {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
      .with_writer(logs.clone())
      .with_ansi(false)
      .with_max_level(tracing::Level::TRACE)
      .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let options = ScrapeOptions::default();
    let response = json!({
      "web": [
        {"url": "https://fixture.example/good", "title": "Good", "description": "ok"},
        {"url": "https://fixture.example/bad", "title": "Bad", "description": "broken"}
      ],
      "news": [
        {"url": "https://fixture.example/good", "title": "Duplicate", "snippet": "ok"}
      ]
    });

    let mut default_data = response.clone();
    scrape_results_with_retention(
      &mut default_data,
      &options,
      Duration::from_secs(5),
      &SearchScrapeRetention::default(),
      fixture_scrape,
    )
    .await;
    assert_eq!(default_data["web"][0]["markdown"], json!("Fixture body"));
    assert_eq!(default_data["web"][1]["metadata"]["statusCode"], json!(500));
    assert_eq!(
      default_data["web"][1]["metadata"]["error"],
      json!("fixture failure")
    );
    assert_eq!(default_data["news"][0]["markdown"], json!("Fixture body"));
    let captured = logs.text();
    assert!(
      captured.contains("Starting 2 concurrent scrapes for search results"),
      "{captured}"
    );
    assert!(
      captured.contains("Starting direct scrape for search result"),
      "{captured}"
    );
    assert!(
      captured.contains("https://fixture.example/good"),
      "{captured}"
    );
    assert!(
      captured.contains("Direct scrape completed for search result"),
      "{captured}"
    );
    assert!(
      captured.contains("Error in scrapeSearchResultDirect"),
      "{captured}"
    );
    assert!(captured.contains("fixture failure"), "{captured}");
    assert!(
      captured.contains("Completed 2 concurrent scrapes for search results"),
      "{captured}"
    );

    // Under zero data retention (directly or forced by team flags) the child
    // logger drops every lifecycle record while the response still merges the
    // scraped content.
    for retention in [
      SearchScrapeRetention {
        zero_data_retention: true,
        ..SearchScrapeRetention::default()
      },
      SearchScrapeRetention {
        flags: Some(json!({"scrapeZDR": "forced"})),
        ..SearchScrapeRetention::default()
      },
    ] {
      logs.clear();
      let mut zdr_data = response.clone();
      scrape_results_with_retention(
        &mut zdr_data,
        &options,
        Duration::from_secs(5),
        &retention,
        fixture_scrape,
      )
      .await;
      assert_eq!(zdr_data, default_data);
      assert_eq!(logs.text(), "");
    }
    Ok(())
  }
}
