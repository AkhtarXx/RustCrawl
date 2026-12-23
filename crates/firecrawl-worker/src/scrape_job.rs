//! The scrape job processor, ported from `processJob` in
//! `apps/api/src/services/worker/scrape-worker.ts` and the error
//! serialization of `apps/api/src/lib/error-serde.ts`.
//!
//! Self-host scope: no billing/ACUC, no blocklist, no SERP warnings, no job
//! store — those paths are cloud-only. What remains is the full crawl-member
//! behavior: redirect guarding, URL locking, link discovery, crawl bookkeeping
//! and the per-page webhooks.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use url::Url;

use firecrawl_scrape::internal::{InternalOptions, V1OriginalFormat};
use firecrawl_scrape::meta::Engine;
use firecrawl_telemetry::opentelemetry::KeyValue;
use firecrawl_types::error::ScrapeFailure;
use firecrawl_types::error_transport::TransportedFailure;
use firecrawl_types::request_context::{
  RequestContext, crawl_context, job_context, scope, stored_zero_data_retention,
};
use firecrawl_types::{Document, ScrapeOptions};

use crate::WorkerError;
use crate::crawl_state::{
  normalize_url, stored_crawler_bool, stored_crawler_number, stored_crawler_option,
  stored_number_value, strip_non_route_hash,
};
use crate::webhook::{WebhookEvent, WebhookPayload};

/// `serializeThrownError` for a pipeline failure: `CODE|JSON` with the
/// subclass-specific fields its registered class serializes (timeout
/// `processing`, denial `reason`/`robotsBlockedUrl`, SSL flags, retry stats,
/// engine fallback list, …), kept within the queue's 90 KiB reason limit.
pub(crate) fn serialize_failure(failure: &ScrapeFailure) -> String {
  TransportedFailure::from_failure(failure).serialize()
}

/// `serializeThrownError` for plain `Error` throws (e.g. "Crawl not found"):
/// they cross the queue as `UNKNOWN_ERROR` wrapped by the original
/// `UnknownError` constructor.
pub(crate) fn serialize_plain_error(message: &str) -> String {
  TransportedFailure::from_failure(&ScrapeFailure::Unknown {
    inner: message.to_string(),
  })
  .serialize()
}

/// Fails a job terminally: `Unrecoverable` skips BullMQ retries and its
/// Display is the raw message, so `failedReason` stores the serialized error
/// exactly like the original's queue did.
pub(crate) fn job_error(message: String) -> bullmq::Error {
  bullmq::Error::Unrecoverable(message)
}

/// A job-level infrastructure failure worth retrying.
pub(crate) fn retryable_error(message: String) -> bullmq::Error {
  bullmq::Error::ProcessingError(message)
}

fn value_str(value: &Value, keys: &[&str]) -> Option<String> {
  keys
    .iter()
    .find_map(|key| value.get(*key).and_then(Value::as_str))
    .map(str::to_string)
}

fn value_str_or(value: &Value, keys: &[&str], default: &str) -> String {
  value_str(value, keys).unwrap_or_else(|| default.to_string())
}

/// The job payload, parsed off the wire with the original's key spellings
/// (`team_id`, `crawl_id`, `scrapeOptions`/`options`, `internalOptions`/
/// `internal`, `crawlerOptions`). Presence of non-null `crawlerOptions`
/// marks a crawl member; `crawl_id` without them marks a batch member —
/// exactly the original's `job.data.crawlerOptions !== null` discriminator.
#[derive(Debug, Clone)]
pub(crate) struct ScrapeJobInput {
  pub url: String,
  pub options: ScrapeOptions,
  pub team_id: String,
  pub crawl_id: Option<String>,
  pub origin: Option<String>,
  pub sitemap_url: Option<String>,
  pub crawler_options: Option<Value>,
  /// `isCrawlSourceScrape`: this is the crawl's start page.
  pub is_source: bool,
  pub webhook: Option<Value>,
  pub internal: Value,
  /// ZDR flag off the payload (the original's `ctx.zeroDataRetention`),
  /// read from the common fields or the internal options.
  pub zero_data_retention: bool,
  /// W3C trace context serialized by the API (the original's
  /// `job.data.traceContext`), now riding the internal options in this port.
  pub trace_context: Option<firecrawl_telemetry::SerializedTraceContext>,
  /// The request context the job runs under, recovered from the payload's
  /// `ctx` or its legacy fields via `job_context`.
  pub request_context: RequestContext,
}

impl ScrapeJobInput {
  pub(crate) fn parse(data: &Value) -> Result<Self, WorkerError> {
    let url = value_str_or(data, &["url"], "");
    if url.is_empty() {
      return Err(WorkerError::InvalidJob(
        "scrape job is missing its URL".to_string(),
      ));
    }
    let options = data
      .get("options")
      .or_else(|| data.get("scrapeOptions"))
      .cloned()
      .unwrap_or_else(|| json!({}));
    let options: ScrapeOptions = serde_json::from_value(options)
      .map_err(|err| WorkerError::InvalidJob(format!("invalid scrapeOptions: {err}")))?;
    let internal = data
      .get("internal")
      .or_else(|| data.get("internalOptions"))
      .cloned()
      .unwrap_or_else(|| json!({}));
    let trace_context = data
      .get("traceContext")
      .and_then(|value| serde_json::from_value(value.clone()).ok())
      .or_else(|| {
        internal
          .get("traceContext")
          .and_then(|value| serde_json::from_value(value.clone()).ok())
      });
    let request_context = job_context(data);
    // Nested `ctx.zeroDataRetention` wins over the legacy top-level and
    // internal-options spellings, like `storedZeroDataRetention`.
    let zero_data_retention = stored_zero_data_retention(data)
      .or_else(|| internal.get("zeroDataRetention").and_then(Value::as_bool))
      .unwrap_or(false);
    let team_id = data
      .get("ctx")
      .and_then(|ctx| ctx.get("teamId"))
      .and_then(Value::as_str)
      .filter(|team| !team.is_empty())
      .map(str::to_string)
      .or_else(|| value_str(data, &["team_id", "teamId"]).filter(|team| !team.is_empty()))
      .unwrap_or_default();
    Ok(Self {
      url,
      options,
      team_id,
      crawl_id: value_str(data, &["crawl_id", "crawlId"]),
      origin: value_str(data, &["origin"]),
      sitemap_url: value_str(data, &["sitemapUrl", "sitemap_url"]),
      crawler_options: data
        .get("crawlerOptions")
        .filter(|value| !value.is_null())
        .cloned(),
      is_source: data
        .get("isCrawlSourceScrape")
        .and_then(Value::as_bool)
        .unwrap_or(false),
      webhook: data
        .get("webhook")
        .filter(|value| !value.is_null())
        .cloned(),
      zero_data_retention,
      trace_context,
      internal,
      request_context,
    })
  }
}

