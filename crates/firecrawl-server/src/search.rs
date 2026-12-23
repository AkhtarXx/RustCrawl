//! `POST /v2/search`, ported from `controllers/v2/search.ts` with the
//! per-result scraping of `search/scrape.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use firecrawl_scrape::internal::InternalOptions;
use firecrawl_search::{SearchKind, SearchQuery, SearchRequest, SearchResponse};
use firecrawl_types::{Config, ScrapeFailure, ScrapeOptions};
use futures::StreamExt;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::controllers::{
  current_caller, header_map, strip_contributed_fields, validate_scrape_options,
};
use crate::country::{ClientIp, check_country};
use crate::middleware::{ApiError, AppJson, error_contact};
use crate::request_context::{context_us_only, current, scope};
use crate::service::http::{finalize_response, open_request};
use crate::service::request::{RequestKind, RequestRegistry, TranslatedRequest, translate_request};
use crate::service::{SearchDispatchError, SearchDispatchOptions, SearchDispatchOutcome, Service};
use crate::state::{AppState, TEAM_ID};

/// Result pages scraped at once. The original starts them all together; a
/// single process is kinder to its memory with a bound.
const SCRAPE_CONCURRENCY: usize = 10;

type ScrapeResultFuture = Pin<Box<dyn Future<Output = ScrapeOutcome> + Send>>;
type ScrapeResultFn =
  Arc<dyn Fn(String, ScrapeOptions, SearchScrapeRetention) -> ScrapeResultFuture + Send + Sync>;

pub async fn search_controller(
  State(state): State<Arc<AppState>>,
  ip: ClientIp,
  headers: HeaderMap,
  AppJson(body): AppJson<Value>,
) -> Result<Response, ApiError> {
  check_country(&state, &ip, &body)?;
  let service = state.service().ok_or_else(|| ApiError::Internal {
    message: error_contact(&Uuid::now_v7().to_string()),
  })?;
  let opened = match open_request(
    &service,
    RequestKind::Search,
    current_caller(),
    body,
    Some("/v2/search"),
    Some("POST"),
    header_map(&headers),
  )
  .await
  {
    Ok(opened) => opened,
    Err(response) => return Ok(response),
  };
  let ctx = opened.ctx.clone();
  let state_for_scrape = Arc::clone(&state);
  let service_for_scrape = Some(Arc::clone(&service));
  let scrape: ScrapeResultFn = Arc::new(move |url, options, retention| {
    let state = Arc::clone(&state_for_scrape);
    let service = service_for_scrape.clone();
    Box::pin(async move {
      Box::pin(scrape_result(
        &state,
        service.as_deref(),
        &url,
        &options,
        &retention,
      ))
      .await
    })
  });
  let config = state.config.clone();
  Box::pin(scope(
    ctx,
    run_search_request(&config, Some(service), opened.body, scrape),
  ))
  .await
}

