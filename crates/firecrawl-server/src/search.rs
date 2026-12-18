//! `POST /v2/search`, ported from `controllers/v2/search.ts` with the
//! per-result scraping of `search/scrape.ts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use firecrawl_scrape::internal::InternalOptions;
use firecrawl_search::SearchRequest;
use firecrawl_types::ScrapeOptions;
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
  // Agent metadata some clients send; the original drops it before parsing.
  if let Some(fields) = body.as_object_mut() {
    fields.remove("objective");
    fields.remove("clientModel");
  }
  let mut request: SearchRequest = match serde_json::from_value(body) {
    Ok(request) => request,
    Err(error) => return Ok(invalid_body(&error.to_string())),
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

fn invalid_body(reason: &str) -> Response {
  (
    StatusCode::BAD_REQUEST,
    Json(json!({
      "success": false,
      "error": "Invalid request body",
      "details": [{ "message": reason }],
    })),
  )
    .into_response()
}

/// `getItemsToScrape` + `scrapeSearchResults` + `mergeScrapedContent`: scrapes
/// every result URL once and lays the document over its result entries.
async fn scrape_results(
  state: &AppState,
  data: &mut Value,
  options: &ScrapeOptions,
  budget: Duration,
) {
  let mut urls: Vec<String> = Vec::new();
  for result in results_mut(data) {
    if let Some(url) = result.get("url").and_then(Value::as_str)
      && !url.is_empty()
      && !urls.iter().any(|known| known == url)
    {
      urls.push(url.to_string());
    }
  }

  let started = Instant::now();
  let mut pending = futures::stream::iter(urls)
    .map(|url| async move {
      let document = scrape_result(state, &url, options).await;
      (url, document)
    })
    .buffer_unordered(SCRAPE_CONCURRENCY);
  let mut documents = HashMap::new();
  loop {
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
      break;
    }
    match tokio::time::timeout(remaining, pending.next()).await {
      Ok(Some((url, document))) => {
        documents.insert(url, document);
      }
      _ => break,
    }
  }
  drop(pending);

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
async fn scrape_result(state: &AppState, url: &str, options: &ScrapeOptions) -> Value {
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
      serde_json::to_value(document).unwrap_or_else(|_| json!({}))
    }
    Err(failure) => {
      tracing::warn!(url, %failure, "Failed to scrape a search result");
      json!({
        "metadata": {
          "statusCode": 500,
          "error": failure.message(),
          "proxyUsed": "basic",
        },
      })
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn results_cover_every_group_and_skip_missing_ones() {
    let mut data = json!({
      "web": [{ "url": "https://a.example" }, { "url": "https://b.example" }],
      "news": [{ "url": "https://c.example" }],
    });
    assert_eq!(results_mut(&mut data).count(), 3);
    assert_eq!(results_mut(&mut json!({})).count(), 0);
  }
}