/// Builds the scrape crate's `InternalOptions` from the job's serializable
/// mirror (`ScrapeJobInternal`), falling back to the stored crawl's
/// `internalOptions`.
fn internal_options(input: &ScrapeJobInput, stored: Option<&Value>) -> InternalOptions {
  let source = if input
    .internal
    .as_object()
    .is_some_and(|fields| !fields.is_empty())
  {
    Some(&input.internal)
  } else {
    stored.and_then(|sc| sc.get("internalOptions"))
  };
  let field = |name: &str| source.and_then(|value| value.get(name));
  let force_engine = field("forceEngine")
    .and_then(Value::as_array)
    .map(|engines| {
      engines
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|name| {
          Engine::ALL
            .into_iter()
            .find(|engine| engine.as_str() == name)
        })
        .collect::<Vec<Engine>>()
    })
    .unwrap_or_default();
  InternalOptions {
    team_id: field("teamId")
      .and_then(Value::as_str)
      .map(str::to_string)
      .unwrap_or_else(|| input.team_id.clone()),
    crawl_id: input.crawl_id.clone(),
    priority: field("priority").and_then(Value::as_u64).map(|p| p as u32),
    force_engine,
    extra_force_engines: field("forceEngine")
      .and_then(Value::as_array)
      .map(|engines| {
        engines
          .iter()
          .filter_map(Value::as_str)
          .map(str::to_string)
          .collect::<Vec<String>>()
      })
      .unwrap_or_default(),
    profile: field("profile").and_then(Value::as_str).map(str::to_string),
    max_age: field("maxAge").and_then(Value::as_u64),
    min_age: field("minAge").and_then(Value::as_u64),
    lockdown: field("lockdown").and_then(Value::as_bool).unwrap_or(false),
    agent_index_only: field("agentIndexOnly")
      .and_then(Value::as_bool)
      .unwrap_or(false),
    zero_data_retention: input.zero_data_retention
      || field("zeroDataRetention")
        .and_then(Value::as_bool)
        .unwrap_or(false),
    atsv: field("atsv").and_then(Value::as_bool).unwrap_or(false),
    is_parse: field("isParse").and_then(Value::as_bool).unwrap_or(false),
    is_pre_crawl: field("isPreCrawl")
      .and_then(Value::as_bool)
      .unwrap_or(false),
    // The per-scrape robots opt-in (`ctx.checkRobotsOnScrape`) is a
    // cloud-only flag; self-host jobs never carry it.
    check_robots: None,
    robots_user_agent: None,
    unnormalized_source_url: field("unnormalizedSourceUrl")
      .and_then(Value::as_str)
      .map(str::to_string),
    v1_original_format: match field("v1OriginalFormat").and_then(Value::as_str) {
      Some("extract") => Some(V1OriginalFormat::Extract),
      Some("json") => Some(V1OriginalFormat::Json),
      _ => None,
    },
    llm_function_id: field("llmFunctionId")
      .and_then(Value::as_str)
      .map(str::to_string),
    json_grounding: None,
    // Uploads ride `/v2/parse` requests in-memory, never queue jobs.
    uploaded_file: None,
  }
}

/// The spelling permutations of a URL, via the queue crate's port of
/// `generateURLPermutations`. An unparsable URL (which the original's
/// `new URL` would throw on) falls back to its normalized spelling alone so
/// the visited-set guard still runs.
fn url_permutations(normalized: &str) -> Vec<String> {
  match Url::parse(normalized) {
    Ok(parsed) => firecrawl_queue::crawl_store::generate_url_permutations(&parsed)
      .into_iter()
      .map(|url| url.to_string())
      .collect(),
    Err(_) => vec![normalized.to_string()],
  }
}

/// `crawlToCrawler` reduced to its self-host core: builds the crawler from
/// the stored crawl's options and the robots.txt fetched when it started.
/// `job_options` are the job's own crawler options, which carry how deep in
/// the discovery tree its page is.
pub(crate) fn build_crawler(
  config: &firecrawl_types::Config,
  stored: &Value,
  job_options: Option<&Value>,
) -> Result<firecrawl_crawler::Crawler, bullmq::Error> {
  let origin_url = stored
    .get("originUrl")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let crawler_options = json!({
    // Number fields pass the stored value through so int-typed
    // `CrawlerOptions` fields keep receiving ints.
    "limit": stored_number_value(stored, "limit", 10_000),
    "maxDepth": stored_number_value(stored, "maxDepth", 10),
    "maxDiscoveryDepth": stored_crawler_option(stored, "maxDiscoveryDepth", "maxDiscoveryDepth"),
    "currentDiscoveryDepth": discovery_depth(job_options),
    "includePaths": stored_crawler_option(stored, "includePaths", "includes")
      .and_then(Value::as_array)
      .cloned()
      .unwrap_or_default(),
    "excludePaths": stored_crawler_option(stored, "excludePaths", "excludes")
      .and_then(Value::as_array)
      .cloned()
      .unwrap_or_default(),
    "allowExternalLinks": stored_crawler_bool(stored, "allowExternalLinks")
      || stored_crawler_bool(stored, "allowExternalContentLinks"),
    "allowSubdomains": stored_crawler_bool(stored, "allowSubdomains"),
    "allowBackwardCrawling": stored_crawler_bool(stored, "allowBackwardCrawling"),
    "ignoreSitemap": stored_crawler_bool(stored, "ignoreSitemap"),
    "sitemapOnly": stored_crawler_bool(stored, "sitemapOnly"),
    "ignoreRobotsTxt": stored_crawler_bool(stored, "ignoreRobotsTxt"),
    "ignoreQueryParameters": stored_crawler_bool(stored, "ignoreQueryParameters"),
    "deduplicateSimilarURLs": stored_crawler_bool(stored, "deduplicateSimilarURLs"),
    "regexOnFullURL": stored_crawler_bool(stored, "regexOnFullURL"),
    "robotsUserAgent": stored_crawler_option(stored, "robotsUserAgent", "robotsUserAgent")
      .and_then(Value::as_str),
  });
  let options: firecrawl_crawler::CrawlerOptions = serde_json::from_value(crawler_options)
    .map_err(|err| retryable_error(format!("invalid crawlerOptions: {err}")))?;
  let mut crawler = firecrawl_crawler::Crawler::new(config.clone(), origin_url, options);
  if let Some(headers) = stored
    .pointer("/scrapeOptions/headers")
    .and_then(|headers| serde_json::from_value(headers.clone()).ok())
  {
    crawler = crawler.with_headers(&headers);
  }
  if let Some(robots) = stored.get("robots").and_then(Value::as_str) {
    crawler.import_robots_txt(robots);
  }
  Ok(crawler)
}