/// The `/v2/search` pipeline after country checks: request parsing, service
/// search-provider dispatch, per-result scraping/merging and the response
/// envelope. Shared with tests so the public controller path (including the
/// service registry, request-context retention and stored log records) can be
/// driven without Redis-backed [`AppState`].
async fn run_search_request(
  config: &Config,
  service: Option<Arc<Service>>,
  mut body: Value,
  scrape: ScrapeResultFn,
) -> Result<Response, ApiError> {
  // Self-host retention controls: the hosted API reads them from the team
  // request context; the self-host port additionally accepts them on the
  // request body (the scrape endpoint accepts `zeroDataRetention` too) and
  // from the hosted `enterprise` mode list.
  let enterprise_modes = read_enterprise_modes(&body);
  let request_zdr = body
    .get("zeroDataRetention")
    .and_then(Value::as_bool)
    .unwrap_or(false)
    || enterprise_modes.zdr
    || enterprise_modes.anon;
  let request_lockdown = body
    .get("lockdown")
    .and_then(Value::as_bool)
    .unwrap_or(false)
    || body
      .get("scrapeOptions")
      .and_then(|options| options.get("lockdown"))
      .and_then(Value::as_bool)
      .unwrap_or(false);
  // Agent metadata some clients send; the original drops it before parsing.
  if let Some(fields) = body.as_object_mut() {
    fields.remove("objective");
    fields.remove("clientModel");
    fields.remove("zeroDataRetention");
    fields.remove("lockdown");
    fields.remove("enterprise");
    if let Some(options) = fields
      .get_mut("scrapeOptions")
      .and_then(Value::as_object_mut)
    {
      options.remove("lockdown");
    }
  }
  let default_registry = RequestRegistry::default();
  let registry = service
    .as_deref()
    .map(|service| &service.requests)
    .unwrap_or(&default_registry);
  let contributed = registry.top_level_fields(RequestKind::Search);
  let contributed_options = registry.scrape_options_fields();
  let mut core_body = strip_contributed_fields(body.clone(), &contributed, &contributed_options);
  validate_search_wire(&mut core_body)?;
  let translated = translate_request(RequestKind::Search, &body, registry).map_err(|error| {
    ApiError::BadRequest {
      message: error.to_string(),
    }
  })?;
  let TranslatedRequest::Search(data) = translated else {
    return Err(ApiError::BadRequest {
      message: "request translation did not produce search data".to_string(),
    });
  };
  let mut request: SearchRequest = data.request;
  if let Some(options) = request.scrape_options.as_mut() {
    validate_scrape_options(options)?;
    options.apply_request_transforms();
  }
  let retention =
    SearchScrapeRetention::from_context(current().as_ref(), request_zdr, request_lockdown);
  let ctx = current();
  let dispatch_options = SearchDispatchOptions {
    us_only: context_us_only(ctx.as_ref(), None),
    zdr: enterprise_modes.zdr,
    anon: enterprise_modes.anon,
  };

  let started = Instant::now();
  let response = run_search(config, service.clone(), &request, dispatch_options)
    .await
    .map_err(ApiError::from)?;
  let mut data = serde_json::to_value(&response).map_err(|error| ApiError::Internal {
    message: error.to_string(),
  })?;
  if let Some(options) = request.scrape_options.as_ref()
    && !options.formats.is_empty()
  {
    let remaining = Duration::from_millis(request.timeout).saturating_sub(started.elapsed());
    scrape_results(&mut data, options, remaining, &retention, scrape).await;
  }

  let id = Uuid::now_v7().to_string();
  let mut payload = json!({ "success": true, "data": data, "id": id });
  if let Some(service) = service.as_deref() {
    let ctx = current();
    let request_id = ctx
      .as_ref()
      .and_then(|ctx| ctx.request_id.clone())
      .unwrap_or_else(|| id.clone());
    payload = finalize_response(
      service,
      RequestKind::Search,
      payload,
      ctx.as_ref(),
      &request_id,
      vec![],
    )
    .await
    .map_err(|error| {
      tracing::error!(%error, "request.responding hook failed");
      ApiError::Internal {
        message: service.error_contact(Some(&Uuid::now_v7().to_string())),
      }
    })?;
  }
  Ok(Json(payload).into_response())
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
    Err(ApiError::InvalidRequestBody { issues })
  }
}

/// The `enterprise` mode list of a search body (`readEnterpriseModes` in
/// `controllers/v2/search.ts`): only the known `"zdr"`/`"anon"` entries count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct EnterpriseModes {
  zdr: bool,
  anon: bool,
}

fn read_enterprise_modes(body: &Value) -> EnterpriseModes {
  let mut modes = EnterpriseModes::default();
  if let Some(entries) = body.get("enterprise").and_then(Value::as_array) {
    for entry in entries {
      match entry.as_str() {
        Some("zdr") => modes.zdr = true,
        Some("anon") => modes.anon = true,
        _ => {}
      }
    }
  }
  modes
}

/// Whether `service` has an enabled search provider contributed by an
/// extension (anything other than the core `searxng`/`duckduckgo` providers).
/// The core providers wrap `firecrawl_search::search` themselves, so routing
/// through them would run the query planner twice and read `Config::from_env`
/// instead of the application config; a core-only service keeps the direct
/// `firecrawl-search` built-in path.
fn has_contributed_search_providers(service: &Service) -> bool {
  service
    .search_providers
    .describe()
    .into_iter()
    .any(|(name, described)| {
      described.owner != "core"
        && service
          .search_providers
          .get(&name)
          .is_some_and(|provider| provider.is_enabled())
    })
}

fn dispatch_error_to_failure(error: SearchDispatchError) -> ScrapeFailure {
  match error {
    SearchDispatchError::UsOnlyUnavailable => ScrapeFailure::UsOnlyUnavailable {
      message: error.to_string(),
    },
    SearchDispatchError::ModeUnavailable => ScrapeFailure::SearchModeUnavailable { message: None },
  }
}

/// Records `firecrawl_search_provider_total` for service-provided providers
/// attempted by the registry, matching `searchWithProvider` in
/// `lib/search-metrics.ts`: an answering provider is `served`/`empty` by the
/// same outcome rules as the built-in dispatch, and every provider that
/// returned `None` before it is `skipped`. Core-owned providers run through
/// `firecrawl-search`'s own dispatch, which already records their attempts, so
/// they are not counted twice here.
fn record_service_provider_attempts(service: &Service, outcome: &SearchDispatchOutcome) {
  let described = service.search_providers.describe();
  let answered = outcome.provider.as_deref();
  for name in &outcome.attempted {
    if described
      .get(name)
      .is_some_and(|entry| entry.owner == "core")
    {
      continue;
    }
    let attempt_outcome = if answered == Some(name.as_str()) {
      firecrawl_search::search_outcome(outcome.response.as_ref())
    } else {
      firecrawl_telemetry::SearchOutcome::Skipped
    };
    firecrawl_telemetry::record_search_provider_call(name, attempt_outcome);
  }
}

/// Runs the search through the installed service's `SearchProviderRegistry`
/// when a service with contributed providers is available, falling back to
/// `firecrawl-search`'s built-in provider dispatch when the service has no
/// eligible provider answer.
async fn run_search(
  config: &Config,
  service: Option<Arc<Service>>,
  request: &SearchRequest,
  options: SearchDispatchOptions,
) -> Result<SearchResponse, ScrapeFailure> {
  let Some(service) = service.filter(|service| has_contributed_search_providers(service)) else {
    // The core providers (searxng, duckduckgo) declare no usOnly/zdr/anon
    // support, so a mode-restricted request cannot be served by the built-in
    // dispatch either.
    if options.us_only {
      return Err(dispatch_error_to_failure(
        SearchDispatchError::UsOnlyUnavailable,
      ));
    }
    if options.zdr || options.anon {
      return Err(dispatch_error_to_failure(
        SearchDispatchError::ModeUnavailable,
      ));
    }
    return firecrawl_search::search(config, request).await;
  };
  let restricted = options.us_only || options.zdr || options.anon;
  let dispatch_error: Arc<std::sync::Mutex<Option<SearchDispatchError>>> =
    Arc::new(std::sync::Mutex::new(None));
  let error_slot = Arc::clone(&dispatch_error);
  let result =
    firecrawl_search::search_with_source_dispatch(config, request, move |kind, query| {
      let service = Arc::clone(&service);
      let error_slot = Arc::clone(&error_slot);
      async move {
        match service_search_response(&service, kind, query, options).await {
          Ok(Some(response)) => Some(response),
          // A mode-restricted request must not fall through to built-in
          // providers that do not declare support for the requested mode.
          Ok(None) if restricted => Some(SearchResponse::default()),
          Ok(None) => None,
          Err(error) => {
            if let Ok(mut slot) = error_slot.lock()
              && slot.is_none()
            {
              *slot = Some(error);
            }
            None
          }
        }
      }
    })
    .await;
  let refusal = dispatch_error.lock().ok().and_then(|mut slot| slot.take());
  if let Some(error) = refusal {
    return Err(dispatch_error_to_failure(error));
  }
  result
}

async fn service_search_response(
  service: &Service,
  kind: SearchKind,
  query: SearchQuery,
  options: SearchDispatchOptions,
) -> Result<Option<SearchResponse>, SearchDispatchError> {
  let outcome = service
    .search_providers
    .dispatch(kind, query.clone(), options)
    .await;
  record_service_provider_attempts(service, &outcome);
  if let Some(error) = outcome.error {
    return Err(error);
  }
  let Some(response) = outcome.response else {
    return Ok(None);
  };
  // Service providers follow the same domain/date filtering and empty-result
  // fallthrough as contributed `firecrawl-search` providers; `None` lets the
  // built-in dispatch answer instead.
  Ok(firecrawl_search::filter_contributed_response(
    response, &query, kind,
  ))
}

/// `getItemsToScrape` + `scrapeSearchResults` + `mergeScrapedContent`: scrapes
/// every result URL once and lays the document over its result entries.
async fn scrape_results(
  data: &mut Value,
  options: &ScrapeOptions,
  budget: Duration,
  retention: &SearchScrapeRetention,
  scrape: ScrapeResultFn,
) {
  scrape_results_with_retention(data, options, budget, retention, |url, options, child| {
    scrape(url, options, child)
  })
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
  pub team_id: String,
}

impl SearchScrapeRetention {
  /// Builds retention from the active service request context plus explicit
  /// request-level overrides.
  pub(crate) fn from_context(
    ctx: Option<&crate::request_context::RequestContext>,
    request_zero_data_retention: bool,
    request_lockdown: bool,
  ) -> Self {
    match ctx {
      Some(ctx) => Self {
        zero_data_retention: ctx.zero_data_retention || request_zero_data_retention,
        lockdown: ctx.lockdown == Some(true) || request_lockdown,
        flags: ctx.flags.clone(),
        team_id: ctx.team_id.clone(),
      },
      None => Self {
        zero_data_retention: request_zero_data_retention,
        lockdown: request_lockdown,
        flags: None,
        team_id: TEAM_ID.to_string(),
      },
    }
  }

  pub(crate) fn effective_zero_data_retention(&self) -> bool {
    self.zero_data_retention || self.lockdown || forced_scrape_zdr(self.flags.as_ref())
  }