/// `crawlerOptions.currentDiscoveryDepth ?? 0`.
fn discovery_depth(options: Option<&Value>) -> u64 {
  options
    .and_then(|options| options.get("currentDiscoveryDepth"))
    .and_then(Value::as_u64)
    .unwrap_or(0)
}

/// The crawl's pacing: how many pages may run at once (`None` = no cap) and
/// the pause between pages. A delay implies one page at a time.
fn crawl_pacing(stored: &Value) -> (Option<u32>, Duration) {
  let delay = stored_crawler_number(stored, "delay").unwrap_or(0.0);
  if let Ok(delay) = Duration::try_from_secs_f64(delay)
    && !delay.is_zero()
  {
    return (Some(1), delay);
  }
  let slots = stored
    .get("maxConcurrency")
    .and_then(Value::as_u64)
    .map(|slots| u32::try_from(slots).unwrap_or(u32::MAX).max(1));
  (slots, Duration::ZERO)
}

/// How long a page waits before asking for a crawl slot again. It grows with
/// the backlog, so a large paced crawl keeps Redis at a few polls a second.
fn slot_retry_delay(wait: Duration, outstanding: u64) -> Duration {
  let spread = Duration::from_millis(outstanding.saturating_mul(200)).min(Duration::from_secs(30));
  let spread = spread.max(Duration::from_millis(500));
  wait.saturating_add(spread.mul_f64(rand::random::<f64>()))
}

/// `processJobInternal` + `processJob`: the BullMQ processor for the
/// `scrape` / `single_urls` / `batch_scrape` job names, wrapped like the
/// original — "Restore trace context if available and execute within span.
/// The ZDR context is applied either way so nothing below records for ZDR
/// jobs" (`withZeroDataRetention` → `withTraceContextAsync` →
/// `withSpan("worker.scrape.process", …)`, scrape-worker.ts), plus the
/// `jobDurationSeconds` / `recordScrapeJobFinished` metrics
/// (`jobDurationSeconds` is recorded by `dispatch` around every job kind).
/// Defers a paced crawl page to a later timestamp. BullMQ moves the real job
/// back to the delayed set; the FoundationDB worker records the timestamp and
/// sleeps while its lease heartbeat keeps the claim alive.
pub(crate) trait JobDelay: Send + Sync {
  fn defer(
    &self,
    timestamp_ms: u64,
  ) -> Pin<Box<dyn Future<Output = Result<(), bullmq::Error>> + Send + '_>>;
}

impl JobDelay for bullmq::Job {
  fn defer(
    &self,
    timestamp_ms: u64,
  ) -> Pin<Box<dyn Future<Output = Result<(), bullmq::Error>> + Send + '_>> {
    Box::pin(async move { bullmq::Job::move_to_delayed(self, timestamp_ms).await })
  }
}
pub(crate) async fn process_scrape_job(
  state: Arc<crate::WorkerState>,
  job_id: String,
  data: Value,
  delay: Arc<dyn JobDelay>,
) -> Result<Value, bullmq::Error> {
  let input = ScrapeJobInput::parse(&data)
    .map_err(|err| job_error(serialize_plain_error(&err.to_string())))?;
  tracing::info!(job_id = %job_id, url = %input.url, crawl_id = ?input.crawl_id, "🐂 Worker taking job");

  let mode = value_str_or(&data, &["mode", "jobKind"], "single_urls");
  let attributes = vec![
    // `KeyValue` values take `&'static str` only, so the borrowed job id
    // is cloned into an owned string like the other attributes.
    KeyValue::new("worker.job_id", job_id.to_string()),
    KeyValue::new("worker.mode", mode.clone()),
    KeyValue::new("worker.team_id", input.team_id.clone()),
    KeyValue::new(
      "worker.crawl_id",
      input.crawl_id.clone().unwrap_or_else(|| "none".to_string()),
    ),
    KeyValue::new("worker.url", input.url.clone()),
  ];

  // Cloned out so `input` can move into the wrapped body while the trace
  // context reference lives in the wrapper future.
  let trace_context = input.trace_context.clone();
  let zero_data_retention = input.zero_data_retention;
  let options = input.options.clone();
  let request_context = input.request_context.clone();
  let outcome = Box::pin(scope(
    request_context,
    firecrawl_telemetry::with_zero_data_retention(
      zero_data_retention,
      firecrawl_telemetry::with_trace_context_async(
        trace_context.as_ref(),
        firecrawl_telemetry::with_span_result(
          "scrape.job",
          attributes,
          process_scrape_job_scoped(
            Arc::clone(&state),
            job_id.clone(),
            input,
            Arc::clone(&delay),
          ),
        ),
      ),
    ),
  ))
  .await;
  // `job_duration_seconds` is recorded by `dispatch` for every job kind.
  // `recordScrapeJobFinished` is called by the success path and by
  // `handle_scrape_failure` for scrape failures; plain worker errors that
  // never reach that helper (Redis/worker faults the original's `processJob`
  // throws) still count as `result="other"` like the wrapper catch in
  // scrape-worker.ts. Delayed pacing re-queues are not finished attempts.
  if let Err(error) = &outcome
    && !matches!(
      error,
      bullmq::Error::Delayed | bullmq::Error::Unrecoverable(_)
    )
  {
    firecrawl_telemetry::record_scrape_job_finished_other(&options);
  }
  outcome
}