  fn team_id(&self) -> &str {
    if self.team_id.is_empty() {
      TEAM_ID
    } else {
      &self.team_id
    }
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
  F: Fn(String, ScrapeOptions, SearchScrapeRetention) -> Fut + Send + Sync,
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
  let retention_child = child.clone();
  let mut pending = futures::stream::iter(jobs)
    .map(|(url, scrape_id)| {
      let options = options.clone();
      let scrape = scrape_ref;
      let child = retention_child.clone();
      async move {
        if !zero_data_retention {
          tracing::debug!(
            scrape_id = %scrape_id,
            url = %url,
            team_id = retention.team_id(),
            origin = "api",
            zero_data_retention = false,
            "Starting direct scrape for search result"
          );
        }
        let outcome = scrape(url.clone(), options, child).await;
        if !zero_data_retention {
          if let Some(error) = &outcome.error {
            tracing::error!(
              scrape_id = %scrape_id,
              url = %url,
              team_id = retention.team_id(),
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
async fn scrape_result(
  state: &AppState,
  service: Option<&Service>,
  url: &str,
  options: &ScrapeOptions,
  retention: &SearchScrapeRetention,
) -> ScrapeOutcome {
  // Persist the child retention settings into the scrape's internal options:
  // `lockdown` restricts engine selection to cache-backed engines, the team
  // id flows into the pipeline, and ZDR propagates to enrichment/SSL behavior.
  let internal = InternalOptions {
    team_id: retention.team_id().to_string(),
    lockdown: retention.lockdown,
    zero_data_retention: retention.zero_data_retention,
    ..InternalOptions::default()
  };
  let scraped = Box::pin(crate::service::llm_providers::scope_llm(
    service,
    firecrawl_scrape::scrape(
      Uuid::now_v7().to_string(),
      url.to_string(),
      options.clone(),
      internal,
      &state.config,
    ),
  ))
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

  async fn fixture_scrape(
    url: String,
    _options: ScrapeOptions,
    _retention: SearchScrapeRetention,
  ) -> ScrapeOutcome {
    fixture_outcome(&url)
  }

  fn fixture_outcome(url: &str) -> ScrapeOutcome {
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

  #[test]
  fn retention_from_context_combines_team_terms_and_request_overrides() {
    let ctx = crate::request_context::RequestContext {
      team_id: "team-9".into(),
      zero_data_retention: false,
      lockdown: Some(false),
      flags: Some(json!({"scrapeZDR": "forced"})),
      ..Default::default()
    };
    let retention = SearchScrapeRetention::from_context(Some(&ctx), false, false);
    assert_eq!(retention.team_id(), "team-9");
    assert!(retention.effective_zero_data_retention());
    assert!(retention.child().zero_data_retention);
    assert!(!retention.lockdown);

    let locked = crate::request_context::RequestContext {
      team_id: "team-lock".into(),
      zero_data_retention: true,
      lockdown: Some(true),
      flags: None,
      ..Default::default()
    };
    let retention = SearchScrapeRetention::from_context(Some(&locked), false, false);
    assert!(retention.zero_data_retention);
    assert!(retention.lockdown);
    assert!(retention.effective_zero_data_retention());

    let plain = SearchScrapeRetention::from_context(None, false, false);
    assert_eq!(plain.team_id(), TEAM_ID);
    assert!(!plain.effective_zero_data_retention());
    let requested = SearchScrapeRetention::from_context(None, true, true);
    assert!(requested.zero_data_retention);
    assert!(requested.lockdown);
    assert!(requested.effective_zero_data_retention());
  }

  #[derive(Clone)]
  struct TestSearchState {
    config: Arc<Config>,
    service: Option<Arc<Service>>,
    scrapes: Arc<Mutex<Vec<SearchScrapeRetention>>>,
  }

  async fn test_search_handler(
    State(state): State<TestSearchState>,
    AppJson(body): AppJson<Value>,
  ) -> Result<Response, ApiError> {
    let scrapes = Arc::clone(&state.scrapes);
    let scrape: ScrapeResultFn = Arc::new(move |url, _options, retention| {
      scrapes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(retention);
      Box::pin(async move { fixture_outcome(&url) })
    });
    run_search_request(&state.config, state.service.clone(), body, scrape).await
  }

  fn search_app(state: TestSearchState) -> axum::Router {
    let router = axum::Router::new()
      .route("/v2/search", axum::routing::post(test_search_handler))
      .with_state(state.clone());
    match &state.service {
      Some(service) => crate::service::http::install_service_http(router, Arc::clone(service)),
      None => router,
    }
  }

  async fn post_search(
    app: axum::Router,
    body: Value,
  ) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
      .method("POST")
      .uri("/v2/search")
      .header("content-type", "application/json")
      .body(axum::body::Body::from(body.to_string()))?;
    let response = app.oneshot(request).await?;
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 2_000_000).await?;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok((status, value))
  }

  fn test_provider(
    name: &'static str,
    priority: i32,
    sources: Vec<SearchKind>,
    calls: Arc<Mutex<Vec<String>>>,
    answer: Option<SearchResponse>,
  ) -> crate::service::SearchProvider {
    let label = name.to_string();
    crate::service::SearchProvider::new(name, priority, sources, move |source, query| {
      let calls = Arc::clone(&calls);
      let label = label.clone();
      let answer = answer.clone();
      async move {
        calls
          .lock()
          .unwrap_or_else(|error| error.into_inner())
          .push(format!("{label}:{source:?}:{}", query.query));
        answer
      }
    })
  }

  fn test_service(
    extension: crate::service::Extension,
  ) -> Result<Arc<Service>, Box<dyn std::error::Error>> {
    let service = crate::service::create_service(
      crate::service::ServiceConfig::new().extension(extension),
      crate::service::CoreParts::new(crate::service::Extension::new("core")),
    )?;
    Ok(Arc::new(service))
  }

  #[tokio::test]
  async fn service_search_providers_drive_controller_and_fall_back_to_builtins()
  -> Result<(), Box<dyn std::error::Error>> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let web_only = test_provider(
      "web-only",
      20,
      vec![SearchKind::Web],
      Arc::clone(&calls),
      Some(crate::service::search_providers::web_response(
        "https://web-only.test/hit",
        "Web Only",
      )),
    );
    let web_news = test_provider(
      "web-news",
      10,
      vec![SearchKind::Web, SearchKind::News],
      Arc::clone(&calls),
      Some(SearchResponse {
        web: Some(vec![firecrawl_search::WebSearchResult::new(
          "https://web-news.test/web".into(),
          "Web News".into(),
          String::new(),
        )]),
        news: Some(vec![firecrawl_search::NewsSearchResult {
          title: Some("News Hit".into()),
          url: Some("https://web-news.test/news".into()),
          ..Default::default()
        }]),
        ..Default::default()
      }),
    );
    let service = test_service(
      crate::service::Extension::new("test")
        .search_provider(web_only)
        .search_provider(web_news),
    )?;
    let mut config = Config::from_env();
    config.searxng_endpoint = None;
    let state = TestSearchState {
      config: Arc::new(config),
      service: Some(service),
      scrapes: Arc::new(Mutex::new(Vec::new())),
    };
    let app = search_app(state);

    let (status, body) =
      post_search(app.clone(), json!({"query": "rust", "sources": ["web"]})).await?;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
      body["data"]["web"][0]["url"],
      json!("https://web-only.test/hit")
    );

    let (status, body) =
      post_search(app.clone(), json!({"query": "rust", "sources": ["news"]})).await?;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
      body["data"]["news"][0]["url"],
      json!("https://web-news.test/news")
    );

    // No service provider handles images: dispatch falls back to the
    // firecrawl-search built-ins, which answer with an empty group when no
    // SearXNG endpoint is configured.
    let (status, body) =
      post_search(app.clone(), json!({"query": "rust", "sources": ["images"]})).await?;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["images"], json!([]));

    let calls = calls
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .clone();
    assert_eq!(calls, vec!["web-only:Web:rust", "web-news:News:rust"]);
    Ok(())
  }

  #[tokio::test]
  async fn declining_service_provider_falls_back_to_builtin_firecrawl_search()
  -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
      while let Ok((mut stream, _)) = listener.accept().await {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 1024];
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
        let body = json!({
          "results": [{
            "url": "https://fallback.example/web",
            "title": "Fallback Web",
            "content": "from built-in searxng",
            "category": "general"
          }]
        })
        .to_string();
        let reply = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
      }
    });