/// The unwrapped job body (`processJobWithTracing`'s `processJob` half).
async fn process_scrape_job_scoped(
  state: Arc<crate::WorkerState>,
  job_id: String,
  mut input: ScrapeJobInput,
  delay: Arc<dyn JobDelay>,
) -> Result<Value, bullmq::Error> {
  // The stored crawl: fetched once, kept as JSON for field reads.
  let mut stored = None;
  if let Some(crawl_id) = input.crawl_id.as_deref() {
    let sc = state
      .store
      .get_crawl(crawl_id)
      .await
      .map_err(|err| retryable_error(format!("{err}")))?;
    if sc.is_none() {
      // The gate half of crawl-state-metrics.ts: a live crawl member job was
      // admitted (here: picked up by the worker) but its stored crawl
      // document is gone.
      firecrawl_telemetry::record_crawl_state_missing(
        firecrawl_telemetry::CrawlStateSite::Gate,
        crawl_id,
      );
    }
    if sc.is_none() && input.crawler_options.is_some() {
      // Original throws "Crawl not found"; the catch path still does the
      // failure bookkeeping, so mirror that.
      return Err(
        handle_scrape_failure(
          Arc::clone(&state),
          job_id.clone(),
          input.clone(),
          ScrapeFailure::Unknown {
            inner: "Crawl not found".to_string(),
          },
        )
        .await,
      );
    }
    if let Some(sc) = sc {
      let value = serde_json::to_value(&sc).map_err(|err| retryable_error(format!("{err}")))?;
      // Recover crawl-scoped context from the stored crawl (its `ctx` or the
      // legacy fields) and let it supply a missing team or ZDR flag.
      let stored_ctx = crawl_context(&value);
      if input.team_id.is_empty() && !stored_ctx.team_id.is_empty() {
        input.team_id = stored_ctx.team_id.clone();
      }
      if !input.zero_data_retention
        && (stored_zero_data_retention(&value).unwrap_or(stored_ctx.zero_data_retention)
          || stored_ctx.zero_data_retention)
      {
        input.zero_data_retention = true;
        input.request_context.zero_data_retention = true;
      }
      let cancelled = value
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
      if cancelled {
        return Err(
          handle_scrape_failure(
            Arc::clone(&state),
            job_id.clone(),
            input.clone(),
            ScrapeFailure::JobCancelled,
          )
          .await,
        );
      }
      if input.webhook.is_none() {
        input.webhook = value
          .get("webhook")
          .filter(|value| !value.is_null())
          .cloned();
      }
      stored = Some(value);
    }
  }

  // Discovered and sitemap links were checked before they were queued. The
  // start URL was not, so check it before it is fetched.
  if input.is_source
    && let Some(stored) = stored.as_ref()
  {
    let crawler = build_crawler(&state.config, stored, None)?;
    if !crawler.is_robots_allowed(&input.url) {
      let failure = robots_denial(&input.url);
      return Err(
        handle_scrape_failure(Arc::clone(&state), job_id.clone(), input.clone(), failure).await,
      );
    }
  }

  let internal = internal_options(&input, stored.as_ref());

  // `delay` and `maxConcurrency`: a page whose crawl has no free slot goes
  // back to the queue instead of blocking a worker slot.
  let (slots, slot_delay) = stored
    .as_ref()
    .map(crawl_pacing)
    .unwrap_or((None, Duration::ZERO));
  let paced_crawl = slots.and(input.crawl_id.clone());
  if let (Some(slots), Some(crawl_id)) = (slots, paced_crawl.as_deref()) {
    let lease = input
      .options
      .timeout
      .map_or(DEFAULT_SLOT_LEASE, Duration::from_millis)
      .saturating_add(SLOT_LEASE_MARGIN);
    let wait = state
      .redis
      .acquire_crawl_slot(crawl_id, &job_id, slots, lease)
      .await
      .map_err(|err| retryable_error(format!("{err}")))?;
    if let Some(wait) = wait {
      let outstanding = state.redis.outstanding_jobs(crawl_id).await.unwrap_or(0);
      let retry_in = slot_retry_delay(wait, outstanding);
      let retry_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_add(retry_in);
      delay
        .defer(u64::try_from(retry_at.as_millis()).unwrap_or(u64::MAX))
        .await?;
      return Err(bullmq::Error::Delayed);
    }
  }
  let outcome = run_scrape(
    Arc::clone(&state),
    job_id.clone(),
    input.clone(),
    stored.clone(),
    internal,
  )
  .await;
  if let Some(crawl_id) = paced_crawl.as_deref()
    && let Err(err) = state
      .redis
      .release_crawl_slot(crawl_id, &job_id, slot_delay)
      .await
  {
    tracing::warn!(
      ?err,
      crawl_id,
      job_id,
      "Failed to release the crawl slot; its lease expires"
    );
  }
  outcome
}

/// Lease of a crawl slot for a page without a `timeout`: longer than the
/// engine waterfall's own five-minute deadline.
const DEFAULT_SLOT_LEASE: Duration = Duration::from_secs(540);
const SLOT_LEASE_MARGIN: Duration = Duration::from_secs(60);

/// `new CrawlDenialError(DenialReason.ROBOTS_TXT, { robotsBlockedUrl })`.
fn robots_denial(url: &str) -> ScrapeFailure {
  ScrapeFailure::CrawlDenial {
    reason: firecrawl_crawler::DenialReason::RobotsTxt
      .message()
      .to_string(),
    robots_blocked_url: Some(url.to_string()),
  }
}

/// Scrapes the page and finishes the job.
async fn run_scrape(
  state: Arc<crate::WorkerState>,
  job_id: String,
  input: ScrapeJobInput,
  stored: Option<Value>,
  internal: InternalOptions,
) -> Result<Value, bullmq::Error> {
  // The Redis lease is shared across workers processing the same team's jobs.
  let limit = match &state.modules.team_limit {
    Some(resolve) => resolve(input.team_id.clone())
      .await
      .map(|limit| limit as usize),
    None => crate::concurrency::TeamConcurrencyLimiter::limit_for(&state.config),
  };
  let permit = match state
    .concurrency
    .acquire(&input.team_id, &job_id, limit, None)
    .await
  {
    Ok(permit) => permit,
    Err(error) => return Err(retryable_error(error.to_string())),
  };

  // Link discovery needs the page's HTML whatever formats were requested,
  // like runWebScraper.ts; `finish_scrape_job` drops it again.
  let mut options = input.options.clone();
  if input.crawler_options.is_some() && !options.has_format("rawHtml") {
    options
      .formats
      .push(firecrawl_types::options::Format::RawHtml);
  }
  let work_state = Arc::clone(&state);
  let work_job_id = job_id.clone();
  let work_input = input.clone();
  let work_stored = stored.clone();
  let work = Box::pin(async move {
    let document = match firecrawl_scrape::scrape(
      work_job_id.clone(),
      work_input.url.clone(),
      options,
      internal,
      &work_state.config,
    )
    .await
    {
      Ok(document) => document,
      Err(failure) => {
        return Err(
          handle_scrape_failure(
            Arc::clone(&work_state),
            work_job_id.clone(),
            work_input.clone(),
            failure,
          )
          .await,
        );
      }
    };
    Box::pin(finish_scrape_job(
      work_state,
      work_job_id,
      work_input,
      work_stored,
      document,
    ))
    .await
  });
  let result = permit
    .run(work)
    .await
    .map_err(|error| retryable_error(error.to_string()))?;
  if result.is_ok() {
    state.store.record_most_recent_success(&input.team_id).await;
    firecrawl_telemetry::record_scrape_job_finished(&input.options, None);
  }
  result
}