    let calls = Arc::new(Mutex::new(Vec::new()));
    let declining = test_provider(
      "declining",
      50,
      vec![SearchKind::Web],
      Arc::clone(&calls),
      None,
    );
    let service = test_service(crate::service::Extension::new("test").search_provider(declining))?;
    let mut config = Config::from_env();
    config.searxng_endpoint = Some(endpoint);
    config.searxng_engines = None;
    config.searxng_categories = None;
    let state = TestSearchState {
      config: Arc::new(config),
      service: Some(service),
      scrapes: Arc::new(Mutex::new(Vec::new())),
    };
    let app = search_app(state);
    let (status, body) = post_search(app, json!({"query": "fallback", "sources": ["web"]})).await?;
    server.abort();
    assert_eq!(status, 200, "{body}");
    assert_eq!(
      body["data"]["web"][0]["url"],
      json!("https://fallback.example/web")
    );
    assert_eq!(
      calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone(),
      vec!["declining:Web:fallback"]
    );
    Ok(())
  }

  #[tokio::test(flavor = "current_thread")]
  async fn controller_search_scrape_applies_retention_and_inspects_stored_records()
  -> Result<(), Box<dyn std::error::Error>> {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
      .with_writer(logs.clone())
      .with_ansi(false)
      .with_max_level(tracing::Level::TRACE)
      .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let provider = test_provider(
      "fixture-search",
      100,
      vec![SearchKind::Web],
      Arc::new(Mutex::new(Vec::new())),
      Some(SearchResponse::with_web(vec![
        firecrawl_search::WebSearchResult::new(
          "https://fixture.example/good".into(),
          "Good".into(),
          "ok".into(),
        ),
        firecrawl_search::WebSearchResult::new(
          "https://fixture.example/bad".into(),
          "Bad".into(),
          "broken".into(),
        ),
      ])),
    );
    let service = test_service(crate::service::Extension::new("test").search_provider(provider))?;
    let scrapes = Arc::new(Mutex::new(Vec::new()));
    let state = TestSearchState {
      config: Arc::new(Config::from_env()),
      service: Some(Arc::clone(&service)),
      scrapes: Arc::clone(&scrapes),
    };
    let app = search_app(state);
    let scrape_body = json!({
      "query": "fixture",
      "sources": ["web"],
      "scrapeOptions": {"formats": ["markdown"]}
    });

    // Default retention: lifecycle records are stored and mixed good/bad
    // documents merge into the result entries.
    let (status, default_body) = post_search(app.clone(), scrape_body.clone()).await?;
    assert_eq!(status, 200, "{default_body}");
    assert_eq!(
      default_body["data"]["web"][0]["markdown"],
      json!("Fixture body")
    );
    assert_eq!(
      default_body["data"]["web"][1]["metadata"]["statusCode"],
      json!(500)
    );
    assert_eq!(
      default_body["data"]["web"][1]["metadata"]["error"],
      json!("fixture failure")
    );
    let captured = logs.text();
    assert!(
      captured.contains("Starting 2 concurrent scrapes for search results"),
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
    {
      let scrapes = scrapes.lock().unwrap_or_else(|error| error.into_inner());
      assert_eq!(scrapes.len(), 2);
      assert!(
        scrapes
          .iter()
          .all(|retention| !retention.effective_zero_data_retention()
            && !retention.lockdown
            && retention.team_id == "bypass")
      );
    }

    // ZDR requested on the search body: no search-scrape lifecycle records
    // are stored, the response still merges content, and the child retention
    // handed to every scrape carries zeroDataRetention.
    logs.clear();
    scrapes
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .clear();
    let mut zdr_request = scrape_body.clone();
    zdr_request["zeroDataRetention"] = json!(true);
    let (status, zdr_body) = post_search(app.clone(), zdr_request).await?;
    assert_eq!(status, 200, "{zdr_body}");
    assert_eq!(zdr_body["data"], default_body["data"]);
    let captured = logs.text();
    assert!(
      !captured.contains("concurrent scrapes for search results"),
      "{captured}"
    );
    assert!(!captured.contains("scrapeSearchResultDirect"), "{captured}");
    assert!(!captured.contains("fixture.example"), "{captured}");
    {
      let scrapes = scrapes.lock().unwrap_or_else(|error| error.into_inner());
      assert_eq!(scrapes.len(), 2);
      assert!(scrapes.iter().all(|retention| {
        retention.zero_data_retention
          && retention.effective_zero_data_retention()
          && !retention.lockdown
      }));
    }

    // Lockdown requested on the search body: stored records are suppressed
    // like ZDR and lockdown is persisted into the scrape child retention.
    logs.clear();
    scrapes
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .clear();
    let mut lockdown_request = scrape_body.clone();
    lockdown_request["lockdown"] = json!(true);
    let (status, lockdown_body) = post_search(app.clone(), lockdown_request).await?;
    assert_eq!(status, 200, "{lockdown_body}");
    assert_eq!(lockdown_body["data"], default_body["data"]);
    let captured = logs.text();
    assert!(
      !captured.contains("concurrent scrapes for search results"),
      "{captured}"
    );
    assert!(!captured.contains("scrapeSearchResultDirect"), "{captured}");
    {
      let scrapes = scrapes.lock().unwrap_or_else(|error| error.into_inner());
      assert_eq!(scrapes.len(), 2);
      assert!(
        scrapes
          .iter()
          .all(|retention| retention.lockdown && retention.effective_zero_data_retention())
      );
    }

    // Forced ZDR flags on the active request context (no body override): the
    // child context propagates forced ZDR into zeroDataRetention and the
    // stored lifecycle records are suppressed.
    logs.clear();
    scrapes
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .clear();
    let ctx = crate::request_context::RequestContext {
      team_id: "team-forced".into(),
      flags: Some(json!({"scrapeZDR": "forced"})),
      ..Default::default()
    };
    let scrapes_for_scope = Arc::clone(&scrapes);
    let response = Box::pin(crate::request_context::scope(ctx, {
      let config = Config::from_env();
      let service = Arc::clone(&service);
      let scrapes = Arc::clone(&scrapes_for_scope);
      async move {
        let scrape: ScrapeResultFn = Arc::new(move |url, _options, retention| {
          scrapes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(retention);
          Box::pin(async move { fixture_outcome(&url) })
        });
        run_search_request(&config, Some(service), scrape_body.clone(), scrape).await
      }
    }))
    .await
    .map_err(|error| format!("{error:?}"))?;
    let bytes = axum::body::to_bytes(response.into_body(), 2_000_000).await?;
    let forced_body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(forced_body["data"], default_body["data"]);
    let captured = logs.text();
    assert!(
      !captured.contains("concurrent scrapes for search results"),
      "{captured}"
    );
    assert!(!captured.contains("scrapeSearchResultDirect"), "{captured}");
    {
      let scrapes = scrapes.lock().unwrap_or_else(|error| error.into_inner());
      assert_eq!(scrapes.len(), 2);
      assert!(scrapes.iter().all(|retention| {
        retention.zero_data_retention
          && retention.effective_zero_data_retention()
          && retention.team_id == "team-forced"
      }));
    }
    Ok(())
  }

  fn search_metric(text: &str, provider: &str, outcome: &str) -> f64 {
    let prefix =
      format!("firecrawl_search_provider_total{{provider=\"{provider}\",outcome=\"{outcome}\"}} ");
    text
      .lines()
      .find_map(|line| line.strip_prefix(&prefix))
      .and_then(|value| value.trim().parse::<f64>().ok())
      .unwrap_or(0.0)
  }

  #[tokio::test]
  async fn service_search_provider_attempts_record_telemetry_outcomes()
  -> Result<(), Box<dyn std::error::Error>> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let skip = test_provider(
      "svc-skip-telemetry",
      30,
      vec![SearchKind::Web, SearchKind::News],
      Arc::clone(&calls),
      None,
    );
    let served = test_provider(
      "svc-served-telemetry",
      20,
      vec![SearchKind::Web],
      Arc::clone(&calls),
      Some(crate::service::search_providers::web_response(
        "https://svc-served-telemetry.test/hit",
        "Served",
      )),
    );
    let empty = test_provider(
      "svc-empty-telemetry",
      10,
      vec![SearchKind::News],
      Arc::clone(&calls),
      Some(SearchResponse::default()),
    );
    let service = test_service(
      crate::service::Extension::new("test")
        .search_provider(skip)
        .search_provider(served)
        .search_provider(empty),
    )?;
    let state = TestSearchState {
      config: Arc::new(Config::from_env()),
      service: Some(service),
      scrapes: Arc::new(Mutex::new(Vec::new())),
    };
    let app = search_app(state);

    let before = firecrawl_telemetry::render_prometheus();
    let (status, body) =
      post_search(app.clone(), json!({"query": "rust", "sources": ["web"]})).await?;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
      body["data"]["web"][0]["url"],
      json!("https://svc-served-telemetry.test/hit")
    );
    let (status, body) =
      post_search(app.clone(), json!({"query": "rust", "sources": ["news"]})).await?;
    assert_eq!(status, 200, "{body}");
    let after = firecrawl_telemetry::render_prometheus();
    assert_eq!(
      search_metric(&after, "svc-skip-telemetry", "skipped")
        - search_metric(&before, "svc-skip-telemetry", "skipped"),
      2.0
    );
    assert_eq!(
      search_metric(&after, "svc-served-telemetry", "served")
        - search_metric(&before, "svc-served-telemetry", "served"),
      1.0
    );
    assert_eq!(
      search_metric(&after, "svc-empty-telemetry", "empty")
        - search_metric(&before, "svc-empty-telemetry", "empty"),
      1.0
    );
    assert_eq!(
      calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone(),
      vec![
        "svc-skip-telemetry:Web:rust",
        "svc-served-telemetry:Web:rust",
        "svc-skip-telemetry:News:rust",
        "svc-empty-telemetry:News:rust",
      ]
    );
    Ok(())
  }

  #[tokio::test]
  async fn service_search_dispatch_honors_enterprise_modes()
  -> Result<(), Box<dyn std::error::Error>> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let zdr = test_provider(
      "svc-mode-zdr",
      20,
      vec![SearchKind::Web],
      Arc::clone(&calls),
      Some(crate::service::search_providers::web_response(
        "https://svc-mode-zdr.test/hit",
        "ZDR",
      )),
    )
    .supports_zdr();
    let plain = test_provider(
      "svc-mode-plain",
      10,
      vec![SearchKind::Web],
      Arc::clone(&calls),
      Some(crate::service::search_providers::web_response(
        "https://svc-mode-plain.test/hit",
        "Plain",
      )),
    );
    let service = test_service(
      crate::service::Extension::new("test")
        .search_provider(zdr)
        .search_provider(plain),
    )?;
    let state = TestSearchState {
      config: Arc::new(Config::from_env()),
      service: Some(service),
      scrapes: Arc::new(Mutex::new(Vec::new())),
    };
    let app = search_app(state);

    // zdr routes only to the provider declaring supports_zdr.
    let (status, body) = post_search(
      app.clone(),
      json!({"query": "rust", "sources": ["web"], "enterprise": ["zdr"]}),
    )
    .await?;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
      body["data"]["web"][0]["url"],
      json!("https://svc-mode-zdr.test/hit")
    );
    assert_eq!(
      calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone(),
      vec!["svc-mode-zdr:Web:rust"]
    );

    // anon has no capable provider: refused with SearchModeUnavailable, no
    // provider called.
    calls
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .clear();
    let (status, body) = post_search(
      app.clone(),
      json!({"query": "rust", "sources": ["web"], "enterprise": ["anon"]}),
    )
    .await?;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["code"], json!("SEARCH_MODE_UNAVAILABLE"));
    assert!(
      calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_empty()
    );

    // A core-only service cannot serve mode-restricted search either.
    let core_only = search_app(TestSearchState {
      config: Arc::new(Config::from_env()),
      service: None,
      scrapes: Arc::new(Mutex::new(Vec::new())),
    });
    let (status, body) = post_search(
      core_only,
      json!({"query": "rust", "sources": ["web"], "enterprise": ["zdr"]}),
    )
    .await?;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["code"], json!("SEARCH_MODE_UNAVAILABLE"));
    Ok(())
  }

  #[tokio::test]
  async fn service_search_dispatch_honors_us_only_context() -> Result<(), Box<dyn std::error::Error>>
  {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let us_provider = test_provider(
      "svc-us-only",
      20,
      vec![SearchKind::Web],
      Arc::clone(&calls),
      Some(crate::service::search_providers::web_response(
        "https://svc-us-only.test/hit",
        "US",
      )),
    )
    .supports_us_only();
    let plain = test_provider(
      "svc-us-plain",
      10,
      vec![SearchKind::Web],
      Arc::clone(&calls),
      Some(crate::service::search_providers::web_response(
        "https://svc-us-plain.test/hit",
        "Plain",
      )),
    );
    let service = test_service(
      crate::service::Extension::new("test")
        .search_provider(us_provider)
        .search_provider(plain.clone()),
    )?;
    let us_ctx = crate::request_context::RequestContext {
      team_id: "team-us".into(),
      flags: Some(json!({"usOnly": true})),
      ..Default::default()
    };
    let scrape: ScrapeResultFn =
      Arc::new(|url, _options, _retention| Box::pin(async move { fixture_outcome(&url) }));
    let body = json!({"query": "rust", "sources": ["web"]});
    let response = Box::pin(crate::request_context::scope(us_ctx, {
      let service = Arc::clone(&service);
      let scrape = Arc::clone(&scrape);
      let body = body.clone();
      async move {
        let config = Config::from_env();
        run_search_request(&config, Some(service), body, scrape).await
      }
    }))
    .await
    .map_err(|error| format!("{error:?}"))?;
    let bytes = axum::body::to_bytes(response.into_body(), 2_000_000).await?;
    let parsed: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
      parsed["data"]["web"][0]["url"],
      json!("https://svc-us-only.test/hit")
    );
    assert_eq!(
      calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone(),
      vec!["svc-us-only:Web:rust"]
    );

    // Without a US-capable provider the request is refused, not routed to a
    // non-capable provider or built-in fallback.
    let plain_only = test_service(crate::service::Extension::new("test").search_provider(plain))?;
    let us_ctx = crate::request_context::RequestContext {
      team_id: "team-us".into(),
      flags: Some(json!({"usOnly": true})),
      ..Default::default()
    };
    let result = Box::pin(crate::request_context::scope(us_ctx, {
      let service = Arc::clone(&plain_only);
      let scrape = Arc::clone(&scrape);
      async move {
        let config = Config::from_env();
        run_search_request(&config, Some(service), body, scrape).await
      }
    }))
    .await;
    let response = match result {
      Ok(response) => response,
      Err(error) => error.into_response(),
    };
    assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 2_000_000).await?;
    let parsed: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(parsed["code"], json!("US_ONLY_UNAVAILABLE"));
    Ok(())
  }

  #[tokio::test]
  async fn service_provider_receives_legacy_and_page_query_flags()
  -> Result<(), Box<dyn std::error::Error>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_provider = Arc::clone(&seen);
    let provider = crate::service::SearchProvider::new(
      "svc-flags",
      10,
      vec![SearchKind::Web],
      move |_source, query| {
        let seen = Arc::clone(&seen_provider);
        async move {
          seen
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((query.legacy, query.page));
          Some(crate::service::search_providers::web_response(
            "https://svc-flags.test/hit",
            "Flags",
          ))
        }
      },
    );
    let service = test_service(crate::service::Extension::new("test").search_provider(provider))?;
    let query = SearchQuery {
      query: "legacy".into(),
      num_results: 5,
      tbs: None,
      filter: None,
      lang: None,
      country: None,
      location: None,
      safe: None,
      timeout: 5_000,
      include_domains: Vec::new(),
      exclude_domains: Vec::new(),
      legacy: true,
      page: Some(3),
    };
    let response = service_search_response(
      &service,
      SearchKind::Web,
      query,
      SearchDispatchOptions::default(),
    )
    .await
    .expect("dispatch succeeds");
    assert!(response.is_some());
    assert_eq!(
      seen
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone(),
      vec![(true, Some(3))]
    );
    Ok(())
  }
}