/// The success half of `processJob`: rawHtml hygiene, redirect guarding, link
/// discovery, crawl bookkeeping, page webhook, and the document as the job's
/// return value (which is what crawl-logic.ts reads back via `getJobs`).
async fn finish_scrape_job(
  state: Arc<crate::WorkerState>,
  job_id: String,
  input: ScrapeJobInput,
  stored: Option<Value>,
  mut document: Document,
) -> Result<Value, bullmq::Error> {
  let raw_html = document.raw_html.clone().unwrap_or_default();
  if !input.options.has_format("rawHtml") {
    // Original: `delete doc.rawHtml` unless the caller asked for it.
    document.raw_html = None;
  }

  if let Some(crawl_id) = input.crawl_id.clone() {
    // The original re-reads the crawl after scraping so a cancellation that
    // landed mid-scrape is honored before link discovery runs.
    let fresh = state
      .store
      .get_crawl(&crawl_id)
      .await
      .map_err(|err| retryable_error(format!("{err}")))?;
    let stored_value = match fresh {
      Some(sc) => Some(serde_json::to_value(&sc).map_err(|err| retryable_error(format!("{err}")))?),
      None => stored.clone(),
    };
    let Some(stored) = stored_value.as_ref() else {
      return serde_json::to_value(&document).map_err(|err| retryable_error(format!("{err}")));
    };
    let cancelled = stored
      .get("cancelled")
      .and_then(Value::as_bool)
      .unwrap_or(false);
    let sitemap_only = stored_crawler_bool(stored, "sitemapOnly");
    let ignore_query = stored_crawler_bool(stored, "ignoreQueryParameters");
    let max_depth = stored_crawler_number(stored, "maxDepth").unwrap_or(10.0) as usize;

    if input.crawler_options.is_some() && !cancelled {
      let crawler = build_crawler(&state.config, stored, input.crawler_options.as_ref())?;
      let max_depth = u32::try_from(max_depth).unwrap_or(u32::MAX);

      // --- redirect handling (scrape-worker.ts "Was redirected" block) ------
      let doc_url = document.metadata.url.clone();
      let source_url = document.metadata.source_url.clone();
      if let (Some(doc_url), Some(source_url)) = (doc_url.as_deref(), source_url.as_deref()) {
        let normalized_doc = normalize_url(doc_url, ignore_query);
        let normalized_source = normalize_url(source_url, ignore_query);
        if normalized_doc != normalized_source {
          let redirected = strip_non_route_hash(doc_url);
          // The engine has already followed the redirect, so this can only
          // keep a disallowed target out of the crawl.
          if !crawler.is_robots_allowed(&redirected) {
            let failure = robots_denial(&redirected);
            return Err(
              handle_scrape_failure(Arc::clone(&state), job_id.clone(), input.clone(), failure)
                .await,
            );
          }
          // The start page may redirect anywhere; the crawl follows it.
          let allowed = crawler.filter_url(&redirected, source_url, false).allowed;
          if !allowed && !input.is_source {
            let reason = format!(
              "The URL you requested redirected to a different URL (\"{doc_url}\"), but that redirected URL is not allowed by your crawl configuration (includePaths, excludePaths, allowBackwardCrawling, or other filters). The original URL was \"{source_url}\". To include this redirected URL, adjust your crawl options to allow it."
            );
            return Err(
              handle_scrape_failure(
                state,
                job_id,
                input,
                ScrapeFailure::CrawlDenial {
                  reason,
                  robots_blocked_url: None,
                },
              )
              .await,
            );
          }

          // Cross-domain redirect: re-point the crawl's origin, like the
          // original's `sc.originUrl = doc.metadata.url; saveCrawl(...)`.
          let doc_host = firecrawl_queue::crawl_store::normalize_url_only_hostname(doc_url);
          let source_host = firecrawl_queue::crawl_store::normalize_url_only_hostname(source_url);
          if input.is_source && doc_host != source_host {
            let mut updated = serde_json::to_value(stored).unwrap_or(Value::Null);
            if let Some(fields) = updated.as_object_mut() {
              fields.insert("originUrl".to_string(), Value::String(doc_url.to_string()));
            }
            match serde_json::from_value::<firecrawl_queue::StoredCrawl>(updated) {
              Ok(sc) => {
                if let Err(err) = state.store.save_crawl(&crawl_id, &sc).await {
                  tracing::warn!(
                    ?err,
                    ?crawl_id,
                    "Failed to update origin URL after redirect"
                  );
                }
              }
              Err(err) => tracing::warn!(?err, ?crawl_id, "Stored crawl changed shape mid-crawl"),
            }
          }

          // Prevent the redirect target from being visited again: SADD the
          // permutation set; a short count means another job already claimed
          // it (`RacedRedirectError`).
          let doc_permutations = url_permutations(&normalized_doc);
          let source_permutations = url_permutations(&normalized_source);
          if doc_permutations != source_permutations && !doc_permutations.is_empty() {
            let added = state
              .redis
              .visited_add_many(&crawl_id, &doc_permutations)
              .await
              .map_err(|err| retryable_error(format!("{err}")))?;
            if added != doc_permutations.len() as u64 {
              tracing::warn!(job_id, "🐂 Job got redirect raced, silently failing");
              return Err(
                handle_scrape_failure(state, job_id, input, ScrapeFailure::RacedRedirect).await,
              );
            }
          }
        }
      }

      // --- link discovery ----------------------------------------------------
      let base_url = doc_url.or(source_url).unwrap_or_else(|| input.url.clone());
      crawler.set_base_url(&base_url);
      if !sitemap_only {
        let links = crawler.extract_links_from_content(
          &raw_html,
          &base_url,
          document.metadata.content_type.as_deref(),
        );
        let filtered =
          crawler.filter_links_detailed(links, usize::MAX, max_depth, false, false, false);
        tracing::debug!(job_id, links = filtered.links.len(), "Discovered links");
        record_robots_blocked(
          Arc::clone(&state),
          crawl_id.clone(),
          filtered.robots_blocked.clone(),
        )
        .await;
        enqueue_discovered_jobs(
          Arc::clone(&state),
          input.clone(),
          stored.clone(),
          crawl_id.clone(),
          filtered.links,
        )
        .await?;
      }

      // The start page must itself pass the crawl's filters. Checked after
      // discovery, so its links are crawled either way.
      if input.is_source {
        let source = strip_non_route_hash(&base_url);
        let filtered =
          crawler.filter_links_detailed(vec![source.clone()], 1, max_depth, false, false, true);
        if filtered.links.is_empty() {
          let reason = filtered.denial_reasons.get(&source).cloned().unwrap_or_else(|| {
            format!(
              "The source URL (\"{source}\") you provided as the starting point for this crawl is not allowed by your own crawl configuration. This can happen if your includePaths, excludePaths, maxDepth, or other filters exclude the starting URL itself. Please check your crawl configuration to ensure the starting URL is allowed."
            )
          });
          let robots_blocked_url = filtered.robots_blocked.contains(&source).then_some(source);
          let failure = ScrapeFailure::CrawlDenial {
            reason,
            robots_blocked_url,
          };
          return Err(handle_scrape_failure(state, job_id, input, failure).await);
        }
      }
    }

    // Page webhooks describe the scrape. The worker records crawl completion
    // separately once BullMQ has stored the result.
    let stored_ctx = crawl_context(stored);
    let team_id = if stored_ctx.team_id.is_empty() {
      stored
        .get("team_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
    } else {
      stored_ctx.team_id
    };
    let document_value = serde_json::to_value(&document).unwrap_or(Value::Null);
    let event = if input.crawler_options.is_some() {
      WebhookEvent::CrawlPage
    } else {
      WebhookEvent::BatchScrapePage
    };
    state.dispatch_webhook(
      input.webhook.as_ref(),
      &team_id,
      &crawl_id,
      WebhookPayload {
        event,
        success: true,
        data: Value::Array(vec![document_value]),
        error: None,
      },
    );
  }

  tracing::info!(job_id, "🐂 Job done");
  serde_json::to_value(&document).map_err(|err| retryable_error(format!("{err}")))
}

/// The discovered-links loop: lock each URL and enqueue a scrape job for it,
/// respecting the crawl limit exactly like scrape-worker.ts.
async fn enqueue_discovered_jobs(
  state: Arc<crate::WorkerState>,
  input: ScrapeJobInput,
  stored: Value,
  crawl_id: String,
  links: Vec<String>,
) -> Result<(), bullmq::Error> {
  if links.is_empty() {
    return Ok(());
  }
  let crawl_limit = stored_crawler_number(&stored, "limit");
  let mut remaining_limit = match crawl_limit {
    Some(limit) => {
      let visited = state
        .redis
        .visited_unique_count(&crawl_id)
        .await
        .map_err(|err| retryable_error(format!("{err}")))?;
      (limit as i64).saturating_sub(visited as i64)
    }
    None => i64::MAX,
  };
  let sc = state
    .store
    .get_crawl(&crawl_id)
    .await
    .map_err(|err| retryable_error(format!("{err}")))?;
  let Some(sc) = sc else {
    // Enqueueing discovered links is a gate check too: the crawl document
    // vanished between the page scrape and its link enqueue.
    firecrawl_telemetry::record_crawl_state_missing(
      firecrawl_telemetry::CrawlStateSite::Gate,
      &crawl_id,
    );
    return Ok(());
  };
  let options_value = stored
    .get("scrapeOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  let internal_value = stored
    .get("internalOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  let stored_ctx = crawl_context(&stored);
  let team_id = if stored_ctx.team_id.is_empty() {
    stored
      .get("team_id")
      .and_then(Value::as_str)
      .unwrap_or_default()
      .to_string()
  } else {
    stored_ctx.team_id
  };
  let job_ctx = stored.get("ctx").cloned();
  let is_crawl = stored
    .get("crawlerOptions")
    .map(|value| !value.is_null())
    .unwrap_or(false);
  // Discovered pages sit one hop deeper than the page that linked them.
  let mut crawler_options = stored
    .get("crawlerOptions")
    .filter(|value| !value.is_null())
    .cloned();
  if let Some(fields) = crawler_options.as_mut().and_then(Value::as_object_mut) {
    let depth = discovery_depth(input.crawler_options.as_ref()).saturating_add(1);
    fields.insert("currentDiscoveryDepth".to_string(), json!(depth));
  }

  for link in links {
    if remaining_limit <= 0 {
      break;
    }
    let locked = state
      .store
      .lock_url(&crawl_id, &sc, &link)
      .await
      .map_err(|err| retryable_error(format!("{err}")))?;
    if !locked {
      continue;
    }
    remaining_limit = remaining_limit.saturating_sub(1);

    let kind = if is_crawl {
      "single_urls"
    } else {
      "batch_scrape"
    };
    let new_job_id = match crate::enqueue_scrape_job(
      &state,
      crate::ScrapeJobSpec {
        kind,
        url: &link,
        options: &options_value,
        internal: &internal_value,
        team_id: &team_id,
        crawl_id: &crawl_id,
        origin: input.origin.as_deref(),
        crawler_options: crawler_options.as_ref(),
        is_source: false,
        ctx: job_ctx.as_ref(),
      },
      20,
    )
    .await
    {
      Ok(job_id) => job_id,
      Err(err) => {
        tracing::error!(?err, url = %link, "Failed to add discovered scrape job");
        continue;
      }
    };
    tracing::debug!(job_id = %new_job_id, url = %link, "Added job for URL");
  }
  Ok(())
}

async fn record_robots_blocked(
  state: Arc<crate::WorkerState>,
  crawl_id: String,
  urls: Vec<String>,
) {
  if let Err(err) = state.store.record_robots_blocked(&crawl_id, &urls).await {
    tracing::warn!(?err, crawl_id, "Failed to record robots-blocked URLs");
  }
}

/// The catch half of `processJob`: crawl bookkeeping for the failure, the
/// failure webhook, and the serialized error as the job's failure reason.
pub(crate) async fn handle_scrape_failure(
  state: Arc<crate::WorkerState>,
  job_id: String,
  input: ScrapeJobInput,
  failure: ScrapeFailure,
) -> bullmq::Error {
  // recordScrapeJobFinished lands before the failure bookkeeping, exactly
  // like the original's catch in processJobWithTracing.
  firecrawl_telemetry::record_scrape_job_finished(&input.options, Some(&failure));

  // recordError for failures that are not expected client/target outcomes —
  // the original's `classifyRequestOutcome(500, code) !== "platform_error"`
  // filter in nuq-worker-runner.ts (control signals and platform faults are
  // unexpected; the rest is the site's or the caller's doing).
  let unexpected = match failure.code() {
    Some(code) => {
      firecrawl_telemetry::classify_request_outcome(500, Some(code.as_str()))
        == firecrawl_telemetry::RequestOutcome::PlatformError
    }
    None => true,
  };
  if unexpected {
    let mut context =
      firecrawl_telemetry::ErrorContext::new(firecrawl_telemetry::ErrorSource::Worker);
    context.worker = Some("firecrawl-worker".to_string());
    context.job_id = Some(job_id.to_string());
    context.scrape_id = Some(job_id.to_string());
    context.crawl_id = input.crawl_id.clone();
    context.team_id = Some(input.team_id.clone());
    context.zdr = Some(input.zero_data_retention);
    firecrawl_telemetry::record_error(&failure, context);
  }

  match &failure {
    ScrapeFailure::Timeout { .. } => tracing::error!(job_id, "🐂 Job timed out"),
    ScrapeFailure::RacedRedirect => {
      tracing::warn!(job_id, "🐂 Job got redirect raced, silently failing");
    }
    ScrapeFailure::JobCancelled => {
      tracing::warn!(job_id, "🐂 Job got cancelled, silently failing")
    }
    _ => tracing::error!(job_id, failure = %failure, "🐂 Job errored"),
  }

  let ignore_query = input
    .crawler_options
    .as_ref()
    .map(|options| {
      options
        .get("ignoreQueryParameters")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    })
    .unwrap_or(false);
  let normalized = normalize_url(&input.url, ignore_query);

  if let Some(crawl_id) = input.crawl_id.clone() {
    if let ScrapeFailure::CrawlDenial {
      robots_blocked_url: Some(url),
      ..
    } = &failure
    {
      record_robots_blocked(Arc::clone(&state), crawl_id.clone(), vec![url.clone()]).await;
    }
    if let Err(err) = state
      .redis
      .visited_unique_remove(&crawl_id, &normalized)
      .await
    {
      tracing::warn!(
        ?err,
        ?crawl_id,
        "Failed to unmark visited URL after failure"
      );
    }

    // "at this point we don't have a document, send a minimal payload to let
    // users identify the errored URL" — the original's failure webhook.
    let metadata = json!({ "metadata": { "sourceURL": input.url } });
    let event = if input.crawler_options.is_some() {
      WebhookEvent::CrawlPage
    } else {
      WebhookEvent::BatchScrapePage
    };
    state.dispatch_webhook(
      input.webhook.as_ref(),
      &input.team_id,
      &crawl_id,
      WebhookPayload {
        event,
        success: false,
        data: Value::Array(vec![metadata]),
        error: Some(failure.message()),
      },
    );
  }

  job_error(serialize_failure(&failure))
}

#[cfg(test)]
mod tests {
  use super::*;
  use firecrawl_types::error::{
    JobProcessingStatus, ScrapeRetryLimitReason, ScrapeRetryStats, TimeoutProcessing,
    TimeoutProcessingState,
  };
  use firecrawl_types::error_transport::{TransportedFailure, class_for_code};

  #[test]
  fn worker_failure_serialization_round_trips_subclass_fields() {
    let processing = TimeoutProcessing {
      state: TimeoutProcessingState::ProcessingContinues,
      document_pages: Some(700),
      job_status: JobProcessingStatus::Running,
      estimated_remaining_seconds: 840,
      retry_after_seconds: 600,
      may_exceed_processing_window: Some(true),
    };
    let stats = ScrapeRetryStats {
      total_attempts: 4,
      add_feature_attempts: 1,
      ..ScrapeRetryStats::default()
    };
    let cases = [
      ScrapeFailure::CrawlDenial {
        reason: "Blocked by robots.txt".to_string(),
        robots_blocked_url: Some("https://example.com/private".to_string()),
      },
      ScrapeFailure::Timeout {
        processing: Some(processing.clone()),
      },
      ScrapeFailure::ssl(true, true),
      ScrapeFailure::ScrapeRetryLimit {
        reason: ScrapeRetryLimitReason::PdfAntibot,
        stats,
      },
      ScrapeFailure::NoEnginesLeft {
        engines: "fetch, playwright".to_string(),
      },
      ScrapeFailure::unsupported_file("application/zip"),
      ScrapeFailure::ExchangeRefused {
        code: firecrawl_types::error::ErrorCode::ThirdPartyDataNotEnabled,
        message: "provider disabled".to_string(),
      },
    ];
    for failure in cases {
      let wire = serialize_failure(&failure);
      let code = failure.code().expect("code").as_str();
      assert!(wire.starts_with(&format!("{code}|{{")), "{wire}");
      let parsed = TransportedFailure::parse(&wire).expect("worker wire parses");
      let class = class_for_code(code).expect("registered class");
      assert_eq!(parsed.class_name(), Some(class.name));
      let revived = parsed.to_failure().expect("registered failure revives");
      assert_eq!(revived.code(), failure.code());
      assert_eq!(revived.message(), failure.message());
      assert_eq!(serialize_failure(&revived), wire);
    }

    let denial = serialize_failure(&ScrapeFailure::CrawlDenial {
      reason: "Blocked by robots.txt".to_string(),
      robots_blocked_url: Some("https://example.com/private".to_string()),
    });
    let parsed = TransportedFailure::parse(&denial).expect("denial parses");
    assert_eq!(parsed.payload["reason"], json!("Blocked by robots.txt"));
    assert_eq!(
      parsed.payload["robotsBlockedUrl"],
      json!("https://example.com/private")
    );

    let timeout = serialize_failure(&ScrapeFailure::Timeout {
      processing: Some(processing),
    });
    let parsed = TransportedFailure::parse(&timeout).expect("timeout parses");
    assert_eq!(parsed.payload["processing"]["documentPages"], json!(700));
    assert_eq!(parsed.payload["processing"]["jobStatus"], json!("running"));
    assert_eq!(
      parsed.payload["processing"]["estimatedRemainingSeconds"],
      json!(840)
    );
  }

  #[test]
  fn scrape_job_context_uses_stored_ctx_and_legacy_fallbacks() {
    let with_ctx = json!({
      "mode": "single_urls",
      "url": "https://example.com/a",
      "team_id": "legacy-team",
      "zeroDataRetention": false,
      "internalOptions": {},
      "ctx": {
        "teamId": "ctx-team",
        "zeroDataRetention": true,
        "traceId": "trace-ctx"
      }
    });
    let input = ScrapeJobInput::parse(&with_ctx).expect("job parses");
    assert_eq!(input.team_id, "ctx-team");
    assert!(input.zero_data_retention);
    assert_eq!(input.request_context.team_id, "ctx-team");
    assert!(input.request_context.zero_data_retention);
    assert_eq!(input.request_context.trace_id, "trace-ctx");

    let legacy = json!({
      "mode": "single_urls",
      "url": "https://example.com/b",
      "team_id": "legacy-team",
      "zeroDataRetention": true,
      "internalOptions": {}
    });
    let input = ScrapeJobInput::parse(&legacy).expect("legacy job parses");
    assert_eq!(input.team_id, "legacy-team");
    assert!(input.zero_data_retention);
    assert_eq!(input.request_context.team_id, "legacy-team");
    assert!(input.request_context.zero_data_retention);

    let crawl = json!({
      "team_id": "crawl-team",
      "ctx": { "teamId": "crawl-ctx-team", "zeroDataRetention": true }
    });
    let crawl_ctx = crawl_context(&crawl);
    assert_eq!(crawl_ctx.team_id, "crawl-ctx-team");
    assert!(crawl_ctx.zero_data_retention);
    assert_eq!(stored_zero_data_retention(&crawl), Some(true));
  }

  #[test]
  fn worker_plain_errors_stay_unknown_errors() {
    let plain = serialize_plain_error("Crawl not found");
    let parsed = TransportedFailure::parse(&plain).expect("plain error parses");
    assert_eq!(parsed.code, "UNKNOWN_ERROR");
    assert!(
      parsed.payload["message"]
        .as_str()
        .is_some_and(|message| message.contains("Error details: \"Crawl not found\"."))
    );
    assert_eq!(
      parsed.to_failure(),
      Some(ScrapeFailure::Unknown {
        inner: "Crawl not found".to_string()
      })
    );
  }

  #[test]
  fn zero_data_retention_flows_into_scrape_internal_options() {
    let payload = json!({
      "url": "https://example.com",
      "internalOptions": { "teamId": "team-1", "zeroDataRetention": true }
    });
    let input = ScrapeJobInput::parse(&payload).expect("payload parses");
    assert!(input.zero_data_retention);
    let internal = internal_options(&input, None);
    assert!(internal.zero_data_retention);
    assert!(internal.zero_data_retention_active());

    let top_level = json!({
      "url": "https://example.com",
      "zeroDataRetention": true,
      "internalOptions": { "teamId": "team-1" }
    });
    let input = ScrapeJobInput::parse(&top_level).expect("payload parses");
    assert!(internal_options(&input, None).zero_data_retention);

    // Stored crawl internalOptions fallback when the job carries none.
    let plain = json!({
      "url": "https://example.com",
      "internalOptions": {}
    });
    let input = ScrapeJobInput::parse(&plain).expect("payload parses");
    assert!(!input.zero_data_retention);
    let stored = json!({
      "internalOptions": { "teamId": "team-1", "zeroDataRetention": true }
    });
    let internal = internal_options(&input, Some(&stored));
    assert!(internal.zero_data_retention);
    assert!(internal.zero_data_retention_active());

    let default_internal = internal_options(
      &ScrapeJobInput::parse(&json!({ "url": "https://example.com" })).expect("payload parses"),
      None,
    );
    assert!(!default_internal.zero_data_retention);
    assert!(!default_internal.zero_data_retention_active());
  }
}
