//! Endpoint handlers, ported from the v2 controllers of
//! `apps/api/src/controllers/v2/` (`scrape.ts`, `crawl.ts`, `crawl-status.ts`,
//! `crawl-status-ws.ts` (whose live stream lives in [`crate::ws`]; the
//! status handler here dispatches upgrade requests to it),
//! `crawl-cancel.ts`, `crawl-errors.ts`, `crawl-ongoing.ts`,
//! `batch-scrape.ts`, `map.ts`, `scrape-status.ts`, `queue-status.ts`,
//! `concurrency-check.ts`), the health endpoints of
//! `apps/api/src/controllers/health.ts`, and the admin controllers of
//! `apps/api/src/controllers/admin/`.
//!
//! Cross-crate seams (pinned in `CONVENTIONS.md`): queue and crawl-state
//! calls go through `firecrawl_queue::{QueueService, CrawlStore}`; the queue
//! payloads are built from the original's TS wire shapes (camel case, per the
//! pinned contracts) via `from_wire`; scrape execution goes through
//! `firecrawl_scrape::scrape` in-process; sitemap discovery for `/v2/map`
//! goes through `firecrawl_crawler::Crawler`.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{SecondsFormat, TimeZone, Utc};
use firecrawl_crawler::{Crawler, CrawlerOptions, extract_base_domain};
use firecrawl_queue::queue::QueueBackendKind;
use firecrawl_queue::{ScrapeJob, ScrapeJobData, StoredCrawl};
use firecrawl_scrape::internal::InternalOptions;
use firecrawl_types::document::{False, True};
use firecrawl_types::url::{
  check_and_update_url_for_map, is_same_domain, is_same_subdomain, validate_request_url,
};
use firecrawl_types::{Config, Document, ScrapeFailure, ScrapeOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::country::{ClientIp, check_country};
use crate::middleware::{ApiError, AppJson, error_contact, parse_strict, valid_job_id};
use crate::request_context::{
  Caller, RequestContext, crawl_context, current, job_context, scope, stored_zero_data_retention,
};
use crate::responses::{
  BatchScrapeResponse, ConcurrencyCheckResponse, CrawlCancelResponse, CrawlErrorEntry,
  CrawlErrorsResponse, CrawlResponse, CrawlStatusFailure, CrawlStatusResponse, MapDocument,
  MapResponse, OngoingCrawl, OngoingCrawlsResponse, QueueStatusResponse, ScrapeResponse,
  ScrapeStatusResponse,
};
use crate::service::Service;
use crate::service::http::{finalize_response, open_request};
use crate::service::modules::{
  BillingOperation, ChargeEvent, JobKind, JobOutcome, JobPriorityInput, JobRecord,
};
use crate::service::request::{
  BATCH_SCRAPE_REQUEST_KEYS, CRAWL_REQUEST_KEYS, MAP_REQUEST_KEYS, RequestKind, TranslatedRequest,
  translate_request,
};
use crate::state::{AppState, TEAM_ID};

/// The crawl TTL of `lib/crawl-redis.ts` (24h, everywhere).
const CRAWL_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// `CRAWL_STATUS_BYTES_LIMIT` from `controllers/v2/crawl-status.ts` (10 MiB).
const CRAWL_STATUS_BYTES_LIMIT: usize = 10 * 1024 * 1024;
/// `DEFAULT_CRAWL_STATUS_LIMIT` / `MAX_CRAWL_STATUS_LIMIT`.
pub(crate) const DEFAULT_CRAWL_STATUS_LIMIT: u64 = 100;
/// JS `Number.MAX_SAFE_INTEGER`, the bound on the `skip` query parameter.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
/// `MAX_MAP_LIMIT` from `controllers/v2/types.ts`.
const MAX_MAP_LIMIT: f64 = 100_000.0;
/// Batch scrape default job priority; jobs past a thousand URLs use the
/// raised base, from `controllers/v2/batch-scrape.ts`.
const BATCH_JOB_PRIORITY: i32 = 20;
const BATCH_LARGE_JOB_PRIORITY: i32 = 21;
const BATCH_LARGE_JOB_THRESHOLD: usize = 1000;

// ---------------------------------------------------------------------------
// Shared helpers.
// ---------------------------------------------------------------------------

fn now_ms() -> i64 {
  Utc::now().timestamp_millis()
}

/// The request context installed by the HTTP middleware, or the self-hosted
/// default when a handler is invoked directly (unit tests, embedders).
fn active_context() -> RequestContext {
  current().unwrap_or_default()
}

/// The team id of the active request context, falling back to the
/// self-hosted open-auth team when no context is in scope.
fn active_team_id() -> String {
  current()
    .map(|ctx| ctx.team_id)
    .filter(|team| !team.is_empty())
    .unwrap_or_else(|| TEAM_ID.to_string())
}

fn context_value(ctx: &RequestContext) -> Value {
  serde_json::to_value(ctx).unwrap_or(Value::Null)
}

/// Resolves a job priority through the service's `limits` module, falling
/// back to the base priority on an out-of-range override like the upstream
/// resolver does on an error. BullMQ's highest accepted priority is 2^21.
async fn resolve_job_priority(service: &Service, ctx: &RequestContext, base: i32) -> i32 {
  const MAX_JOB_PRIORITY: i32 = 2_097_152;
  let priority = service
    .modules
    .limits
    .job_priority(&JobPriorityInput {
      ctx: ctx.clone(),
      base,
    })
    .await;
  if (0..=MAX_JOB_PRIORITY).contains(&priority) {
    priority
  } else {
    tracing::warn!(
      priority,
      base,
      "limits module returned an invalid job priority"
    );
    base
  }
}

/// Builds the `JobRecord` core controllers register in the job store.
fn job_record(
  id: &str,
  kind: JobKind,
  ctx: &RequestContext,
  request_id: Option<String>,
  client_origin: Option<String>,
  estimated_jobs: Option<u32>,
  skip_nuq: bool,
  is_parse: bool,
) -> JobRecord {
  JobRecord {
    id: id.to_string(),
    kind,
    ctx: ctx.clone(),
    request_id,
    expires_at_ms: Some(now_ms().saturating_add(CRAWL_TTL_MS)),
    client_origin,
    estimated_jobs,
    job_access: None,
    url: None,
    credits_billed: None,
    time_taken_seconds: None,
    skip_nuq,
    is_parse,
  }
}

/// Logs a job-store registration failure without failing the request, like
/// the upstream `.catch(...)` around `jobStore.register`.
fn log_job_register_error(kind: JobKind, error: String) {
  tracing::error!(?kind, %error, "Failed to register job in the job store");
}

async fn register_job(service: &Service, job: &JobRecord) {
  if let Err(error) = service.modules.job_store.register(job).await {
    log_job_register_error(job.kind, error);
  }
}

fn job_store_error(error: String, operation: &str) -> ApiError {
  tracing::error!(%error, operation, "job store operation failed");
  ApiError::Internal {
    message: error_contact(&Uuid::now_v7().to_string()),
  }
}

async fn claim_idempotency(
  service: &Service,
  config: &Config,
  key: &str,
  ctx: &RequestContext,
) -> Result<bool, ApiError> {
  let module = &service.modules.idempotency;
  let env_redis_configured = std::env::var("REDIS_URL")
    .ok()
    .map(|value| value.trim().to_string())
    .is_some_and(|value| !value.is_empty());
  if module.uses_env_redis() && !env_redis_configured {
    // The default module reads REDIS_URL at call time; when it is unset,
    // keep the application-config Redis path used by self-hosted servers.
    return crate::middleware::claim_idempotency(config, key, &ctx.team_id).await;
  }
  module.claim(key, ctx).await.map_err(|error| {
    tracing::error!(%error, "idempotency claim failed");
    ApiError::Internal {
      message: error_contact(&Uuid::now_v7().to_string()),
    }
  })
}

/// `new Date(ms).toISOString()`: millisecond precision, `Z` suffix.
fn iso_ms(ms: i64) -> Option<String> {
  Utc
    .timestamp_millis_opt(ms)
    .single()
    .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// Renders a queue-crate error the way the original's error middleware treats
/// an unexpected infrastructure failure: log it, answer 500 UNKNOWN_ERROR.
fn queue_error(error: firecrawl_queue::QueueError) -> ApiError {
  match error {
    firecrawl_queue::QueueError::QueueFull(error) => ApiError::from(error),
    other => {
      tracing::error!(%other, "queue error");
      ApiError::Internal {
        message: error_contact(&Uuid::now_v7().to_string()),
      }
    }
  }
}

/// Builds a queue-crate payload from the original's TS wire shape. The
/// queue-crate serde structs mirror the payloads of `lib/crawl-redis.ts` and
/// `services/queue-jobs.ts` (camel case keys), so the JSON emitted here uses
/// exactly the keys those files write.
fn from_wire<T: serde::de::DeserializeOwned>(value: Value, what: &str) -> Result<T, ApiError> {
  match serde_json::from_value(value) {
    Ok(built) => Ok(built),
    Err(error) => {
      tracing::error!(%error, what, "failed to build queue payload");
      Err(ApiError::Internal {
        message: error_contact(&Uuid::now_v7().to_string()),
      })
    }
  }
}

/// Adapts an integer-like count from the queue crate without depending on
/// its exact integer width.
fn count_u64<T>(value: T) -> u64
where
  T: TryInto<u64>,
{
  value.try_into().unwrap_or(0)
}

/// Adapts a BullMQ `JobCounts` field (u64) into the response envelopes'
/// i64, clamping at `i64::MAX` on overflow (never in practice).
fn count_i64(value: u64) -> i64 {
  i64::try_from(value).unwrap_or(i64::MAX)
}

/// The original's request base (`${req.protocol}://${req.host}`). Forwarded
/// headers are trusted only when `EXPRESS_TRUST_PROXY` is non-zero, and a
/// configured public base URL (`PARSE_UPLOAD_PUBLIC_BASE_URL`) wins outright
/// so generated links cannot be poisoned through `Host` behind a proxy.
pub(crate) fn request_base(config: &Config, headers: &HeaderMap) -> String {
  let public_base = std::env::var("PARSE_UPLOAD_PUBLIC_BASE_URL")
    .ok()
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty());
  request_base_with(headers, config.express_trust_proxy, public_base.as_deref())
}

fn valid_host_header(host: &str) -> bool {
  !host.is_empty()
    && host.len() <= 255
    && host.bytes().all(|byte| {
      byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']' | b'_')
    })
}

pub(crate) fn request_base_with(
  headers: &HeaderMap,
  trust_proxy: usize,
  public_base_url: Option<&str>,
) -> String {
  if let Some(base) = public_base_url
    .map(str::trim)
    .filter(|base| !base.is_empty())
  {
    return base.trim_end_matches('/').to_string();
  }
  let protocol = if trust_proxy > 0 {
    match headers
      .get("x-forwarded-proto")
      .and_then(|value| value.to_str().ok())
      .and_then(|value| value.split(',').next())
      .map(|value| value.trim().to_ascii_lowercase())
      .as_deref()
    {
      Some("https") => "https",
      Some("http") => "http",
      _ => "http",
    }
  } else {
    "http"
  };
  let forwarded_host = if trust_proxy > 0 {
    headers
      .get("x-forwarded-host")
      .and_then(|value| value.to_str().ok())
      .and_then(|value| value.split(',').next())
      .map(str::trim)
      .filter(|host| valid_host_header(host))
  } else {
    None
  };
  let host = forwarded_host
    .or_else(|| {
      headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|host| valid_host_header(host))
    })
    .unwrap_or("localhost");
  format!("{protocol}://{host}")
}

fn default_origin() -> String {
  "api".to_string()
}

fn default_true() -> bool {
  true
}

fn default_scrape_options() -> ScrapeOptions {
  ScrapeOptions::default()
}

fn default_crawl_limit() -> f64 {
  10_000.0
}

fn default_map_limit() -> f64 {
  5_000.0
}

fn default_sitemap_mode() -> SitemapMode {
  SitemapMode::Include
}

/// `sitemap: z.enum(["skip", "include", "only"])` from
/// `controllers/v2/types.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SitemapMode {
  Skip,
  Include,
  Only,
}

impl SitemapMode {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Skip => "skip",
      Self::Include => "include",
      Self::Only => "only",
    }
  }
}

/// The `sitemap` wire value parsed back into the enum, for prompt-generated
/// options that arrive as raw JSON.
pub fn parse_sitemap_mode(value: &str) -> Option<SitemapMode> {
  match value {
    "skip" => Some(SitemapMode::Skip),
    "include" => Some(SitemapMode::Include),
    "only" => Some(SitemapMode::Only),
    _ => None,
  }
}

/// The `waitForRefine` zod refinement from `controllers/v2/types.ts`:
/// `waitFor` must not exceed half of `timeout`.
fn wait_for_refine(options: &ScrapeOptions) -> Result<(), String> {
  if let Some(timeout) = options.timeout
    && options.wait_for.millis() > timeout / 2
  {
    return Err("waitFor must not exceed half of timeout".to_string());
  }
  Ok(())
}

const CRAWL_KEYS: &[&str] = &CRAWL_REQUEST_KEYS;
const BATCH_KEYS: &[&str] = &BATCH_SCRAPE_REQUEST_KEYS;
const MAP_KEYS: &[&str] = &MAP_REQUEST_KEYS;

/// `webhookSchema`: a URL, or an object with a URL and known events.
fn validate_webhook(webhook: Option<&Value>) -> Result<(), ApiError> {
  let Some(webhook) = webhook.filter(|value| !value.is_null()) else {
    return Ok(());
  };
  let refuse = |message: &str| {
    Err(ApiError::BadRequest {
      message: message.to_string(),
    })
  };
  let url = webhook.as_str().or_else(|| webhook.get("url")?.as_str());
  if !url.is_some_and(|url| url::Url::parse(url).is_ok()) {
    return refuse("Bad Request");
  }
  let Some(fields) = webhook.as_object() else {
    return Ok(());
  };
  if fields
    .keys()
    .any(|key| !["url", "headers", "metadata", "events"].contains(&key.as_str()))
  {
    return refuse("webhook accepts only url, headers, metadata and events");
  }
  let known = |event: &Value| {
    event
      .as_str()
      .is_some_and(|event| ["completed", "failed", "page", "started"].contains(&event))
  };
  if let Some(events) = fields.get("events")
    && !events
      .as_array()
      .is_some_and(|events| events.iter().all(known))
  {
    return refuse("webhook events must be completed, failed, page or started");
  }
  let signs = |key: &String| key.eq_ignore_ascii_case("x-firecrawl-signature");
  if fields
    .get("headers")
    .and_then(Value::as_object)
    .is_some_and(|headers| headers.keys().any(signs))
  {
    return refuse("The following headers are not allowed: x-firecrawl-signature");
  }
  Ok(())
}

fn validate_max_concurrency(max_concurrency: Option<u32>) -> Result<(), ApiError> {
  if max_concurrency == Some(0) {
    return Err(ApiError::BadRequest {
      message: "maxConcurrency must be a positive integer".to_string(),
    });
  }
  Ok(())
}

/// `addPathRegexIssues`: the include/exclude caps and regex syntax.
fn validate_path_filters(include: &[String], exclude: &[String]) -> Result<(), ApiError> {
  match firecrawl_crawler::options::validate_path_patterns(include, exclude)
    .into_iter()
    .next()
  {
    Some(message) => Err(ApiError::BadRequest { message }),
    None => Ok(()),
  }
}

/// Validate literal destinations before allocating jobs. DNS and redirects
/// are independently checked again by the outgoing HTTP client.
fn admit_url(input: &str, allow_local: bool) -> Result<String, String> {
  let normalized = firecrawl_types::url::normalize_protocol(input);
  let target = url::Url::parse(&normalized).map_err(|_| "Bad Request")?;
  if !matches!(target.scheme(), "http" | "https") {
    return Err("Bad Request".into());
  }
  firecrawl_types::net::check_url_target(&target, allow_local)
    .map_err(|_| "URL targets a private, loopback, or reserved address")?;
  validate_request_url(input).map_err(|_| "Bad Request".into())
}

fn check_model(options: &ScrapeOptions, config: &firecrawl_types::Config) -> Result<(), ApiError> {
  let service = crate::service::installed_service();
  check_model_with_service(options, config, service.as_deref())
}

pub(crate) fn check_model_with_service(
  options: &ScrapeOptions,
  config: &firecrawl_types::Config,
  service: Option<&crate::service::Service>,
) -> Result<(), ApiError> {
  if [
    &config.openai_api_key,
    &config.openai_base_url,
    &config.ollama_base_url,
  ]
  .into_iter()
  .any(|key| key.as_deref().is_some_and(|value| !value.trim().is_empty()))
  {
    return Ok(());
  }
  let required = options
    .formats
    .iter()
    .map(|f| f.kind())
    .find(|kind| matches!(*kind, "json" | "summary" | "question" | "query"))
    .map(|kind| {
      (
        format!("The \"{kind}\" format"),
        matches!(kind, "question" | "query"),
      )
    })
    .or_else(|| {
      options
        .check_prompt_injection
        .then(|| ("checkPromptInjection".into(), false))
    })
    .or_else(|| {
      options
        .only_clean_content
        .then(|| ("onlyCleanContent".into(), false))
    });
  let Some((feature, query_kind)) = required else {
    return Ok(());
  };
  // A service extension can replace the built-in OpenAI/Ollama providers (or
  // contribute query providers); admission must accept those even when the
  // process config has no API key or base URL.
  let service_ready = service.is_some_and(|service| {
    if query_kind {
      !crate::service::query_providers(&service.llm_providers).is_empty()
    } else {
      crate::service::extraction_provider(&service.llm_providers).is_some()
    }
  });
  if service_ready {
    return Ok(());
  }
  Err(ApiError::Coded {
    status: StatusCode::BAD_REQUEST,
    code: "LLM_NOT_CONFIGURED",
    message: format!(
      "{feature} requires an LLM provider. Set OPENAI_API_KEY, OPENAI_BASE_URL or OLLAMA_BASE_URL on the server."
    ),
  })
}

/// Runs the pinned `scrapeRequestSchema` wire validation and aggregates all
/// issues with their field paths (`validation-error-handler.ts` shape).
pub(crate) fn validate_scrape_wire(body: &Value) -> Result<(), ApiError> {
  let issues = firecrawl_types::options::validate_scrape_request_wire(body);
  if issues.is_empty() {
    Ok(())
  } else {
    Err(ApiError::Validation { issues })
  }
}

/// `addPathRegexIssues`: the engine-regex syntax issues for the raw
/// `includePaths`/`excludePaths` string arrays. Shape and cap issues are
/// already reported by the wire validators.
fn path_regex_issues(body: &Value) -> Vec<firecrawl_types::options::ValidationIssue> {
  let Some(obj) = body.as_object() else {
    return Vec::new();
  };
  let strings = |key: &str| -> Option<Vec<String>> {
    let Some(value) = obj.get(key) else {
      return Some(Vec::new());
    };
    if value.is_null() {
      return Some(Vec::new());
    }
    let items = value.as_array()?;
    items
      .iter()
      .map(|item| item.as_str().map(str::to_string))
      .collect()
  };
  let (Some(include), Some(exclude)) = (strings("includePaths"), strings("excludePaths")) else {
    return Vec::new();
  };
  firecrawl_crawler::options::validate_path_patterns(&include, &exclude)
    .into_iter()
    .filter(|message| message.starts_with("Invalid "))
    .map(|message| {
      let path = if message.starts_with("Invalid excludePaths") {
        vec![serde_json::json!("excludePaths")]
      } else if message.starts_with("Invalid includePaths") {
        vec![serde_json::json!("includePaths")]
      } else {
        Vec::new()
      };
      firecrawl_types::options::ValidationIssue::custom(path, message)
    })
    .collect()
}

fn validation_result(
  issues: Vec<firecrawl_types::options::ValidationIssue>,
) -> Result<(), ApiError> {
  if issues.is_empty() {
    Ok(())
  } else {
    Err(ApiError::Validation { issues })
  }
}

/// Runs the pinned `crawlRequestSchema` wire validation (including the nested
/// `scrapeOptions` and path-pattern regexes), aggregating every issue.
pub(crate) fn validate_crawl_wire(body: &Value) -> Result<(), ApiError> {
  let mut issues = firecrawl_types::options::validate_crawl_request_wire(body);
  if issues.is_empty() {
    issues = path_regex_issues(body);
  }
  validation_result(issues)
}

/// Runs the pinned `batchScrapeRequestSchema` wire validation.
pub(crate) fn validate_batch_scrape_wire(body: &Value) -> Result<(), ApiError> {
  validation_result(firecrawl_types::options::validate_batch_scrape_request_wire(body))
}

/// Runs the pinned `mapRequestSchema` wire validation (including the full
/// location country table and path-pattern regexes).
pub(crate) fn validate_map_wire(body: &Value) -> Result<(), ApiError> {
  let mut issues = firecrawl_types::options::validate_map_request_wire(body);
  if issues.is_empty() {
    issues = path_regex_issues(body);
  }
  validation_result(issues)
}

/// Validates scrape options with the zod refinements, answering 400 with the
/// refinement message like the original's ZodError handling.
pub(crate) fn validate_scrape_options(options: &ScrapeOptions) -> Result<(), ApiError> {
  firecrawl_scrape::structured::validate(options)
    .map_err(|message| ApiError::BadRequest { message })?;
  if options.wait_for.millis() > 60_000 || options.timeout.is_some_and(|ms| ms < 1_000) {
    return Err(ApiError::BadRequest {
      message: "Bad Request".into(),
    });
  }
  if let Err(message) = options.validate() {
    return Err(ApiError::BadRequest { message });
  }
  if let Err(message) = wait_for_refine(options) {
    return Err(ApiError::BadRequest { message });
  }
  Ok(())
}

/// The resolved crawl-request fields `toV0CrawlerOptions` consumes, grouped
/// like the original's single request object in `controllers/v2/types.ts`.
struct V0CrawlerOptions<'a> {
  include_paths: &'a [String],
  exclude_paths: &'a [String],
  limit: f64,
  crawl_entire_domain: Option<bool>,
  allow_external_links: bool,
  allow_subdomains: bool,
  ignore_robots_txt: bool,
  robots_user_agent: &'a Option<String>,
  sitemap: SitemapMode,
  deduplicate_similar_urls: bool,
  ignore_query_parameters: bool,
  regex_on_full_url: bool,
  max_discovery_depth: Option<f64>,
  delay: Option<f64>,
}

/// `toV0CrawlerOptions` from `controllers/v2/types.ts` — the stored shape of
/// a crawl's crawler options (`StoredCrawlerOptions` in `lib/crawl-redis.ts`).
fn to_v0_crawler_options(spec: V0CrawlerOptions<'_>) -> Value {
  let V0CrawlerOptions {
    include_paths,
    exclude_paths,
    limit,
    crawl_entire_domain,
    allow_external_links,
    allow_subdomains,
    ignore_robots_txt,
    robots_user_agent,
    sitemap,
    deduplicate_similar_urls,
    ignore_query_parameters,
    regex_on_full_url,
    max_discovery_depth,
    delay,
  } = spec;
  json!({
    "includes": include_paths,
    "excludes": exclude_paths,
    "maxDepth": 9999,
    "limit": limit,
    "allowBackwardCrawling": crawl_entire_domain.unwrap_or(false),
    "allowExternalContentLinks": allow_external_links,
    "allowSubdomains": allow_subdomains,
    "ignoreRobotsTxt": ignore_robots_txt,
    "robotsUserAgent": robots_user_agent,
    "ignoreSitemap": sitemap == SitemapMode::Skip,
    "sitemapOnly": sitemap == SitemapMode::Only,
    "deduplicateSimilarURLs": deduplicate_similar_urls,
    "ignoreQueryParameters": ignore_query_parameters,
    "regexOnFullURL": regex_on_full_url,
    "maxDiscoveryDepth": max_discovery_depth,
    "currentDiscoveryDepth": 0,
    "delay": delay,
  })
}

/// `toV2CrawlerOptions` from `controllers/v2/types.ts` — the reverse mapping,
/// used by `GET /v2/crawl/ongoing` to render stored options.
fn to_v2_crawler_options(stored: &Value) -> Value {
  let get = |key: &str| stored.get(key).cloned().unwrap_or(Value::Null);
  let sitemap = match (
    get("sitemapOnly").as_bool().unwrap_or(false),
    get("ignoreSitemap").as_bool().unwrap_or(false),
  ) {
    (true, _) => "only",
    (_, true) => "skip",
    _ => "include",
  };
  json!({
    "includePaths": get("includes").as_array().cloned().unwrap_or_default(),
    "excludePaths": get("excludes").as_array().cloned().unwrap_or_default(),
    "limit": get("limit").as_f64().unwrap_or(10_000.0),
    "crawlEntireDomain": get("allowBackwardCrawling").as_bool().unwrap_or(false),
    "allowExternalLinks": get("allowExternalContentLinks").as_bool().unwrap_or(false),
    "allowSubdomains": get("allowSubdomains").as_bool().unwrap_or(false),
    "ignoreRobotsTxt": get("ignoreRobotsTxt").as_bool().unwrap_or(false),
    "robotsUserAgent": get("robotsUserAgent"),
    "sitemap": sitemap,
    "deduplicateSimilarURLs": get("deduplicateSimilarURLs").as_bool().unwrap_or(false),
    "ignoreQueryParameters": get("ignoreQueryParameters").as_bool().unwrap_or(false),
    "regexOnFullURL": get("regexOnFullURL").as_bool().unwrap_or(false),
    "maxDiscoveryDepth": get("maxDiscoveryDepth"),
    "delay": get("delay"),
  })
}

/// `isBaseDomain` from `lib/url-utils.ts`: the URL's host is the registrable
/// domain (no subdomains) and there is no path beyond the root.
fn is_base_domain(url: &str) -> bool {
  let Some(parsed) = url::Url::parse(url).ok() else {
    return false;
  };
  let Some(host) = parsed.host_str() else {
    return false;
  };
  let clean = host.strip_prefix("www.").unwrap_or(host);
  let path = parsed.path();
  if !path.is_empty() && path != "/" {
    return false;
  }
  match extract_base_domain(url) {
    Some(base) => clean == base,
    None => false,
  }
}

// ---------------------------------------------------------------------------
// POST /v2/scrape — controllers/v2/scrape.ts.
// ---------------------------------------------------------------------------

/// `scrapeRequestSchemaBase` = `baseScrapeOptions` flattened next to `url`
/// (the v2 request body is flat), ported from `controllers/v2/types.ts`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScrapeRequest {
  pub url: String,
  #[serde(default = "default_origin")]
  pub origin: String,
  #[serde(default)]
  pub zero_data_retention: Option<bool>,
  #[serde(default)]
  pub integration: Option<Value>,
  #[serde(flatten)]
  pub options: ScrapeOptions,
}

/// The scrape pipeline's internal options for a direct `/v2/scrape` request:
/// the team, the caller's unnormalized URL, and the request's
/// `zeroDataRetention` flag (upstream `internalOptions.zeroDataRetention`).
fn scrape_internal_options(request: &ScrapeRequest) -> InternalOptions {
  InternalOptions {
    team_id: TEAM_ID.to_string(),
    unnormalized_source_url: Some(request.url.clone()),
    zero_data_retention: request.zero_data_retention.unwrap_or(false),
    ..InternalOptions::default()
  }
}

pub(crate) fn header_map(headers: &HeaderMap) -> std::collections::BTreeMap<String, String> {
  headers
    .iter()
    .filter_map(|(name, value)| {
      value
        .to_str()
        .ok()
        .map(|value| (name.as_str().to_ascii_lowercase(), value.to_string()))
    })
    .collect()
}

pub(crate) fn current_caller() -> Caller {
  Caller {
    team_id: current()
      .map(|ctx| ctx.team_id)
      .filter(|team_id| !team_id.is_empty())
      .unwrap_or_else(|| TEAM_ID.to_string()),
  }
}

/// Removes extension-contributed fields from a request body before the core
/// strict wire validation runs; the service request registry validates and
/// preserves them separately.
pub(crate) fn strip_contributed_fields(
  mut body: Value,
  top_level: &[String],
  scrape_options: &[String],
) -> Value {
  if let Some(object) = body.as_object_mut() {
    for field in top_level {
      object.remove(field);
    }
    if let Some(Value::Object(options)) = object.get_mut("scrapeOptions") {
      for field in scrape_options {
        options.remove(field);
      }
    }
  }
  body
}

/// `scrapeController`: run the scrape in-process (the original's
/// `processJobInternal` skip-queue path) and answer with the ScrapeResponse
/// envelope. The request is admitted through the service's modules and hooks,
/// translated by its request registry, and executed with its contributed
/// engines and scrape lifecycle hooks installed.
pub async fn scrape_controller(
  State(state): State<Arc<AppState>>,
  ip: ClientIp,
  headers: HeaderMap,
  AppJson(body): AppJson<Value>,
) -> Result<Response, ApiError> {
  check_country(&state, &ip, &body)?;
  let service = state.service().ok_or_else(|| ApiError::Internal {
    message: error_contact(&Uuid::now_v7().to_string()),
  })?;
  let caller = current_caller();
  let request_headers = header_map(&headers);
  let opened = match open_request(
    &service,
    RequestKind::Scrape,
    caller,
    body,
    Some("/v2/scrape"),
    Some("POST"),
    request_headers,
  )
  .await
  {
    Ok(opened) => opened,
    Err(response) => return Ok(response),
  };
  let contributed = service.requests.top_level_fields(RequestKind::Scrape);
  let contributed_options = service.requests.scrape_options_fields();
  let core_body = strip_contributed_fields(opened.body.clone(), &contributed, &contributed_options);
  validate_scrape_wire(&core_body)?;
  let mut request: ScrapeRequest = parse_strict(
    core_body,
    &[
      &["url", "origin", "integration", "zeroDataRetention"],
      ScrapeOptions::KEYS,
    ],
  )?;
  let translated = translate_request(RequestKind::Scrape, &opened.body, &service.requests)
    .map_err(|error| ApiError::BadRequest {
      message: error.to_string(),
    })?;
  let TranslatedRequest::Scrape(data) = translated else {
    return Err(ApiError::BadRequest {
      message: "request translation did not produce scrape data".to_string(),
    });
  };
  request.url = data.url;
  request.options = data.options;
  request.origin = data.origin.unwrap_or_else(default_origin);
  request.integration = data.integration.map(Value::String);
  request.zero_data_retention = Some(data.zero_data_retention);

  let url = admit_url(&request.url, state.config.allow_local_webhooks)
    .map_err(|message| ApiError::BadRequest { message })?;
  request.options.lift_check_prompt_injection();
  validate_scrape_options(&request.options)?;
  check_model(&request.options, &state.config)?;
  request.options.apply_request_transforms();

  let job_id = Uuid::now_v7().to_string();
  let mut ctx = active_context();
  let team_id = if ctx.team_id.is_empty() {
    TEAM_ID.to_string()
  } else {
    ctx.team_id.clone()
  };
  ctx.team_id = team_id.clone();
  ctx.owner = if ctx.owner.is_empty() {
    team_id.clone()
  } else {
    ctx.owner.clone()
  };
  ctx.zero_data_retention = request
    .zero_data_retention
    .unwrap_or(ctx.zero_data_retention);
  let mut internal = scrape_internal_options(&request);
  internal.team_id = team_id.clone();
  internal.zero_data_retention = request
    .zero_data_retention
    .unwrap_or(internal.zero_data_retention);
  internal.lockdown = ctx.lockdown.unwrap_or(false);
  internal.check_robots = ctx.check_robots_on_scrape;
  internal.robots_user_agent = ctx.robots_user_agent.clone();

  let mut scrape_job = job_record(
    &job_id,
    JobKind::Scrape,
    &ctx,
    ctx.request_id.clone(),
    Some(request.origin.clone()),
    Some(1),
    true,
    false,
  );
  scrape_job.url = Some(request.url.clone());
  scrape_job.request_id = None;
  scrape_job.expires_at_ms = None;
  register_job(&service, &scrape_job).await;

  let scrape = crate::service::bridge::scoped_scrape(
    &service,
    &state.config,
    crate::service::llm_providers::scope_installed_llm(firecrawl_scrape::scrape(
      job_id.clone(),
      url,
      request.options.clone(),
      internal,
      &state.config,
    )),
  );
  let document = match scope(ctx.clone(), scrape).await {
    Ok(document) => document,
    Err(failure) => {
      let _ = service
        .modules
        .job_store
        .record(
          &scrape_job,
          &JobOutcome::Failed {
            error: failure.message().to_string(),
          },
        )
        .await;
      if let Some(response) =
        crate::service::bridge::unexpected_scrape_response(&service, &failure, Some(job_id.clone()))
      {
        return Ok(response);
      }
      return Err(ApiError::Scrape {
        failure,
        job_id: Some(job_id),
      });
    }
  };

  // The original deletes `rawHtml` unless it was requested.
  let mut document = document;
  if !request.options.has_format("rawHtml") {
    document.raw_html = None;
  }

  // Self-host never queues a direct scrape behind a concurrency limit.
  document.metadata.concurrency_limited = Some(false);
  state.store.record_most_recent_success(&team_id).await;
  let document_for_store = serde_json::to_value(&document).unwrap_or(Value::Null);
  if let Err(error) = service
    .modules
    .job_store
    .record(
      &scrape_job,
      &JobOutcome::Completed {
        document: document_for_store.clone(),
      },
    )
    .await
  {
    tracing::warn!(%error, job_id = %job_id, "Failed to record scrape job outcome");
  }
  let _ = service
    .modules
    .billing
    .charge(&ChargeEvent {
      kind: BillingOperation::Scrape,
      ctx: ctx.clone(),
      request_id: ctx.request_id.clone(),
      job_id: Some(job_id.clone()),
      results: Some(1),
      urls: Some(1),
      cost_tracking: None,
    })
    .await;

  // `scrape_id` is only included for website-originated scrapes.
  let scrape_id = request.origin.contains("website").then(|| job_id.clone());
  let document_json = document_for_store;
  let response = ScrapeResponse {
    success: True,
    warning: None,
    data: document,
    tools: None,
    scrape_id,
  };
  let payload = serde_json::to_value(&response).map_err(|error| ApiError::Internal {
    message: error.to_string(),
  })?;
  let payload = finalize_response(
    &service,
    RequestKind::Scrape,
    payload,
    Some(&ctx),
    ctx.request_id.as_deref().unwrap_or(&job_id),
    vec![document_json],
  )
  .await
  .map_err(|error| {
    tracing::error!(%error, "request.responding hook failed");
    ApiError::Internal {
      message: service.error_contact(Some(&Uuid::now_v7().to_string())),
    }
  })?;
  Ok(Json(payload).into_response())
}

// ---------------------------------------------------------------------------
// GET /v2/scrape/:jobId — controllers/v2/scrape-status.ts.
// ---------------------------------------------------------------------------

/// Reads a finished scrape job's document from the scrape queue.
///
/// NOTE: the Rust bullmq `Job` type serializes its own field spellings, so
/// this rebuilds the subset of Node BullMQ's `job.toJSON()` shape the
/// controllers read — `data`, `returnvalue`, `failedReason` and `finishedOn`
/// — from the accessors. Like the Node client's job loader, the stored
/// `returnvalue` string is parsed into its JSON value; a non-JSON payload
/// rides as the plain string. Shared with the WebSocket status stream
/// (`crate::ws`).
pub(crate) async fn job_json(state: &AppState, job_id: &str) -> Option<Value> {
  read_job_json(state, job_id).await.ok().flatten()
}

async fn read_job_json(state: &AppState, job_id: &str) -> Result<Option<Value>, ApiError> {
  let Some(job) = state
    .queue
    .scrape_queue()
    .get_job(job_id)
    .await
    .map_err(|error| queue_error(error.into()))?
  else {
    return Ok(None);
  };
  // An empty stored returnvalue is Node BullMQ's `null`: jobs that have not
  // finished (or failed) carry no return value at all.
  let returnvalue = if job.returnvalue().is_empty() {
    Value::Null
  } else {
    serde_json::from_str::<Value>(job.returnvalue()).unwrap_or_else(|_| json!(job.returnvalue()))
  };
  Ok(Some(json!({
    "id": job.id(),
    "name": job.name(),
    "data": job.data().clone(),
    "returnvalue": returnvalue,
    "failedReason": job.failed_reason(),
    "finishedOn": job.finished_on(),
  })))
}

/// `extractDocument` from `controllers/v2/crawl-status.ts`: the stored
/// document, or the first element of an array return value. Shared with the
/// WebSocket status stream (`crate::ws`).
pub(crate) fn extract_document(raw: Option<&Value>) -> Option<Document> {
  let candidate = match raw {
    Some(Value::Array(items)) => items.first()?,
    Some(value) => value,
    None => return None,
  };
  if candidate.is_null() {
    return None;
  }
  serde_json::from_value(candidate.clone()).ok()
}

/// Reads one finished scrape document for crawl status: the queue's inline
/// return value first, then a replaced/external job store's terminal record
/// (upstream `readStoredJobs` fallback for jobs without inline results).
async fn read_done_document(state: &AppState, job_id: &str) -> Result<Option<Document>, ApiError> {
  if let Some(job) = read_job_json(state, job_id).await?
    && let Some(document) = extract_document(job.get("returnvalue"))
  {
    return Ok(Some(document));
  }
  let Some(service) = state.service() else {
    return Ok(None);
  };
  if service.modules.job_store.delegates_to_queue() {
    return Ok(None);
  }
  let stored = service
    .modules
    .job_store
    .read(job_id, JobKind::Scrape)
    .await
    .map_err(|error| job_store_error(error, "jobStore.read"))?;
  Ok(
    stored
      .and_then(|stored| stored.document)
      .and_then(|value| serde_json::from_value::<Document>(value).ok()),
  )
}

pub async fn scrape_status_controller(
  State(state): State<Arc<AppState>>,
  Path(raw_id): Path<String>,
) -> Result<Json<ScrapeStatusResponse>, ApiError> {
  let job_id = valid_job_id(&raw_id)?.to_string();
  let ctx = active_context();
  if ctx.zero_data_retention {
    return Err(ApiError::Plain {
      status: StatusCode::BAD_REQUEST,
      message: "Your team has zero data retention enabled. This is not supported on scrape status. Please contact support@firecrawl.com to unblock this feature.".to_string(),
    });
  }

  // A replaced job store owns ownership, expiry and terminal document reads
  // (`scrape-status.ts`). The built-in queue-backed store keeps the queue
  // path below, which also enforces the stored job's ZDR policy.
  if let Some(service) = state
    .service()
    .filter(|service| !service.modules.job_store.delegates_to_queue())
  {
    let team_id = active_team_id();
    let owner = service
      .modules
      .job_store
      .owner(&job_id, JobKind::Scrape)
      .await
      .map_err(|error| job_store_error(error, "jobStore.owner"))?;
    let Some(owner) = owner else {
      return Err(ApiError::Plain {
        status: StatusCode::NOT_FOUND,
        message: "Job not found.".to_string(),
      });
    };
    if owner
      .expires_at_ms
      .is_some_and(|expires| expires <= now_ms())
    {
      return Err(ApiError::Plain {
        status: StatusCode::NOT_FOUND,
        message: "Job not found.".to_string(),
      });
    }
    let owned = match &owner.matches_team {
      Some(matches_team) => matches_team(&team_id),
      None => owner.team_id == team_id,
    };
    if !owned {
      return Err(ApiError::Plain {
        status: StatusCode::FORBIDDEN,
        message: "You are not allowed to access this resource.".to_string(),
      });
    }
    let stored = service
      .modules
      .job_store
      .read(&job_id, JobKind::Scrape)
      .await
      .map_err(|error| job_store_error(error, "jobStore.read"))?;
    let Some(document) = stored.and_then(|stored| stored.document) else {
      return Err(ApiError::Plain {
        status: StatusCode::NOT_FOUND,
        message: "Job not found.".to_string(),
      });
    };
    let document: Document =
      serde_json::from_value(document).map_err(|error| ApiError::Internal {
        message: format!("Job store returned an invalid document: {error}"),
      })?;
    return Ok(Json(ScrapeStatusResponse {
      success: True,
      data: document,
    }));
  }

  let Some(job) = job_json(&state, &job_id).await else {
    return Err(ApiError::Plain {
      status: StatusCode::NOT_FOUND,
      message: "Job not found.".to_string(),
    });
  };
  // The job payload carries its own context (or the legacy fields the
  // reader falls back to). Enforce the stored owner/ZDR policy here, matching
  // the job-store owner check of `scrape-status.ts`.
  let data = job.get("data").cloned().unwrap_or(Value::Null);
  let stored_ctx = job_context(&data);
  let stored_zdr = stored_zero_data_retention(&data).unwrap_or(stored_ctx.zero_data_retention)
    || stored_ctx.zero_data_retention;
  if stored_zdr {
    return Err(ApiError::Plain {
      status: StatusCode::BAD_REQUEST,
      message: "Your team has zero data retention enabled. This is not supported on scrape status. Please contact support@firecrawl.com to unblock this feature.".to_string(),
    });
  }
  let team_id = if ctx.team_id.is_empty() {
    active_team_id()
  } else {
    ctx.team_id.clone()
  };
  if stored_ctx.team_id != team_id {
    return Err(ApiError::Plain {
      status: StatusCode::FORBIDDEN,
      message: "You are not allowed to access this resource.".to_string(),
    });
  }
  let document = extract_document(job.get("returnvalue"));
  let Some(document) = document else {
    return Err(ApiError::Plain {
      status: StatusCode::NOT_FOUND,
      message: "Job not found.".to_string(),
    });
  };
  Ok(Json(ScrapeStatusResponse {
    success: True,
    data: document,
  }))
}

// ---------------------------------------------------------------------------
// POST /v2/crawl — controllers/v2/crawl.ts.
// ---------------------------------------------------------------------------

/// `crawlRequestSchemaBase`: the crawler options flattened next to `url` and
/// the nested `scrapeOptions`, ported from `controllers/v2/types.ts`.
/// `Serialize` mirrors the original's post-parse `req.body`, which the
/// prompt flow echoes back as `finalCrawlerOptions`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlRequest {
  pub url: String,
  #[serde(default = "default_origin")]
  pub origin: String,
  #[serde(default = "default_scrape_options")]
  pub scrape_options: ScrapeOptions,
  #[serde(default)]
  pub include_paths: Vec<String>,
  #[serde(default)]
  pub exclude_paths: Vec<String>,
  #[serde(default)]
  pub max_discovery_depth: Option<f64>,
  #[serde(default = "default_crawl_limit")]
  pub limit: f64,
  #[serde(default)]
  pub crawl_entire_domain: Option<bool>,
  #[serde(default)]
  pub allow_external_links: bool,
  #[serde(default)]
  pub allow_subdomains: bool,
  #[serde(default)]
  pub ignore_robots_txt: bool,
  #[serde(default)]
  pub robots_user_agent: Option<String>,
  #[serde(default = "default_sitemap_mode")]
  pub sitemap: SitemapMode,
  #[serde(default = "default_true", rename = "deduplicateSimilarURLs")]
  pub deduplicate_similar_urls: bool,
  #[serde(default)]
  pub ignore_query_parameters: bool,
  #[serde(default, rename = "regexOnFullURL")]
  pub regex_on_full_url: bool,
  #[serde(default)]
  pub delay: Option<f64>,
  #[serde(default)]
  pub webhook: Option<Value>,
  #[serde(default)]
  pub max_concurrency: Option<u32>,
  #[serde(default)]
  pub zero_data_retention: Option<bool>,
  #[serde(default)]
  pub prompt: Option<String>,
  #[serde(default)]
  pub integration: Option<Value>,
}

/// `crawlController`: create the crawl id, persist the `StoredCrawl`, enqueue
/// the crawl kickoff and answer `{success, id, url}` — plus the
/// prompt-generated and final crawler options when the request carried a
/// `prompt`.
pub async fn crawl_controller(
  State(state): State<Arc<AppState>>,
  ip: ClientIp,
  headers: HeaderMap,
  AppJson(raw): AppJson<Value>,
) -> Result<Response, ApiError> {
  check_country(&state, &ip, &raw)?;
  let service = state.service().ok_or_else(|| ApiError::Internal {
    message: error_contact(&Uuid::now_v7().to_string()),
  })?;
  let opened = match open_request(
    &service,
    RequestKind::Crawl,
    current_caller(),
    raw,
    Some("/v2/crawl"),
    Some("POST"),
    header_map(&headers),
  )
  .await
  {
    Ok(opened) => opened,
    Err(response) => return Ok(response),
  };
  let contributed = service.requests.top_level_fields(RequestKind::Crawl);
  let contributed_options = service.requests.scrape_options_fields();
  let core_body = strip_contributed_fields(opened.body.clone(), &contributed, &contributed_options);
  validate_crawl_wire(&core_body)?;
  // The original keeps the pre-schema raw body: it decides which fields a
  // prompt-generated option may overlay.
  let pre_normalized_body = core_body;
  let translated =
    translate_request(RequestKind::Crawl, &opened.body, &service.requests).map_err(|error| {
      ApiError::BadRequest {
        message: error.to_string(),
      }
    })?;
  let TranslatedRequest::Generic(data) = translated else {
    return Err(ApiError::BadRequest {
      message: "request translation did not produce crawl data".to_string(),
    });
  };
  let mut request: CrawlRequest = parse_strict(data.body, &[CRAWL_KEYS])?;

  let url = admit_url(&request.url, state.config.allow_local_webhooks)
    .map_err(|message| ApiError::BadRequest { message })?;
  validate_scrape_options(&request.scrape_options)?;
  if let Some(delay) = request.delay
    && (delay <= 0.0 || delay > 60.0)
  {
    return Err(ApiError::BadRequest {
      message: "Bad Request".to_string(),
    });
  }
  validate_webhook(request.webhook.as_ref())?;
  validate_max_concurrency(request.max_concurrency)?;
  validate_path_filters(&request.include_paths, &request.exclude_paths)?;
  request.scrape_options.apply_request_transforms();

  let mut ctx = opened.ctx.clone();
  let team_id = if ctx.team_id.is_empty() {
    TEAM_ID.to_string()
  } else {
    ctx.team_id.clone()
  };
  ctx.team_id = team_id.clone();
  ctx.owner = if ctx.owner.is_empty() {
    team_id.clone()
  } else {
    ctx.owner.clone()
  };
  ctx.zero_data_retention = request
    .zero_data_retention
    .unwrap_or(ctx.zero_data_retention);
  let ctx_value = context_value(&ctx);
  let request_id = ctx.request_id.clone();
  let id = Uuid::now_v7().to_string();
  let zero_data_retention = ctx.zero_data_retention;

  scope(ctx.clone(), async move {
  // Claimed only once the request is known to be valid, so a corrected retry
  // can reuse the key.
  if let Some(key) = headers
    .get("x-idempotency-key")
    .and_then(|value| value.to_str().ok())
    && !claim_idempotency(&service, &state.config, key, &ctx).await?
  {
    return Err(ApiError::Plain {
      status: StatusCode::CONFLICT,
      message: "Idempotency key already used".to_string(),
    });
  }

  // The prompt flow of crawl.ts: enhance the prompt with the site's URL
  // structure (up to 50 links), generate crawler options from it, then hold
  // the merged result to the same caps, budget and engine syntax the
  // request schema already enforced.
  let mut prompt_generated_options: Value = json!({});
  let mut final_options = crate::prompt_options::PromptCrawlerOptions {
    include_paths: Some(request.include_paths.clone()),
    exclude_paths: Some(request.exclude_paths.clone()),
    max_discovery_depth: request.max_discovery_depth,
    crawl_entire_domain: request.crawl_entire_domain,
    allow_external_links: Some(request.allow_external_links),
    allow_subdomains: Some(request.allow_subdomains),
    sitemap: Some(request.sitemap),
    deduplicate_similar_urls: Some(request.deduplicate_similar_urls),
    ignore_query_parameters: Some(request.ignore_query_parameters),
    regex_on_full_url: Some(request.regex_on_full_url),
    delay: request.delay,
    limit: Some(request.limit),
    ..crate::prompt_options::PromptCrawlerOptions::default()
  };
  if request.prompt.is_some() {
    let prompt = request.prompt.clone().unwrap_or_default();
    let (enhanced_prompt, _website_urls) =
      crate::prompt_options::build_prompt_with_website_structure(
        &state.config,
        &prompt,
        &url,
        50,
        false,
      )
      .await;
    match crate::service::llm_providers::scope_installed_llm(
      crate::prompt_options::crawl_prompt_options(&state.config, &enhanced_prompt),
    )
    .await
    {
      Ok(options) => prompt_generated_options = options,
      Err(ApiError::Scrape { failure, .. }) => {
        // getErrorHttpResponse: render error classes with a declared HTTP
        // status; everything else answers the prompt 400 with the job id.
        if failure.http_status().is_some() {
          tracing::error!(%failure, "Failed to generate crawler options from prompt");
          return Err(ApiError::Scrape {
            failure,
            job_id: Some(id),
          });
        }
        tracing::error!(%failure, "Failed to generate crawler options from prompt");
        return Err(ApiError::PlainWithJob {
          status: StatusCode::BAD_REQUEST,
          message: "Failed to process natural language prompt. Please try rephrasing or use explicit crawler options.".to_string(),
          job_id: id,
        });
      }
      Err(other) => return Err(other),
    }

    // collectPathPatternIssues on the merged include/exclude paths —
    // prompt-generated patterns bypassed the request schema, so the merged
    // result must meet the same caps and syntax before it reaches the
    // crawler. Then the delay bound on a prompt-generated delay.
    let issues = crate::prompt_options::merged_path_pattern_issues(
      Some(&prompt_generated_options),
      &pre_normalized_body,
      &serde_json::to_value(&request.include_paths).unwrap_or(Value::Null),
      &serde_json::to_value(&request.exclude_paths).unwrap_or(Value::Null),
    );
    if let Some(issue) = issues.first() {
      return Err(ApiError::PlainWithJob {
        status: StatusCode::BAD_REQUEST,
        message: issue.clone(),
        job_id: id,
      });
    }
    if crate::prompt_options::should_apply_prompt_option(
      &prompt_generated_options,
      &pre_normalized_body,
      "delay",
    ) {
      let generated_delay = prompt_generated_options
        .get("delay")
        .and_then(Value::as_f64);
      if generated_delay.is_some_and(|delay| delay > 60.0) {
        return Err(ApiError::PlainWithJob {
          status: StatusCode::BAD_REQUEST,
          message: "Bad Request".to_string(),
          job_id: id,
        });
      }
    }

    // Merge behavior: overlay prompt-generated options ONLY for fields the
    // caller did not explicitly provide.
    crate::prompt_options::apply_prompt_crawler_options(
      &mut final_options,
      &prompt_generated_options,
      &pre_normalized_body,
    );
  }

  let final_limit = final_options.limit.unwrap_or(request.limit);
  let crawler_options = to_v0_crawler_options(V0CrawlerOptions {
    include_paths: final_options.include_paths.as_deref().unwrap_or(&[]),
    exclude_paths: final_options.exclude_paths.as_deref().unwrap_or(&[]),
    limit: final_limit,
    crawl_entire_domain: final_options.crawl_entire_domain,
    allow_external_links: final_options.allow_external_links.unwrap_or(false),
    allow_subdomains: final_options.allow_subdomains.unwrap_or(false),
    ignore_robots_txt: request.ignore_robots_txt,
    robots_user_agent: &request.robots_user_agent,
    sitemap: final_options.sitemap.unwrap_or(request.sitemap),
    deduplicate_similar_urls: final_options.deduplicate_similar_urls.unwrap_or(true),
    ignore_query_parameters: final_options.ignore_query_parameters.unwrap_or(false),
    regex_on_full_url: final_options.regex_on_full_url.unwrap_or(false),
    max_discovery_depth: final_options.max_discovery_depth,
    delay: final_options.delay,
  });

  // Concurrency and priority come from the service's limits module. The
  // request's maxConcurrency is clamped by the module's effective limit,
  // while an absent request value stays absent (upstream crawl.ts).
  let effective_concurrency = service.modules.limits.concurrency(&ctx).await;
  let max_concurrency = request
    .max_concurrency
    .map(|requested| match effective_concurrency {
      Some(limit) => requested.min(limit),
      None => requested,
    });
  let estimated_jobs = (final_limit > 0.0)
    .then(|| u32::try_from(final_limit as u64).ok())
    .flatten();
  let crawl_job = job_record(
    &id,
    JobKind::Crawl,
    &ctx,
    ctx.request_id.clone(),
    Some(request.origin.clone()),
    estimated_jobs,
    false,
    false,
  );
  register_job(&service, &crawl_job).await;
  let kickoff_priority = resolve_job_priority(&service, &ctx, 10).await;

  // Fetched even with ignoreRobotsTxt: it also declares the sitemaps. A
  // failed fetch yields no rules.
  let robots = firecrawl_crawler::Crawler::new(
    state.config.clone(),
    url.clone(),
    firecrawl_crawler::CrawlerOptions {
      robots_user_agent: request.robots_user_agent.clone(),
      ..Default::default()
    },
  )
  .get_robots_txt()
  .await;

  let stored: StoredCrawl = from_wire(
    json!({
      "team_id": &team_id,
      "originUrl": &url,
      "robots": robots,
      "crawlerOptions": crawler_options,
      "scrapeOptions": serde_json::to_value(&request.scrape_options).unwrap_or(Value::Null),
      "internalOptions": {
        "teamId": &team_id,
        "crawlId": &id,
        "disableSmartWaitCache": true,
        "zeroDataRetention": zero_data_retention,
      },
      "createdAt": now_ms(),
      "cancelled": false,
      "v1": true,
      "webhook": &request.webhook,
      "origin": &request.origin,
      "maxConcurrency": max_concurrency,
      "zeroDataRetention": zero_data_retention,
      "requestId": &request_id,
      "ctx": &ctx_value,
    }),
    "stored crawl",
  )?;

  state
    .store
    .save_crawl(&id, &stored)
    .await
    .map_err(queue_error)?;

  let data: ScrapeJobData = from_wire(
    json!({
      "mode": "kickoff",
      "url": &url,
      "scrapeOptions": serde_json::to_value(&request.scrape_options).unwrap_or(Value::Null),
      "internalOptions": {
        "teamId": &team_id,
        "crawlId": &id,
        "unnormalizedSourceURL": &request.url,
        "zeroDataRetention": zero_data_retention,
      },
      "team_id": &team_id,
      "crawl_id": &id,
      "origin": &request.origin,
      "priority": kickoff_priority,
      "zeroDataRetention": zero_data_retention,
      "requestId": &request_id,
      "ctx": &ctx_value,
    }),
    "crawl kickoff job",
  )?;
  state
    .queue
    .add_crawl_job(data, Some(kickoff_priority))
    .await
    .map_err(queue_error)?;
  // The worker's sweep marks the crawl completed once every page is done.
  state
    .store
    .track_active_crawl(&id)
    .await
    .map_err(queue_error)?;

  // The response payload: `{success, id, url}`, plus the prompt-generated
  // options and the final merged options when a prompt was processed. The
  // final options are the parsed request (schema defaults filled, as
  // `req.body` is after the original's schema parse) minus
  // `url`/`scrapeOptions`/`prompt`, with the applied prompt options
  // overlaid — `remainingCredits` is unlimited under self-host's
  // unmetered billing, so the limit is the request's own.
  let mut final_crawler_options_value = Value::Null;
  let mut prompt_generated_value = Value::Null;
  if request.prompt.is_some() {
    prompt_generated_value = prompt_generated_options.clone();

    let mut final_value = serde_json::to_value(&request).unwrap_or(Value::Null);
    for key in ["url", "scrapeOptions", "prompt"] {
      if let Value::Object(map) = &mut final_value {
        map.remove(key);
      }
    }
    let applied = crate::prompt_options::applied_prompt_options(
      &prompt_generated_options,
      &pre_normalized_body,
    );
    if let Value::Object(map) = &mut final_value {
      for (key, value) in applied {
        map.insert(key, value);
      }
    }
    final_crawler_options_value = final_value;
  }

  let response = CrawlResponse {
    success: True,
    url: format!("{}/v2/crawl/{}", request_base(&state.config, &headers), id),
    id,
    prompt_generated_options: (!prompt_generated_value.is_null()).then_some(prompt_generated_value),
    final_crawler_options: (!final_crawler_options_value.is_null())
      .then_some(final_crawler_options_value),
  };
  let payload = serde_json::to_value(&response).map_err(|error| ApiError::Internal {
    message: error.to_string(),
  })?;
  let payload = finalize_response(
    &service,
    RequestKind::Crawl,
    payload,
    Some(&ctx),
    ctx.request_id.as_deref().unwrap_or(&response.id),
    vec![],
  )
  .await
  .map_err(|error| {
    tracing::error!(%error, "request.responding hook failed");
    ApiError::Internal {
      message: service.error_contact(Some(&Uuid::now_v7().to_string())),
    }
  })?;
  Ok(Json(payload).into_response())
  })
  .await
}

// ---------------------------------------------------------------------------
// POST /v2/crawl/params-preview — controllers/v2/crawl-params-preview.ts +
// the deprecation middleware of lib/crawl-params-preview-deprecation.ts.
// ---------------------------------------------------------------------------

/// `crawlParamsPreviewRequestSchema`: only `url` and `prompt` are relevant,
/// `zeroDataRetention` rides along for the (self-host unenforced) ZDR path.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlParamsPreviewRequest {
  pub url: String,
  pub prompt: String,
  #[serde(default)]
  pub zero_data_retention: Option<bool>,
}

/// `CrawlParamsPreviewData` as JSON: `{url}` plus the parsed prompt options
/// that are defined — `undefined` fields are omitted, exactly like the
/// original's `PromptCrawlerOptions` spread.
fn crawl_params_preview_data(
  url: &str,
  options: &crate::prompt_options::PromptCrawlerOptions,
) -> Value {
  let mut map = Map::new();
  map.insert("url".to_string(), json!(url));
  let set = |map: &mut Map<String, Value>, key: &str, value: Option<Value>| {
    if let Some(value) = value {
      map.insert(key.to_string(), value);
    }
  };
  set(
    &mut map,
    "includePaths",
    options.include_paths.clone().map(|value| json!(value)),
  );
  set(
    &mut map,
    "excludePaths",
    options.exclude_paths.clone().map(|value| json!(value)),
  );
  set(
    &mut map,
    "maxDepth",
    options.max_depth.map(|value| json!(value)),
  );
  set(
    &mut map,
    "maxDiscoveryDepth",
    options.max_discovery_depth.map(|value| json!(value)),
  );
  set(
    &mut map,
    "crawlEntireDomain",
    options.crawl_entire_domain.map(|value| json!(value)),
  );
  set(
    &mut map,
    "allowExternalLinks",
    options.allow_external_links.map(|value| json!(value)),
  );
  set(
    &mut map,
    "allowSubdomains",
    options.allow_subdomains.map(|value| json!(value)),
  );
  set(
    &mut map,
    "sitemap",
    options.sitemap.map(|mode| json!(mode.as_str())),
  );
  set(
    &mut map,
    "ignoreQueryParameters",
    options.ignore_query_parameters.map(|value| json!(value)),
  );
  set(
    &mut map,
    "deduplicateSimilarURLs",
    options.deduplicate_similar_urls.map(|value| json!(value)),
  );
  set(
    &mut map,
    "regexOnFullURL",
    options.regex_on_full_url.map(|value| json!(value)),
  );
  set(&mut map, "delay", options.delay.map(|value| json!(value)));
  set(&mut map, "limit", options.limit.map(|value| json!(value)));
  Value::Object(map)
}

/// `crawlParamsPreviewController`, wrapped in the deprecation middleware's
/// behavior: RFC 9745/8288/7234 headers on the response, and the 2xx body
/// annotated with the deprecation warning and the replacement pointer.
/// `checkCreditsMiddleware` runs in front upstream; self-host's unmetered
/// billing module authorizes every request, so the port proceeds straight
/// to the preview (no credits to check).
pub async fn crawl_params_preview_controller(
  State(state): State<Arc<AppState>>,
  AppJson(body): AppJson<Value>,
) -> Result<axum::response::Response, ApiError> {
  tracing::info!(
    "POST /v2/crawl/params-preview is deprecated; the response carries the deprecation notice"
  );

  // The zod parse: `Invalid request parameters: <issues joined>`.
  let request: CrawlParamsPreviewRequest =
    serde_json::from_value(body).map_err(|error| ApiError::BadRequest {
      message: format!("Invalid request parameters: {error}"),
    })?;
  if url::Url::parse(&request.url).is_err() {
    return Err(ApiError::BadRequest {
      message: "Invalid request parameters: Invalid URL".to_string(),
    });
  }
  if request.prompt.chars().count() > 10_000 {
    return Err(ApiError::BadRequest {
      message: "Invalid request parameters: Too big: expected string to have <=10000 characters."
        .to_string(),
    });
  }

  // Enhance the prompt with the site structure (limit 50, subdomains
  // included — the preview's map call differs from the crawl's), then
  // generate the options from it.
  let (enhanced_prompt, _website_urls) =
    crate::prompt_options::build_prompt_with_website_structure(
      &state.config,
      &request.prompt,
      &request.url,
      50,
      true,
    )
    .await;
  let generated = match crate::service::llm_providers::scope_installed_llm(
    crate::prompt_options::crawl_prompt_options(&state.config, &enhanced_prompt),
  )
  .await
  {
    Ok(generated) => generated,
    Err(ApiError::Scrape { failure, .. }) => {
      // getErrorHttpResponse where declared; otherwise the preview's plain
      // 400 (no job id — the preview creates no job).
      if failure.http_status().is_some() {
        tracing::error!(%failure, "Failed to generate crawler params preview");
        return Err(ApiError::Scrape {
          failure,
          job_id: None,
        });
      }
      tracing::error!(%failure, "Failed to generate crawler params preview");
      return Err(ApiError::Plain {
        status: StatusCode::BAD_REQUEST,
        message: "Failed to process natural language prompt. Please try rephrasing.".to_string(),
      });
    }
    Err(other) => return Err(other),
  };

  let parsed_options = crate::prompt_options::parse_prompt_crawler_options(&generated);
  let data = crawl_params_preview_data(&request.url, &parsed_options);

  // The deprecation middleware's annotation: 2xx JSON bodies with
  // `success !== false` gain the warning list and the replacement pointer.
  let body = crate::responses::CrawlParamsPreviewResponse {
    success: True,
    data: Some(data),
    warnings: vec![crate::prompt_options::CRAWL_PARAMS_PREVIEW_DEPRECATION_MESSAGE.to_string()],
    replacement: crate::prompt_options::CRAWL_PARAMS_PREVIEW_REPLACEMENT.to_string(),
  };
  let mut response = (StatusCode::OK, Json(body)).into_response();
  for (name, value) in crate::prompt_options::deprecation_headers() {
    response.headers_mut().insert(name, value);
  }
  Ok(response)
}

// ---------------------------------------------------------------------------
// GET /v2/crawl/:jobId and /v2/batch/scrape/:jobId —
// controllers/v2/crawl-status.ts.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CrawlStatusQuery {
  pub skip: Option<String>,
  pub limit: Option<String>,
}

/// `parseNonNegativeIntQueryParam` from `crawl-status.ts`: digits only, a
/// safe integer.
fn parse_non_negative_int(value: Option<&str>) -> Result<Option<u64>, ()> {
  match value {
    None => Ok(None),
    Some(raw) => {
      if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return Err(());
      }
      match raw.parse::<u64>() {
        Ok(parsed) if parsed <= MAX_SAFE_INTEGER => Ok(Some(parsed)),
        _ => Err(()),
      }
    }
  }
}

pub async fn crawl_status_controller(
  State(state): State<Arc<AppState>>,
  headers: HeaderMap,
  Path(raw_id): Path<String>,
  Query(query): Query<CrawlStatusQuery>,
  ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
  // `validateJobIdParam`/`validateWsJobId`: the uuidv7 check runs before
  // the upgrade completes, answered like the REST route.
  let id = valid_job_id(&raw_id)?.to_string();
  match ws {
    // The WebSocket live stream of `controllers/v2/crawl-status-ws.ts`.
    Ok(upgrade) => {
      Ok(upgrade.on_upgrade(move |socket| crate::ws::crawl_status_ws(socket, state, headers, id)))
    }
    // Every non-upgrade GET answers the REST status body.
    Err(_) => crawl_status(state, headers, raw_id, query, false).await,
  }
}

pub async fn batch_scrape_status_controller(
  State(state): State<Arc<AppState>>,
  headers: HeaderMap,
  Path(raw_id): Path<String>,
  Query(query): Query<CrawlStatusQuery>,
) -> Result<Response, ApiError> {
  crawl_status(state, headers, raw_id, query, true).await
}

/// The assembled crawl status body, shared by the REST route and the
/// WebSocket catchup message — `crawl-status-ws.ts` sends the same
/// `CrawlStatusResponse` over the socket.
#[derive(Debug)]
pub(crate) enum CrawlStatusBody {
  Success(CrawlStatusResponse),
  Failed(CrawlStatusFailure),
}

impl CrawlStatusBody {
  /// The `status` field both envelopes carry.
  pub(crate) fn status(&self) -> &'static str {
    match self {
      Self::Success(body) => body.status,
      Self::Failed(body) => body.status,
    }
  }
}

async fn crawl_status(
  state: Arc<AppState>,
  headers: HeaderMap,
  raw_id: String,
  query: CrawlStatusQuery,
  is_batch: bool,
) -> Result<Response, ApiError> {
  let id = valid_job_id(&raw_id)?.to_string();

  let skip = parse_non_negative_int(query.skip.as_deref()).map_err(|_| ApiError::Plain {
    status: StatusCode::BAD_REQUEST,
    message: "Invalid skip parameter: must be a non-negative integer".to_string(),
  })?;
  let limit = parse_non_negative_int(query.limit.as_deref()).map_err(|_| ApiError::Plain {
    status: StatusCode::BAD_REQUEST,
    message: "Invalid limit parameter: must be a non-negative integer".to_string(),
  })?;
  let start = skip.unwrap_or(0);
  let page = limit
    .unwrap_or(DEFAULT_CRAWL_STATUS_LIMIT)
    .min(DEFAULT_CRAWL_STATUS_LIMIT);

  let body = assemble_crawl_status(&state, &headers, &id, start, page, limit, is_batch).await?;
  Ok(match body {
    CrawlStatusBody::Success(body) => Json(body).into_response(),
    CrawlStatusBody::Failed(body) => Json(body).into_response(),
  })
}

/// The data assembly of `crawlStatusController` (and, via the WebSocket
/// catchup message, of `crawlStatusWS`): stored-crawl lookup and team check,
/// status computation, the done documents, and the crawl-status warnings.
/// Shared with the WebSocket status stream (`crate::ws`).
pub(crate) async fn assemble_crawl_status(
  state: &AppState,
  headers: &HeaderMap,
  id: &str,
  start: u64,
  page: u64,
  limit: Option<u64>,
  is_batch: bool,
) -> Result<CrawlStatusBody, ApiError> {
  let stored = state.store.get_crawl(id).await.map_err(queue_error)?;
  let Some(stored) = stored else {
    return Err(ApiError::Plain {
      status: StatusCode::NOT_FOUND,
      message: "Job not found".to_string(),
    });
  };
  let stored_value = serde_json::to_value(&stored).unwrap_or(Value::Null);
  let stored_ctx = crawl_context(&stored_value);
  let team_id = active_team_id();
  if stored_ctx.team_id != team_id {
    return Err(ApiError::Plain {
      status: StatusCode::NOT_FOUND,
      message: "Job not found".to_string(),
    });
  }
  let zero_data_retention =
    stored_zero_data_retention(&stored_value).unwrap_or(stored_ctx.zero_data_retention);
  tracing::debug!(
    crawl_id = %id,
    team_id = %team_id,
    zero_data_retention,
    "crawl status"
  );

  let crawl_error: Option<String> = state.store.get_crawl_error(id).await.map_err(queue_error)?;
  // Failed pages leave the qualified set, so `completed` can reach `total`.
  let total = u64::try_from(
    state
      .store
      .get_crawl_qualified_job_count(id)
      .await
      .map_err(queue_error)?,
  )
  .unwrap_or(0);
  let completed = count_u64(
    state
      .store
      .get_done_jobs_ordered_length(id, i64::MAX)
      .await
      .map_err(queue_error)?,
  );
  let finished = state
    .store
    .is_crawl_finish_marked(id)
    .await
    .map_err(queue_error)?;

  let cancelled = stored.cancelled.unwrap_or(false);
  let status: &'static str = if cancelled {
    "cancelled"
  } else if crawl_error.is_some() && total == 0 {
    "failed"
  } else if finished {
    "completed"
  } else {
    "scraping"
  };

  // Metered usage comes from the job store; `None` is unmetered (`-1` in
  // the response, matching the self-hosted default).
  let usage_request_id = stored.request_id.clone().unwrap_or_else(|| id.to_string());
  let credits_billed = match state.service() {
    Some(service) => service
      .modules
      .job_store
      .usage(&usage_request_id)
      .await
      .map_err(|error| job_store_error(error, "jobStore.usage"))?,
    None => None,
  };
  let credits_used = credits_billed
    .map(|credits| i64::try_from(credits).unwrap_or(i64::MAX))
    .unwrap_or(-1);

  // `StoredCrawl.created_at` is `Date.now()` at crawl start; a record
  // without it counts as the epoch.
  let created_ms = stored.created_at.unwrap_or(0);
  let expires_at = iso_ms(created_ms.saturating_add(CRAWL_TTL_MS)).unwrap_or_default();

  // A crawl that failed during kickoff answers immediately without touching
  // the jobs (there are none).
  if status == "failed"
    && let Some(error) = crawl_error
  {
    let created_at = iso_ms(created_ms);
    let duration = created_at.as_ref().map(|_| 0.0);
    let body = CrawlStatusFailure {
      success: False,
      status: "failed",
      error,
      completed: 0,
      total: 0,
      credits_used,
      expires_at: expires_at.clone(),
      created_at: created_at.clone(),
      completed_at: created_at,
      duration,
      data: Vec::new(),
    };
    return Ok(CrawlStatusBody::Failed(body));
  }

  let done_ids: Vec<String> = if page == 0 {
    Vec::new()
  } else {
    state
      .store
      .get_done_jobs_ordered(
        id,
        start as isize,
        start.saturating_add(page).saturating_sub(1) as isize,
      )
      .await
      .map_err(queue_error)?
  };

  let mut data: Vec<Document> = Vec::new();
  let mut iterated: u64 = 0;
  let mut bytes: usize = 0;
  for job_id in &done_ids {
    let document = read_done_document(state, job_id).await?;
    iterated = iterated.saturating_add(1);
    let Some(document) = document else {
      tracing::warn!(%job_id, "Job was considered done, but returnvalue is undefined!");
      continue;
    };
    if let Ok(serialized) = serde_json::to_string(&document) {
      bytes = bytes.saturating_add(serialized.len());
    }
    data.push(document);
    if bytes >= CRAWL_STATUS_BYTES_LIMIT {
      break;
    }
  }
  if bytes > CRAWL_STATUS_BYTES_LIMIT && data.len() != 1 {
    data.pop();
    iterated = iterated.saturating_sub(1);
  }

  // The original keeps the cursor while more results exist behind it.
  let next_skip = start.saturating_add(iterated);
  let limit_query = match limit {
    Some(_) => format!("&limit={page}"),
    None => String::new(),
  };
  let show_next = page > 0
    && (status == "scraping"
      || completed > next_skip
      || count_u64(done_ids.len()) > iterated
      || (status != "completed" && !done_ids.is_empty() && count_u64(done_ids.len()) == page));
  let next = show_next.then(|| {
    format!(
      "{}/v2/{}/{}?skip={}{}",
      request_base(&state.config, headers),
      if is_batch { "batch/scrape" } else { "crawl" },
      id,
      next_skip,
      limit_query
    )
  });

  // robots.txt-blocked warning, ported from crawl-status.ts.
  let mut warning: Option<String> = None;
  let robots_blocked_count = count_u64(
    state
      .store
      .get_crawl_robots_blocked_count(id)
      .await
      .map_err(queue_error)?,
  );
  if robots_blocked_count > 0 && status != "scraping" {
    warning = Some(format!(
      "One or more pages could not be crawled because the site's robots.txt disallows them. See the robotsBlocked list on GET /v2/{}/{}/errors. Teams with the feature enabled can set ignoreRobotsTxt: true.",
      if is_batch { "batch/scrape" } else { "crawl" },
      id
    ));
  }

  // Single-result hint for sub-domain starts, ported from crawl-status.ts.
  let result_count = completed;
  if warning.is_none() && status != "scraping" && result_count <= 1 {
    let origin_url = stored.origin_url.clone().unwrap_or_default();
    let stored_options = stored
      .crawler_options
      .as_ref()
      .and_then(|options| serde_json::to_value(options).ok())
      .unwrap_or(Value::Null);
    let allow_backward = stored_options
      .get("allowBackwardCrawling")
      .and_then(Value::as_bool)
      .unwrap_or(false);
    if !origin_url.is_empty()
      && !is_base_domain(&origin_url)
      && !allow_backward
      && let Some(base) = extract_base_domain(&origin_url)
    {
      warning = Some(format!(
        "Only {result_count} result(s) found. For broader coverage, try crawling with crawlEntireDomain=true or start from a higher-level path like {base}"
      ));
    }
  }

  let last_done_ms: Option<i64> = state
    .store
    .get_last_done_job_timestamp(id)
    .await
    .map_err(queue_error)?;
  let completed_at_ms = match status {
    "completed" | "failed" | "cancelled" => Some(last_done_ms.unwrap_or(created_ms)),
    _ => None,
  };
  let duration = if created_ms != 0 {
    let end = completed_at_ms.unwrap_or_else(now_ms);
    Some((end.saturating_sub(created_ms)) as f64 / 1000.0)
  } else {
    None
  };

  let body = CrawlStatusResponse {
    success: True,
    status,
    completed,
    total,
    credits_used,
    expires_at,
    created_at: if created_ms != 0 {
      iso_ms(created_ms)
    } else {
      None
    },
    completed_at: completed_at_ms.and_then(iso_ms),
    duration,
    next,
    data,
    warning,
  };
  Ok(CrawlStatusBody::Success(body))
}

// ---------------------------------------------------------------------------
// DELETE /v2/crawl/:jobId — controllers/v2/crawl-cancel.ts.
// ---------------------------------------------------------------------------

pub async fn crawl_cancel_controller(
  State(state): State<Arc<AppState>>,
  Path(raw_id): Path<String>,
) -> Result<Json<CrawlCancelResponse>, ApiError> {
  let id = valid_job_id(&raw_id)?.to_string();

  let stored = state.store.get_crawl(&id).await.map_err(queue_error)?;
  let Some(mut stored) = stored else {
    return Err(ApiError::Plain {
      status: StatusCode::NOT_FOUND,
      message: "Job not found".to_string(),
    });
  };
  let stored_value = serde_json::to_value(&stored).unwrap_or(Value::Null);
  if crawl_context(&stored_value).team_id != active_team_id() {
    return Err(ApiError::Plain {
      status: StatusCode::NOT_FOUND,
      message: "Job not found".to_string(),
    });
  }
  let finished = state
    .store
    .is_crawl_finish_marked(&id)
    .await
    .map_err(queue_error)?;
  if finished {
    return Err(ApiError::Plain {
      status: StatusCode::CONFLICT,
      message: "Crawl is already completed".to_string(),
    });
  }

  // The original persists the cancelled flag and cancels the queue group;
  // workers observe the flag via the stored crawl.
  stored.cancelled = Some(true);
  state
    .store
    .save_crawl(&id, &stored)
    .await
    .map_err(queue_error)?;

  Ok(Json(CrawlCancelResponse {
    status: "cancelled",
  }))
}

// ---------------------------------------------------------------------------
// GET /v2/crawl/:jobId/errors — controllers/v2/crawl-errors.ts.
// ---------------------------------------------------------------------------

pub async fn crawl_errors_controller(
  State(state): State<Arc<AppState>>,
  uri: axum::http::Uri,
  Path(raw_id): Path<String>,
) -> Result<Json<CrawlErrorsResponse>, ApiError> {
  let id = valid_job_id(&raw_id)?.to_string();

  let stored = state.store.get_crawl(&id).await.map_err(queue_error)?;
  let zero_data_retention = if let Some(stored) = stored {
    let stored_value = serde_json::to_value(&stored).unwrap_or(Value::Null);
    let stored_ctx = crawl_context(&stored_value);
    let zero_data_retention =
      stored_zero_data_retention(&stored_value).unwrap_or(stored_ctx.zero_data_retention);
    if stored_ctx.team_id != active_team_id() {
      return Err(ApiError::Plain {
        status: StatusCode::FORBIDDEN,
        message: "Forbidden".to_string(),
      });
    }
    zero_data_retention
  } else {
    // No crawl record in Redis: ownership and expiry are delegated to the
    // job store (`crawl-errors.ts`). The built-in queue-backed store has no
    // crawl owner here, preserving the previous "Job not found" answer.
    let kind = if uri.path().contains("/batch/scrape/") {
      JobKind::BatchScrape
    } else {
      JobKind::Crawl
    };
    let custom_store = state
      .service()
      .filter(|service| !service.modules.job_store.delegates_to_queue());
    let Some(service) = custom_store else {
      return Err(ApiError::Plain {
        status: StatusCode::NOT_FOUND,
        message: "Job not found".to_string(),
      });
    };
    let team_id = active_team_id();
    let owner = service
      .modules
      .job_store
      .owner(&id, kind)
      .await
      .map_err(|error| job_store_error(error, "jobStore.owner"))?;
    let Some(owner) = owner else {
      return Err(ApiError::Plain {
        status: StatusCode::NOT_FOUND,
        message: "Job not found".to_string(),
      });
    };
    let owned = match &owner.matches_team {
      Some(matches_team) => matches_team(&team_id),
      None => owner.team_id == team_id,
    };
    if !owned {
      return Err(ApiError::Plain {
        status: StatusCode::FORBIDDEN,
        message: "Forbidden".to_string(),
      });
    }
    if owner
      .expires_at_ms
      .is_some_and(|expires| expires <= now_ms())
    {
      return Err(ApiError::Plain {
        status: StatusCode::NOT_FOUND,
        message: "Job expired".to_string(),
      });
    }
    false
  };

  let robots_blocked = state
    .store
    .get_crawl_robots_blocked(&id)
    .await
    .map_err(queue_error)?;

  let job_ids = state.store.get_crawl_jobs(&id).await.map_err(queue_error)?;
  let mut errors: Vec<CrawlErrorEntry> = Vec::new();
  for job_id in job_ids {
    let Some(job) = job_json(&state, &job_id).await else {
      continue;
    };
    let Some(failed_reason) = job.get("failedReason").and_then(Value::as_str) else {
      continue;
    };
    if failed_reason.is_empty() {
      continue;
    }
    let (code, error) = deserialize_transportable(failed_reason);
    // Raced redirects are expected bookkeeping, not user-facing failures.
    if code.as_deref() == Some("SCRAPE_RACED_REDIRECT_ERROR") {
      continue;
    }
    let timestamp = job
      .get("finishedOn")
      .and_then(Value::as_i64)
      .and_then(iso_ms);
    let data = job.get("data").cloned().unwrap_or(Value::Null);
    let job_ctx = job_context(&data);
    let job_zdr = stored_zero_data_retention(&data).unwrap_or(job_ctx.zero_data_retention)
      || job_ctx.zero_data_retention;
    let url = if job_zdr || zero_data_retention {
      "<redacted due to zero data retention>".to_string()
    } else {
      data
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("<redacted due to zero data retention>")
        .to_string()
    };
    errors.push(CrawlErrorEntry {
      id: job_id,
      timestamp,
      url,
      code,
      error,
      requires_action: None,
    });
  }

  Ok(Json(CrawlErrorsResponse {
    errors,
    robots_blocked,
  }))
}

/// `deserializeTransportableError` from `lib/error-serde.ts`: a failure is
/// stored as `CODE|{"message": …}`. Anything else is a plain message.
fn deserialize_transportable(failed_reason: &str) -> (Option<String>, String) {
  let parsed =
    firecrawl_types::error_transport::TransportedFailure::parse(failed_reason).and_then(|error| {
      Some((
        error.code,
        error.payload.get("message")?.as_str()?.to_owned(),
      ))
    });
  match parsed {
    Some((code, message)) => (Some(code), message),
    None => (None, failed_reason.to_string()),
  }
}

// ---------------------------------------------------------------------------
// POST /v2/batch/scrape — controllers/v2/batch-scrape.ts.
// ---------------------------------------------------------------------------

/// `batchScrapeRequestSchemaBase`: `urls` next to the flattened scrape
/// options, ported from `controllers/v2/types.ts`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchScrapeRequest {
  pub urls: Vec<String>,
  #[serde(default = "default_origin")]
  pub origin: String,
  #[serde(default)]
  pub webhook: Option<Value>,
  #[serde(default)]
  pub append_to_id: Option<String>,
  #[serde(default = "default_true", rename = "ignoreInvalidURLs")]
  pub ignore_invalid_urls: bool,
  #[serde(default)]
  pub max_concurrency: Option<u32>,
  #[serde(default)]
  pub zero_data_retention: Option<bool>,
  #[serde(default)]
  pub integration: Option<Value>,
  #[serde(flatten)]
  pub options: ScrapeOptions,
}

pub async fn batch_scrape_controller(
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
    RequestKind::BatchScrape,
    current_caller(),
    body,
    Some("/v2/batch/scrape"),
    Some("POST"),
    header_map(&headers),
  )
  .await
  {
    Ok(opened) => opened,
    Err(response) => return Ok(response),
  };
  let contributed = service.requests.top_level_fields(RequestKind::BatchScrape);
  let core_body = strip_contributed_fields(opened.body.clone(), &contributed, &[]);
  validate_batch_scrape_wire(&core_body)?;
  let translated = translate_request(RequestKind::BatchScrape, &opened.body, &service.requests)
    .map_err(|error| ApiError::BadRequest {
      message: error.to_string(),
    })?;
  let TranslatedRequest::Generic(data) = translated else {
    return Err(ApiError::BadRequest {
      message: "request translation did not produce batch scrape data".to_string(),
    });
  };
  let mut request: BatchScrapeRequest =
    parse_strict(data.body, &[BATCH_KEYS, ScrapeOptions::KEYS])?;
  validate_scrape_options(&request.options)?;
  validate_webhook(request.webhook.as_ref())?;
  validate_max_concurrency(request.max_concurrency)?;
  request.options.apply_request_transforms();

  let mut ctx = opened.ctx.clone();
  let team_id = if ctx.team_id.is_empty() {
    TEAM_ID.to_string()
  } else {
    ctx.team_id.clone()
  };
  ctx.team_id = team_id.clone();
  ctx.owner = if ctx.owner.is_empty() {
    team_id.clone()
  } else {
    ctx.owner.clone()
  };
  ctx.zero_data_retention = request
    .zero_data_retention
    .unwrap_or(ctx.zero_data_retention);
  let ctx_value = context_value(&ctx);
  let request_id = ctx.request_id.clone();

  scope(ctx.clone(), async move {
    // A batch scrape may append to an existing batch (never to a crawl).
    let mut append_target: Option<StoredCrawl> = None;
    if let Some(append_to_id) = request.append_to_id.as_deref() {
      let target = state
        .store
        .get_crawl(append_to_id)
        .await
        .map_err(queue_error)?;
      let Some(target) = target else {
        return Err(ApiError::Plain {
          status: StatusCode::NOT_FOUND,
          message: "Job not found".to_string(),
        });
      };
      let has_crawler_options = target.crawler_options.as_ref().is_some_and(|options| {
        serde_json::to_value(options)
          .ok()
          .is_some_and(|v| !v.is_null())
      });
      if has_crawler_options || target.team_id != team_id {
        return Err(ApiError::Plain {
          status: StatusCode::NOT_FOUND,
          message: "Job not found".to_string(),
        });
      }
      append_target = Some(target);
    }

    // URL validation, ported from the ignoreInvalidURLs partition.
    let mut urls: Vec<String> = Vec::new();
    let mut invalid: Vec<String> = Vec::new();
    if request.ignore_invalid_urls {
      for url in &request.urls {
        match admit_url(url, state.config.allow_local_webhooks) {
          Ok(normalized) => urls.push(normalized),
          Err(_) => invalid.push(url.clone()),
        }
      }
    } else {
      for url in &request.urls {
        let normalized = admit_url(url, state.config.allow_local_webhooks)
          .map_err(|message| ApiError::BadRequest { message })?;
        urls.push(normalized);
      }
    }
    if urls.is_empty() {
      return Err(ApiError::Plain {
        status: StatusCode::BAD_REQUEST,
        message: "No valid URLs provided".to_string(),
      });
    }
    let invalid_urls = (!invalid.is_empty()).then_some(invalid);

    let id = request
      .append_to_id
      .clone()
      .unwrap_or_else(|| Uuid::now_v7().to_string());

    if request.append_to_id.is_none() {
      let batch_job = job_record(
        &id,
        JobKind::BatchScrape,
        &ctx,
        ctx.request_id.clone(),
        Some(request.origin.clone()),
        u32::try_from(urls.len()).ok(),
        false,
        false,
      );
      register_job(&service, &batch_job).await;
    }

    // A batch scrape has no kickoff job, so register the FoundationDB group
    // record before persisting crawl state or publishing any page jobs, matching
    // upstream `batch-scrape.ts`'s `crawlGroup.addGroup` call. Redis is a no-op.
    state
      .queue
      .ensure_fdb_group(&id, TEAM_ID)
      .await
      .map_err(queue_error)?;

    let priority = if urls.len() > BATCH_LARGE_JOB_THRESHOLD {
      resolve_job_priority(&service, &ctx, BATCH_LARGE_JOB_PRIORITY).await
    } else {
      BATCH_JOB_PRIORITY
    };
    let zero_data_retention = ctx.zero_data_retention;

    // The stored crawl this batch runs under: the append target when appending,
    // otherwise a fresh record (`crawlerOptions: null` marks a batch scrape).
    let stored_value: Value = match append_target.as_ref() {
      Some(target) => serde_json::to_value(target).unwrap_or(Value::Null),
      None => json!({
        "team_id": &team_id,
        "crawlerOptions": Value::Null,
        "scrapeOptions": serde_json::to_value(&request.options).unwrap_or(Value::Null),
        "internalOptions": {
          "teamId": &team_id,
          "crawlId": &id,
          "disableSmartWaitCache": true,
          "zeroDataRetention": zero_data_retention,
        },
        "createdAt": now_ms(),
        "v1": true,
        "webhook": &request.webhook,
        "origin": &request.origin,
        "maxConcurrency": request.max_concurrency,
        "zeroDataRetention": zero_data_retention,
        "requestId": &request_id,
        "ctx": &ctx_value,
      }),
    };

    if append_target.is_none() {
      let stored: StoredCrawl = from_wire(stored_value.clone(), "batch stored crawl")?;
      state
        .store
        .save_crawl(&id, &stored)
        .await
        .map_err(queue_error)?;
    }

    let stored_for_lock: StoredCrawl = from_wire(stored_value, "batch stored crawl")?;
    state
      .store
      .lock_urls(&id, &stored_for_lock, &urls)
      .await
      .map_err(queue_error)?;

    let mut jobs: Vec<ScrapeJob> = Vec::with_capacity(urls.len());
    for url in &urls {
      let data: ScrapeJobData = from_wire(
        json!({
          "mode": "single_urls",
          "url": url,
          "scrapeOptions": serde_json::to_value(&request.options).unwrap_or(Value::Null),
          "internalOptions": {
            "teamId": &team_id,
            "crawlId": &id,
            "unnormalizedSourceURL": url,
            "zeroDataRetention": zero_data_retention,
          },
          "team_id": &team_id,
          "crawl_id": &id,
          "origin": &request.origin,
          "webhook": &request.webhook,
          "priority": priority,
          "zeroDataRetention": zero_data_retention,
          "requestId": &request_id,
          "ctx": &ctx_value,
        }),
        "batch scrape job",
      )?;
      jobs.push(ScrapeJob {
        job_id: firecrawl_queue::new_job_id(),
        data,
        priority: Some(priority),
      });
    }

    // The pages are tracked before anything can look at the batch, so it cannot
    // complete with some of them missing. A batch has no kickoff job.
    let job_ids: Vec<String> = jobs.iter().map(|job| job.job_id.clone()).collect();
    state
      .store
      .add_crawl_job_ids(&id, &job_ids)
      .await
      .map_err(queue_error)?;
    state
      .store
      .finish_crawl_kickoff(&id)
      .await
      .map_err(queue_error)?;
    state.store.reopen_crawl(&id).await.map_err(queue_error)?;
    state
      .store
      .track_active_crawl(&id)
      .await
      .map_err(queue_error)?;
    state
      .queue
      .add_scrape_jobs(jobs)
      .await
      .map_err(queue_error)?;

    if request.webhook.is_some() {
      crate::service::spawn_webhook_event(
        Arc::clone(&service),
        state.config.clone(),
        request.webhook.clone(),
        team_id.clone(),
        id.clone(),
        firecrawl_worker::WebhookEvent::BatchScrapeStarted,
        true,
        json!([]),
        None,
      );
    }

    let response = BatchScrapeResponse {
      success: True,
      url: format!(
        "{}/v2/batch/scrape/{}",
        request_base(&state.config, &headers),
        id
      ),
      id,
      invalid_urls,
    };
    let payload = serde_json::to_value(&response).map_err(|error| ApiError::Internal {
      message: error.to_string(),
    })?;
    let payload = finalize_response(
      &service,
      RequestKind::BatchScrape,
      payload,
      Some(&ctx),
      ctx.request_id.as_deref().unwrap_or(&response.id),
      vec![],
    )
    .await
    .map_err(|error| {
      tracing::error!(%error, "request.responding hook failed");
      ApiError::Internal {
        message: service.error_contact(Some(&Uuid::now_v7().to_string())),
      }
    })?;
    Ok(Json(payload).into_response())
  })
  .await
}

// ---------------------------------------------------------------------------
// POST /v2/map — controllers/v2/map.ts + lib/map-utils.ts + lib/map-cosine.ts.
// ---------------------------------------------------------------------------

/// `mapRequestSchemaBase` from `controllers/v2/types.ts`: the map-specific
/// fields plus the inherited crawler options.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MapRequest {
  pub url: String,
  #[serde(default = "default_origin")]
  pub origin: String,
  #[serde(default = "default_true")]
  pub include_subdomains: bool,
  #[serde(default = "default_true")]
  pub ignore_query_parameters: bool,
  #[serde(default)]
  pub search: Option<String>,
  #[serde(default = "default_sitemap_mode")]
  pub sitemap: SitemapMode,
  #[serde(default = "default_map_limit")]
  pub limit: f64,
  #[serde(default)]
  pub timeout: Option<f64>,
  #[serde(default)]
  pub use_mock: Option<String>,
  #[serde(default = "default_true")]
  pub filter_by_path: bool,
  #[serde(default)]
  pub location: Option<firecrawl_types::options::Location>,
  #[serde(default)]
  pub headers: Option<std::collections::BTreeMap<String, String>>,
  #[serde(default)]
  pub include_paths: Vec<String>,
  #[serde(default)]
  pub exclude_paths: Vec<String>,
  #[serde(default)]
  pub max_discovery_depth: Option<f64>,
  #[serde(default)]
  pub crawl_entire_domain: Option<bool>,
  #[serde(default)]
  pub allow_external_links: bool,
  #[serde(default)]
  pub allow_subdomains: bool,
  #[serde(default)]
  pub ignore_robots_txt: bool,
  #[serde(default)]
  pub robots_user_agent: Option<String>,
  #[serde(default = "default_true", rename = "deduplicateSimilarURLs")]
  pub deduplicate_similar_urls: bool,
  #[serde(default, rename = "regexOnFullURL")]
  pub regex_on_full_url: bool,
  #[serde(default)]
  pub delay: Option<f64>,
}

/// `applyMapScope` from `lib/map-utils.ts`: normalize, scope to the domain
/// (and subdomain or path), deduplicate, and prefer exact-host matches.
pub(crate) fn apply_map_scope(
  documents: Vec<MapDocument>,
  base_url: &str,
  ignore_query_parameters: bool,
  include_subdomains: bool,
  filter_by_path: bool,
  allow_external_links: bool,
) -> Vec<MapDocument> {
  let mut scoped: Vec<MapDocument> = Vec::new();
  for document in documents {
    let Ok(normalized) = check_and_update_url_for_map(&document.url, ignore_query_parameters)
    else {
      continue; // Drop malformed URLs.
    };
    let mut document = document;
    document.url = normalized.trim().to_string();
    if !is_same_domain(&document.url, base_url) {
      continue;
    }
    scoped.push(document);
  }

  let base_path = if filter_by_path && !allow_external_links {
    url::Url::parse(base_url)
      .map(|parsed| parsed.path().trim_end_matches('/').to_string())
      .unwrap_or_default()
  } else {
    String::new()
  };

  if !include_subdomains {
    scoped.retain(|document| is_same_subdomain(&document.url, base_url));
  }

  if !base_path.is_empty() {
    scoped.retain(|document| match url::Url::parse(&document.url) {
      Ok(parsed) => {
        let path = parsed.path().trim_end_matches('/');
        path == base_path || path.starts_with(&format!("{base_path}/"))
      }
      Err(_) => false,
    });
  }

  // `dedupeMapDocumentArray`: first occurrence wins unless a later one has a
  // title the first lacks.
  let mut positions: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
  let mut deduped: Vec<MapDocument> = Vec::new();
  for document in scoped {
    let known = positions
      .get(&document.url)
      .and_then(|index| deduped.get_mut(*index));
    match known {
      Some(existing) => {
        if document.title.is_some() && existing.title.is_none() {
          *existing = document;
        }
      }
      None => {
        positions.insert(document.url.clone(), deduped.len());
        deduped.push(document);
      }
    }
  }

  if !include_subdomains {
    return deduped;
  }
  prioritize_exact_host(deduped, base_url)
}

/// `createExactHostMatcher` + `prioritizeExactHost` from `lib/map-utils.ts`:
/// stably partition so exact-host URLs precede other subdomains.
fn prioritize_exact_host(documents: Vec<MapDocument>, base_url: &str) -> Vec<MapDocument> {
  let clean = |host: &str| {
    host
      .strip_prefix("www.")
      .unwrap_or(host)
      .to_ascii_lowercase()
  };
  let Some(base_host) = url::Url::parse(base_url)
    .ok()
    .and_then(|parsed| parsed.host_str().map(clean))
  else {
    return documents;
  };
  let is_exact = |document: &MapDocument| {
    url::Url::parse(&document.url)
      .ok()
      .and_then(|parsed| parsed.host_str().map(clean))
      .is_some_and(|host| host == base_host)
  };
  let mut exact: Vec<MapDocument> = Vec::new();
  let mut other: Vec<MapDocument> = Vec::new();
  for document in documents {
    if is_exact(&document) {
      exact.push(document);
    } else {
      other.push(document);
    }
  }
  if exact.is_empty() || other.is_empty() {
    exact.extend(other);
    return exact;
  }
  exact.extend(other);
  exact
}

/// `performCosineSimilarityV2` from `lib/map-cosine.ts`: word-count vectors
/// over the search terms, ranked matched-first, exact-host-first, then by
/// descending similarity.
fn cosine_rank(documents: Vec<MapDocument>, search: &str, base_url: &str) -> Vec<MapDocument> {
  let query = search.to_lowercase();
  let words: Vec<&str> = query
    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
    .filter(|word| !word.is_empty())
    .collect();
  if words.is_empty() {
    return documents;
  }
  let query_len = query.chars().count().max(1);
  let text_to_vector = |text: &str| -> Vec<f64> {
    let lower = text.to_lowercase();
    let text_len = lower.chars().count().max(1);
    words
      .iter()
      .map(|word| {
        let count = lower.match_indices(word).count();
        count as f64 / text_len as f64
      })
      .collect()
  };
  let search_vector = words
    .iter()
    .map(|word| {
      let count = query.match_indices(*word).count();
      count as f64 / query_len as f64
    })
    .collect::<Vec<f64>>();

  let clean = |host: &str| {
    host
      .strip_prefix("www.")
      .unwrap_or(host)
      .to_ascii_lowercase()
  };
  let base_host = url::Url::parse(base_url)
    .ok()
    .and_then(|parsed| parsed.host_str().map(clean));

  let mut scored: Vec<(bool, bool, f64, MapDocument)> = documents
    .into_iter()
    .map(|document| {
      let vector = text_to_vector(&document.url);
      let dot = vector
        .iter()
        .zip(search_vector.iter())
        .map(|(a, b)| a * b)
        .sum::<f64>();
      let magnitude = |vector: &[f64]| vector.iter().map(|v| v * v).sum::<f64>().sqrt();
      let denominator = magnitude(&vector) * magnitude(&search_vector);
      let score = if denominator == 0.0 {
        0.0
      } else {
        dot / denominator
      };
      let exact_host = base_host.as_deref().is_some_and(|base| {
        url::Url::parse(&document.url)
          .ok()
          .and_then(|parsed| parsed.host_str().map(clean))
          .is_some_and(|host| host == base)
      });
      (score > 0.0, exact_host, score, document)
    })
    .collect();

  scored.sort_by(|a, b| {
    b.0
      .cmp(&a.0) // matched entries first
      .then(b.1.cmp(&a.1)) // exact host first within each tier
      .then(b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal)) // score descending
  });
  scored
    .into_iter()
    .map(|(_, _, _, document)| document)
    .collect()
}

/// The crawl options that only apply to `/crawl`, from
/// `getIgnoredMapCrawlOptions` in `controllers/v2/map.ts`.
const IGNORED_CRAWL_OPTIONS: [&str; 7] = [
  "includePaths",
  "excludePaths",
  "regexOnFullURL",
  "crawlEntireDomain",
  "deduplicateSimilarURLs",
  "delay",
  "ignoreRobotsTxt",
];

/// `mapController`: sitemap-mode discovery through the crawler, scoped and
/// ranked like `getMapResults`, answering with the MapResponse envelope.
pub async fn map_controller(
  State(state): State<Arc<AppState>>,
  headers: HeaderMap,
  AppJson(raw): AppJson<Value>,
) -> Result<Response, ApiError> {
  let service = state.service().ok_or_else(|| ApiError::Internal {
    message: error_contact(&Uuid::now_v7().to_string()),
  })?;
  let opened = match open_request(
    &service,
    RequestKind::Map,
    current_caller(),
    raw,
    Some("/v2/map"),
    Some("POST"),
    header_map(&headers),
  )
  .await
  {
    Ok(opened) => opened,
    Err(response) => return Ok(response),
  };
  let contributed = service.requests.top_level_fields(RequestKind::Map);
  let core_body = strip_contributed_fields(opened.body.clone(), &contributed, &[]);
  validate_map_wire(&core_body)?;
  let translated =
    translate_request(RequestKind::Map, &opened.body, &service.requests).map_err(|error| {
      ApiError::BadRequest {
        message: error.to_string(),
      }
    })?;
  let TranslatedRequest::Generic(data) = translated else {
    return Err(ApiError::BadRequest {
      message: "request translation did not produce map data".to_string(),
    });
  };
  let request: MapRequest = parse_strict(data.body, &[MAP_KEYS])?;
  validate_path_filters(&request.include_paths, &request.exclude_paths)?;

  let mut url = admit_url(&request.url, state.config.allow_local_webhooks)
    .map_err(|message| ApiError::BadRequest { message })?;
  if request.limit < 1.0 || request.limit > MAX_MAP_LIMIT {
    return Err(ApiError::BadRequest {
      message: "Bad Request".to_string(),
    });
  }
  if request.timeout.is_some_and(|timeout| timeout <= 0.0) {
    return Err(ApiError::BadRequest {
      message: "timeout must be a positive number of milliseconds".to_string(),
    });
  }

  let ctx = opened.ctx.clone();
  scope(ctx.clone(), async move {
  let map_id = Uuid::now_v7().to_string();

  // `getMapResults` builds the crawler with sitemap semantics: a sitemap-only
  // map lifts the internal discovery limit, and the mode maps onto the
  // stored ignoreSitemap/sitemapOnly flags.
  let crawler_options: CrawlerOptions = from_wire(
    json!({
      "limit": if request.sitemap == SitemapMode::Only { 10_000_000.0 } else { request.limit },
      "allowExternalLinks": request.allow_external_links,
      "allowSubdomains": request.allow_subdomains,
      "ignoreRobotsTxt": request.ignore_robots_txt,
      "robotsUserAgent": request.robots_user_agent,
      "sitemap": request.sitemap.as_str(),
      "ignoreQueryParameters": request.ignore_query_parameters,
      "maxDiscoveryDepth": request.max_discovery_depth,
      "ignoreSitemap": request.sitemap == SitemapMode::Skip,
      "sitemapOnly": request.sitemap == SitemapMode::Only,
    }),
    "map crawler options",
  )?;

  // A country can only be honoured by a proxy there; the languages are sent
  // to the site the way a browser would.
  let mut request_headers = request.headers.clone().unwrap_or_default();
  if let Some(languages) = request
    .location
    .as_ref()
    .and_then(|at| at.languages.as_ref())
    && !languages.is_empty()
  {
    request_headers
      .entry("accept-language".to_string())
      .or_insert_with(|| languages.join(","));
  }
  let only_sitemap = request.sitemap == SitemapMode::Only;
  let fetch = async {
    // A site that moved to another domain is mapped there.
    let resolved = firecrawl_crawler::resolve_redirects(&state.config, &url).await;
    if !is_same_domain(&url, &resolved)
      && let (Ok(mut moved), Ok(target)) = (url::Url::parse(&url), url::Url::parse(&resolved))
      && moved.set_host(target.host_str()).is_ok()
    {
      url = moved.to_string();
    }
    let crawler = Crawler::new(state.config.clone(), url.clone(), crawler_options)
      .with_headers(&request_headers);
    crawler.try_get_sitemap(true, only_sitemap, false).await
  };
  let links = match request.timeout {
    Some(timeout_ms) => {
      let timeout = Duration::from_micros((timeout_ms.max(0.0) * 1000.0) as u64);
      match tokio::time::timeout(timeout, fetch).await {
        Ok(links) => links,
        Err(_) => {
          return Err(ApiError::Scrape {
            failure: ScrapeFailure::MapTimeout,
            job_id: Some(map_id),
          });
        }
      }
    }
    None => fetch.await,
  };

  let mut documents: Vec<MapDocument> = links
    .into_iter()
    .map(|link| MapDocument {
      url: link,
      title: None,
      description: None,
    })
    .collect();

  documents = apply_map_scope(
    documents,
    &url,
    request.ignore_query_parameters,
    request.include_subdomains,
    request.filter_by_path,
    request.allow_external_links,
  );

  if let Some(search) = request.search.as_deref()
    && !search.trim().is_empty()
  {
    documents = cosine_rank(documents, search, &url);
  }
  documents.truncate(request.limit as usize);

  // Warnings, ported from map.ts: unused crawl-only options, then the
  // single-result hint for non-base-domain starts.
  let mut warnings: Vec<String> = Vec::new();
  if let Some(body) = core_body.as_object() {
    let sent: Vec<&str> = IGNORED_CRAWL_OPTIONS
      .into_iter()
      .filter(|key| body.get(*key).is_some_and(|value| !value.is_null()))
      .collect();
    if !sent.is_empty() {
      warnings.push(format!(
        "These parameters only apply to /crawl and have no effect on /map, so remove them from the request: {}.",
        sent.join(", ")
      ));
    }
  }
  if documents.len() <= 1
    && request.limit != 1.0
    && !is_base_domain(&url)
    && let Some(base) = extract_base_domain(&url)
  {
    warnings.push(format!(
      "Only {} result(s) found. For broader coverage, try mapping the base domain: {base}",
      documents.len()
    ));
  }

  let response = MapResponse {
    success: True,
    id: map_id,
    links: Some(documents),
    warning: (!warnings.is_empty()).then(|| warnings.join(" ")),
  };
  let payload = serde_json::to_value(&response).map_err(|error| ApiError::Internal {
    message: error.to_string(),
  })?;
  let payload = finalize_response(
    &service,
    RequestKind::Map,
    payload,
    Some(&ctx),
    ctx.request_id.as_deref().unwrap_or(&response.id),
    vec![],
  )
  .await
  .map_err(|error| {
    tracing::error!(%error, "request.responding hook failed");
    ApiError::Internal {
      message: service.error_contact(Some(&Uuid::now_v7().to_string())),
    }
  })?;
  Ok(Json(payload).into_response())
  })
  .await
}

// ---------------------------------------------------------------------------
// GET /v2/crawl/ongoing — controllers/v2/crawl-ongoing.ts.
// ---------------------------------------------------------------------------

pub async fn crawl_ongoing_controller(
  State(state): State<Arc<AppState>>,
) -> Result<Json<OngoingCrawlsResponse>, ApiError> {
  let mut ids = state.store.active_crawls().await.map_err(queue_error)?;
  // Ids are time-ordered, so this lists crawls oldest first.
  ids.sort();

  let team_id = active_team_id();
  let mut crawls: Vec<OngoingCrawl> = Vec::new();
  for id in ids {
    let stored = state.store.get_crawl(&id).await.map_err(queue_error)?;
    let Some(stored) = stored else {
      continue;
    };
    // Batch scrapes have no crawler options and are not listed.
    if stored.cancelled.unwrap_or(false) || stored.crawler_options.is_none() {
      continue;
    }
    let stored_value = serde_json::to_value(&stored).unwrap_or(Value::Null);
    if crawl_context(&stored_value).team_id != team_id {
      continue;
    }
    let finished = state
      .store
      .is_crawl_finish_marked(&id)
      .await
      .map_err(queue_error)?;
    if finished {
      continue;
    }
    let created_ms = stored.created_at.unwrap_or(0);
    let stored_options = stored
      .crawler_options
      .as_ref()
      .and_then(|options| serde_json::to_value(options).ok())
      .unwrap_or(Value::Null);
    let mut options = to_v2_crawler_options(&stored_options);
    if let Some(map) = options.as_object_mut() {
      map.insert(
        "scrapeOptions".to_string(),
        serde_json::to_value(&stored.scrape_options).unwrap_or(Value::Null),
      );
    }
    crawls.push(OngoingCrawl {
      id,
      team_id: stored.team_id.clone(),
      url: stored.origin_url.clone().unwrap_or_default(),
      created_at: iso_ms(created_ms).unwrap_or_default(),
      options,
    });
  }

  Ok(Json(OngoingCrawlsResponse {
    success: True,
    crawls,
  }))
}

// ---------------------------------------------------------------------------
// GET /v2/concurrency-check — controllers/v2/concurrency-check.ts.
// ---------------------------------------------------------------------------

pub async fn concurrency_check_controller(
  State(state): State<Arc<AppState>>,
) -> Result<Json<ConcurrencyCheckResponse>, ApiError> {
  let ctx = active_context();
  tracing::debug!(
    owner = %ctx.owner,
    trace_id = %ctx.trace_id,
    "concurrency check"
  );
  let counts = state
    .queue
    .scrape_queue()
    .get_job_counts()
    .await
    .map_err(|error| queue_error(error.into()))?;
  let max_concurrency = match state.service() {
    Some(service) => service
      .modules
      .limits
      .concurrency(&ctx)
      .await
      .map(i64::from),
    None => None,
  };
  Ok(Json(ConcurrencyCheckResponse {
    success: True,
    concurrency: count_i64(counts.active),
    max_concurrency,
  }))
}

// ---------------------------------------------------------------------------
// GET /v2/team/queue-status — controllers/v2/queue-status.ts.
// ---------------------------------------------------------------------------

pub async fn team_queue_status_controller(
  State(state): State<Arc<AppState>>,
) -> Result<Json<QueueStatusResponse>, ApiError> {
  let ctx = active_context();
  let team_id = if ctx.team_id.is_empty() {
    TEAM_ID.to_string()
  } else {
    ctx.team_id.clone()
  };
  let counts = state
    .queue
    .scrape_queue()
    .get_job_counts()
    .await
    .map_err(|error| queue_error(error.into()))?;

  let most_recent_success = state
    .store
    .most_recent_success(&team_id)
    .await
    .unwrap_or_else(|error| {
      tracing::warn!(%error, "Failed to read most recent success");
      None
    });
  let max_concurrency = match state.service() {
    Some(service) => service
      .modules
      .limits
      .concurrency(&ctx)
      .await
      .map(i64::from),
    None => None,
  };

  Ok(Json(QueueStatusResponse {
    success: True,
    jobs_in_queue: count_i64(counts.active.saturating_add(counts.waiting)),
    active_jobs_in_queue: count_i64(counts.active),
    waiting_jobs_in_queue: count_i64(counts.waiting),
    max_concurrency,
    most_recent_success,
  }))
}

// ---------------------------------------------------------------------------
// Health and root — controllers/health.ts and index.ts.
// ---------------------------------------------------------------------------

/// Liveness checks that the API process can respond.
pub async fn health_controller() -> Json<Value> {
  Json(json!({ "status": "ok" }))
}

/// Readiness requires a writable connection to the crawl-state Redis and,
/// when `NUQ_BACKEND=fdb` selected the FoundationDB queue backend, a
/// responsive FoundationDB cluster (`nuqFdbHealthCheck`).
pub async fn readiness_controller(State(state): State<Arc<AppState>>) -> Response {
  let store_check = state.store.check_writable();
  match readiness_check(&state.queue, async {
    store_check.await.map_err(|error| error.to_string())
  })
  .await
  {
    Ok(()) => health_controller().await.into_response(),
    Err("fdb") => (
      StatusCode::SERVICE_UNAVAILABLE,
      Json(json!({ "status": "unready", "dependency": "fdb" })),
    )
      .into_response(),
    Err(_) => (
      StatusCode::SERVICE_UNAVAILABLE,
      Json(json!({ "status": "unready", "dependency": "redis" })),
    )
      .into_response(),
  }
}

/// Shared readiness decision used by [`readiness_controller`]: FDB queue
/// readiness is checked first when selected, then the Redis crawl store.
async fn readiness_check(
  queue: &firecrawl_queue::QueueService,
  store_check: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), &'static str> {
  if queue.backend_kind() == QueueBackendKind::Fdb
    && !matches!(
      tokio::time::timeout(Duration::from_secs(1), queue.readiness()).await,
      Ok(Ok(()))
    )
  {
    return Err("fdb");
  }
  if !matches!(
    tokio::time::timeout(Duration::from_secs(1), store_check).await,
    Ok(Ok(()))
  ) {
    return Err("redis");
  }
  Ok(())
}

pub async fn root_controller() -> Json<Value> {
  Json(json!({
    "message": "Firecrawl API",
    "documentation_url": "https://docs.firecrawl.dev",
  }))
}

pub async fn e2e_test_controller() -> &'static str {
  "OK"
}

pub async fn is_production_controller(State(state): State<Arc<AppState>>) -> Json<Value> {
  Json(json!({
    "isProduction": state.config.env.as_deref() == Some("production"),
  }))
}

// ---------------------------------------------------------------------------
// Admin: /admin/ops — controllers/admin/* and lib/admin-auth.ts.
// ---------------------------------------------------------------------------

/// `redisHealthController` from `controllers/admin/redis-health.ts`, coarsely:
/// exercise SET/GET/DEL on the queue Redis and the rate-limit Redis and
/// report both.
pub async fn admin_redis_health_controller(State(state): State<Arc<AppState>>) -> Response {
  let queue_healthy = redis_healthy(state.config.redis_url.as_deref()).await;
  let rate_healthy = redis_healthy(state.config.redis_rate_limit_url.as_deref()).await;
  let details = json!({
    "queueRedis": if queue_healthy { "healthy" } else { "unhealthy" },
    "redisRateLimitClient": if rate_healthy { "healthy" } else { "unhealthy" },
  });
  if queue_healthy && rate_healthy {
    Json(json!({ "status": "healthy", "details": details })).into_response()
  } else {
    (
      StatusCode::INTERNAL_SERVER_ERROR,
      Json(json!({ "status": "unhealthy", "details": details })),
    )
      .into_response()
  }
}

/// One health probe per client, the original's retryOperation(3) with 2s
/// sleeps collapsed to a single attempt; an unset client reports unhealthy.
async fn redis_healthy(url: Option<&str>) -> bool {
  match url {
    Some(url) => match redis_probe(url).await {
      Ok(healthy) => healthy,
      Err(error) => {
        tracing::error!(%error, url = firecrawl_types::net::redact_url(url), "Redis health check failed");
        false
      }
    },
    None => false,
  }
}

/// The original's retryOperation(3) with 2s sleeps is collapsed to a single
/// probe per client.
async fn redis_probe(url: &str) -> Result<bool, redis::RedisError> {
  let mut connection = firecrawl_queue::connect_redis(url).await?;
  let _: () = redis::cmd("SET")
    .arg("test")
    .arg("test")
    .query_async(&mut connection)
    .await?;
  let value: Option<String> = redis::cmd("GET")
    .arg("test")
    .query_async(&mut connection)
    .await?;
  let _: () = redis::cmd("DEL")
    .arg("test")
    .query_async(&mut connection)
    .await?;
  Ok(value.as_deref() == Some("test"))
}

/// The `/admin/ops/metrics` body: the scrape queue's state gauges followed by
/// this process's own Prometheus metrics (the original's concurrency-limit and
/// nuq gauges have no equivalent state in the BullMQ port).
fn render_admin_metrics(counts: &firecrawl_queue::JobCounts) -> String {
  let mut text = String::from(
    "# HELP firecrawl_scrape_queue_jobs Jobs per state in the scrape queue\n\
     # TYPE firecrawl_scrape_queue_jobs gauge\n",
  );
  for (state_name, value) in [
    ("completed", counts.completed),
    ("failed", counts.failed),
    ("active", counts.active),
    ("waiting", counts.waiting),
    ("delayed", counts.delayed),
    ("paused", counts.paused),
  ] {
    text.push_str(&format!(
      "firecrawl_scrape_queue_jobs{{state=\"{state_name}\"}} {value}\n"
    ));
  }
  text.push_str(&firecrawl_telemetry::admin_metrics_text());
  text
}

/// `metricsController` from `controllers/admin/metrics.ts`, coarsely: the
/// BullMQ job counts of the scrape queue and this process's own HTTP and scrape
/// metrics in Prometheus text format (the original's concurrency-limit and nuq gauges have no equivalent state in
/// the BullMQ port).
pub async fn admin_metrics_controller(State(state): State<Arc<AppState>>) -> Response {
  let counts = match state.queue.scrape_queue().get_job_counts().await {
    Ok(counts) => counts,
    Err(error) => return queue_error(error.into()).into_response(),
  };
  let text = render_admin_metrics(&counts);
  ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

/// `nuqFdbGetMetrics` behind `/admin/ops/nuq-fdb-metrics`: FDB scrape queue
/// status counts and the pending-jobs gauge when the FDB backend is active,
/// otherwise the existing Redis queue metrics.
pub async fn admin_nuq_fdb_metrics_controller(State(state): State<Arc<AppState>>) -> Response {
  if state.queue.backend_kind() != QueueBackendKind::Fdb {
    return admin_metrics_controller(State(state)).await;
  }
  match state.queue.backend_metrics().await {
    Ok(text) => (
      [(
        header::CONTENT_TYPE,
        "text/plain; version=0.0.4; charset=utf-8",
      )],
      text,
    )
      .into_response(),
    Err(error) => queue_error(error).into_response(),
  }
}

/// `concurrencyQueueBackfillController` from
/// `controllers/admin/concurrency-queue-backfill.ts`. Repair expired Rust
/// worker leases while leaving BullMQ's waiting and active jobs intact.
pub async fn admin_backfill_controller(
  State(state): State<Arc<AppState>>,
  Query(query): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
  let redis = crate::middleware::main_redis(&state.config)
    .await
    .ok_or_else(|| ApiError::Internal {
      message: "Redis is unavailable".to_string(),
    })?;
  let summary = tokio::time::timeout(
    Duration::from_secs(30),
    firecrawl_queue::concurrency_repair::reconcile_team_leases(
      redis,
      query.get("teamId").map(String::as_str),
    ),
  )
  .await
  .map_err(|_| ApiError::Internal {
    message: "Concurrency lease reconciliation timed out".to_string(),
  })?
  .map_err(|error| ApiError::Internal {
    message: format!("Concurrency lease reconciliation failed: {error}"),
  })?;
  Ok(Json(
    json!({"ok":true,"teamsScanned":summary.teams_scanned,"teamsWithDrift":summary.teams_with_drift,"jobsRequeued":summary.jobs_requeued,"jobsStarted":summary.jobs_started,"expiredLeasesRemoved":summary.expired_leases_removed}),
  ))
}

/// JSON queue status for the admin surface (`/admin/ops/queue-status`), the
/// drop-in replacement for the Bull Board queue page.
pub async fn admin_queues_controller(
  State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
  let mut queues = Vec::new();
  for queue in state.queue.registry.queues() {
    let counts = queue
      .get_job_counts()
      .await
      .map_err(|error| queue_error(error.into()))?;
    queues.push(serde_json::json!({
      "name":queue.name(), "active":counts.active, "waiting":counts.waiting,
      "completed":counts.completed, "failed":counts.failed, "delayed":counts.delayed,
    }));
  }
  Ok(Json(serde_json::json!({"queues":queues})))
}

pub async fn admin_queue_status_controller(
  State(state): State<Arc<AppState>>,
) -> Result<Json<QueueStatusResponse>, ApiError> {
  team_queue_status_controller(State(state)).await
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn admin_metrics_body_exposes_queue_gauges_and_telemetry_metrics() {
    let counts = firecrawl_queue::JobCounts {
      waiting: 4,
      active: 2,
      delayed: 5,
      prioritized: 0,
      completed: 3,
      failed: 1,
      waiting_children: 0,
      paused: 0,
    };
    firecrawl_telemetry::record_http_request("v2", "GET", "/__test/admin_metrics", 200, 0.01, None);
    firecrawl_telemetry::record_search_provider_call(
      "__test_admin_metrics_provider",
      firecrawl_telemetry::SearchOutcome::Served,
    );
    let text = render_admin_metrics(&counts);
    for (state, value) in [
      ("completed", 3),
      ("failed", 1),
      ("active", 2),
      ("waiting", 4),
      ("delayed", 5),
      ("paused", 0),
    ] {
      assert!(
        text.contains(&format!(
          "firecrawl_scrape_queue_jobs{{state=\"{state}\"}} {value}\n"
        )),
        "missing gauge for {state}"
      );
    }
    assert!(text.contains(
      "http_request_duration_seconds_bucket{version=\"v2\",method=\"GET\",route=\"/__test/admin_metrics\",status=\"200\",le=\"+Inf\"} 1"
    ));
    assert!(text.contains(
      "firecrawl_search_provider_total{provider=\"__test_admin_metrics_provider\",outcome=\"served\"} 1"
    ));
    assert!(text.contains("# TYPE http_request_duration_seconds histogram"));
  }

  #[test]
  fn scrape_request_body_is_flat_like_the_original_schema() {
    let body = r#"{
      "url": "example.com",
      "onlyMainContent": false,
      "formats": ["markdown", "html"]
    }"#;
    assert!(matches!(
      serde_json::from_str::<ScrapeRequest>(body),
      Ok(request) if request.url == "example.com"
        && !request.options.only_main_content
        && request.options.formats.len() == 2
        && request.origin == "api"
    ));
    assert!(serde_json::from_str::<ScrapeRequest>("{}").is_err());
  }

  #[test]
  fn scrape_request_zero_data_retention_reaches_internal_options() {
    let body: ScrapeRequest =
      serde_json::from_str(r#"{"url":"https://example.com","zeroDataRetention":true}"#)
        .expect("request parses");
    let internal = scrape_internal_options(&body);
    assert!(internal.zero_data_retention);
    assert!(internal.zero_data_retention_active());
    assert_eq!(internal.team_id, TEAM_ID);
    assert_eq!(
      internal.unnormalized_source_url.as_deref(),
      Some("https://example.com")
    );

    let omitted: ScrapeRequest =
      serde_json::from_str(r#"{"url":"https://example.com"}"#).expect("request parses");
    assert!(!scrape_internal_options(&omitted).zero_data_retention);

    // Request-time option transforms keep the parsed flag.
    let mut transformed: ScrapeRequest = serde_json::from_str(
      r#"{"url":"https://example.com","zeroDataRetention":true,"timeout":30000,"proxy":"auto"}"#,
    )
    .expect("request parses");
    transformed.options.apply_request_transforms();
    assert!(scrape_internal_options(&transformed).zero_data_retention);
  }

  #[test]
  fn crawl_request_defaults_match_the_zod_schema() {
    let body = r#"{ "url": "https://example.com" }"#;
    assert!(matches!(
      serde_json::from_str::<CrawlRequest>(body),
      Ok(request) if request.limit == 10_000.0
        && request.sitemap == SitemapMode::Include
        && request.deduplicate_similar_urls
        && request.include_paths.is_empty()
        && request.scrape_options.only_main_content
        && request.origin == "api"
    ));
  }

  #[test]
  fn batch_request_keeps_ignore_invalid_urls_spelling() {
    let body = r#"{
      "urls": ["https://example.com"],
      "ignoreInvalidURLs": false
    }"#;
    assert!(matches!(
      serde_json::from_str::<BatchScrapeRequest>(body),
      Ok(request) if !request.ignore_invalid_urls && request.urls.len() == 1
    ));
  }

  #[test]
  fn map_request_defaults_match_the_zod_schema() {
    let body = r#"{ "url": "https://example.com" }"#;
    assert!(matches!(
      serde_json::from_str::<MapRequest>(body),
      Ok(request) if request.limit == 5_000.0
        && request.include_subdomains
        && request.ignore_query_parameters
        && request.filter_by_path
        && request.sitemap == SitemapMode::Include
        && request.timeout.is_none()
    ));
    assert!(matches!(
      serde_json::from_str::<MapRequest>(r#"{ "url": "https://example.com", "timeout": 0.5 }"#),
      Ok(request) if request.timeout == Some(0.5)
    ));
  }

  #[test]
  fn v0_crawler_options_mapping_matches_to_v0_crawler_options() {
    let value = to_v0_crawler_options(V0CrawlerOptions {
      include_paths: &["/blog".to_string()],
      exclude_paths: &[],
      limit: 50.0,
      crawl_entire_domain: Some(true),
      allow_external_links: true,
      allow_subdomains: true,
      ignore_robots_txt: true,
      robots_user_agent: &Some("agent".to_string()),
      sitemap: SitemapMode::Only,
      deduplicate_similar_urls: false,
      ignore_query_parameters: true,
      regex_on_full_url: true,
      max_discovery_depth: Some(3.0),
      delay: Some(1.0),
    });
    assert_eq!(value.get("includes"), Some(&json!(["/blog"])));
    assert_eq!(value.get("maxDepth"), Some(&json!(9999)));
    assert_eq!(value.get("limit"), Some(&json!(50.0)));
    assert_eq!(value.get("allowBackwardCrawling"), Some(&json!(true)));
    assert_eq!(value.get("ignoreSitemap"), Some(&json!(false)));
    assert_eq!(value.get("sitemapOnly"), Some(&json!(true)));
    assert_eq!(value.get("currentDiscoveryDepth"), Some(&json!(0)));
  }

  #[test]
  fn v2_crawler_options_round_trip_restores_the_request_shape() {
    let v0 = to_v0_crawler_options(V0CrawlerOptions {
      include_paths: &["/a".to_string()],
      exclude_paths: &["/b".to_string()],
      limit: 10.0,
      crawl_entire_domain: Some(true),
      allow_external_links: false,
      allow_subdomains: true,
      ignore_robots_txt: true,
      robots_user_agent: &None,
      sitemap: SitemapMode::Include,
      deduplicate_similar_urls: true,
      ignore_query_parameters: false,
      regex_on_full_url: false,
      max_discovery_depth: None,
      delay: None,
    });
    let v2 = to_v2_crawler_options(&v0);
    assert_eq!(v2.get("includePaths"), Some(&json!(["/a"])));
    assert_eq!(v2.get("crawlEntireDomain"), Some(&json!(true)));
    assert_eq!(v2.get("sitemap"), Some(&json!("include")));
    assert_eq!(v2.get("allowSubdomains"), Some(&json!(true)));
    // Stored defaults survive the reverse mapping.
    let v2 = to_v2_crawler_options(&json!({}));
    assert_eq!(v2.get("limit"), Some(&json!(10_000.0)));
    assert_eq!(v2.get("crawlEntireDomain"), Some(&json!(false)));
  }

  #[test]
  fn base_domain_helpers_match_the_original() {
    assert!(is_base_domain("https://example.com"));
    assert!(is_base_domain("https://www.example.com/"));
    assert!(!is_base_domain("https://blog.example.com"));
    assert!(!is_base_domain("https://example.com/page"));
    assert!(!is_base_domain("http://localhost:3002"));
    assert_eq!(
      extract_base_domain("https://blog.example.com/page").as_deref(),
      Some("example.com")
    );
    assert_eq!(
      extract_base_domain("https://example.co.uk").as_deref(),
      Some("example.co.uk")
    );
  }

  #[test]
  fn map_scope_filters_domain_subdomain_and_path() {
    let documents = |urls: &[&str]| -> Vec<MapDocument> {
      urls
        .iter()
        .map(|url| MapDocument {
          url: (*url).to_string(),
          title: None,
          description: None,
        })
        .collect()
    };
    let scoped = apply_map_scope(
      documents(&[
        "https://example.com/",
        "https://example.com/page/",
        "https://example.com/page?q=1",
        "https://sub.example.com/",
        "https://other.org/",
      ]),
      "https://example.com",
      true,
      true,
      false,
      false,
    );
    let urls: Vec<&str> = scoped.iter().map(|d| d.url.as_str()).collect();
    assert_eq!(
      urls,
      vec![
        "https://example.com",
        "https://example.com/page",
        "https://sub.example.com"
      ]
    );

    // Without subdomains the sub.example.com entry is dropped too.
    let scoped = apply_map_scope(
      documents(&["https://sub.example.com/", "https://example.com/"]),
      "https://example.com",
      true,
      false,
      false,
      false,
    );
    let urls: Vec<&str> = scoped.iter().map(|d| d.url.as_str()).collect();
    assert_eq!(urls, vec!["https://example.com"]);

    // Subpath maps stay inside the base path.
    let scoped = apply_map_scope(
      documents(&[
        "https://example.com/docs/a",
        "https://example.com/other",
        "https://example.com/docs",
      ]),
      "https://example.com/docs/",
      true,
      true,
      true,
      false,
    );
    let urls: Vec<&str> = scoped.iter().map(|d| d.url.as_str()).collect();
    // In the order they were found, so `limit` keeps the sitemap's first URLs.
    assert_eq!(
      urls,
      vec!["https://example.com/docs/a", "https://example.com/docs"]
    );
  }

  #[test]
  fn cosine_rank_puts_matches_first() {
    let documents = |urls: &[&str]| -> Vec<MapDocument> {
      urls
        .iter()
        .map(|url| MapDocument {
          url: (*url).to_string(),
          title: None,
          description: None,
        })
        .collect()
    };
    let ranked = cosine_rank(
      documents(&[
        "https://example.com/about",
        "https://example.com/blog/posts",
        "https://example.com/contact",
      ]),
      "blog posts",
      "https://example.com",
    );
    let urls: Vec<&str> = ranked.iter().map(|d| d.url.as_str()).collect();
    assert_eq!(urls.first(), Some(&"https://example.com/blog/posts"));

    // An empty search leaves the order untouched.
    let ranked = cosine_rank(
      documents(&["https://example.com/a", "https://example.com/b"]),
      "",
      "https://example.com",
    );
    assert_eq!(ranked.len(), 2);
  }

  #[test]
  fn transportable_error_deserialization() {
    let (code, message) =
      deserialize_transportable(r#"SCRAPE_TIMEOUT|{"message":"timed out | really"}"#);
    assert_eq!(code.as_deref(), Some("SCRAPE_TIMEOUT"));
    assert_eq!(message, "timed out | really");

    let (code, message) = deserialize_transportable("plain failure text");
    assert!(code.is_none());
    assert_eq!(message, "plain failure text");
  }

  #[test]
  fn extract_document_takes_first_array_element() {
    let document = json!([{ "url": "https://example.com", "metadata": { "statusCode": 200 } }]);
    let extracted = extract_document(Some(&document));
    assert!(matches!(
      extracted,
      Some(document) if document.url.as_deref() == Some("https://example.com")
    ));
    assert!(extract_document(None).is_none());
    assert!(extract_document(Some(&Value::Null)).is_none());
  }

  #[test]
  fn early_destination_check_preserves_test_only_opt_in() {
    for host in [
      "127.0.0.1",
      "10.0.0.1",
      "localhost",
      "x.localhost",
      "metadata.goog",
    ] {
      assert!(admit_url(&format!("http://{host}/"), false).is_err());
    }
    assert!(admit_url("http://127.0.0.1:8099/a", true).is_ok());
    assert!(admit_url("https://example.org", false).is_ok());
    assert!(admit_url("https://metadata.goog/", true).is_err());
  }

  #[test]
  fn wait_for_refine_bounds_wait_for() {
    let mut options = ScrapeOptions::default();
    assert!(wait_for_refine(&options).is_ok());
    options.timeout = Some(10_000);
    options.wait_for = firecrawl_types::options::WaitFor::Milliseconds(4_000);
    assert!(wait_for_refine(&options).is_ok());
    options.wait_for = firecrawl_types::options::WaitFor::Milliseconds(6_000);
    assert!(
      matches!(wait_for_refine(&options), Err(message) if message == "waitFor must not exceed half of timeout")
    );
  }

  #[test]
  fn query_parameter_parsing_rejects_non_digits() {
    assert!(matches!(parse_non_negative_int(None), Ok(None)));
    assert!(matches!(parse_non_negative_int(Some("42")), Ok(Some(42))));
    assert!(matches!(parse_non_negative_int(Some("0")), Ok(Some(0))));
    assert!(parse_non_negative_int(Some("-1")).is_err());
    assert!(parse_non_negative_int(Some("1.5")).is_err());
    assert!(parse_non_negative_int(Some("")).is_err());
  }

  #[test]
  fn params_preview_data_omits_undefined_options() {
    let options = crate::prompt_options::PromptCrawlerOptions {
      include_paths: Some(vec!["/blog".to_string()]),
      limit: Some(100.0),
      sitemap: Some(SitemapMode::Only),
      ..crate::prompt_options::PromptCrawlerOptions::default()
    };
    let data = crawl_params_preview_data("https://example.com", &options);
    assert_eq!(data.get("url"), Some(&json!("https://example.com")));
    assert_eq!(data.get("includePaths"), Some(&json!(["/blog"])));
    assert_eq!(data.get("limit"), Some(&json!(100.0)));
    assert_eq!(data.get("sitemap"), Some(&json!("only")));
    assert!(data.get("delay").is_none());
    assert!(data.get("excludePaths").is_none());
    assert!(data.get("crawlEntireDomain").is_none());
  }

  #[test]
  fn crawl_request_serializes_the_post_schema_shape() {
    // finalCrawlerOptions is the parsed request minus url/scrapeOptions/
    // prompt — the schema defaults ride along.
    let request = match serde_json::from_value::<CrawlRequest>(json!({
      "url": "https://example.com"
    })) {
      Ok(request) => request,
      Err(error) => panic!("crawl request must parse: {error}"),
    };
    let serialized = serde_json::to_value(&request).ok().unwrap_or_default();
    assert_eq!(serialized.get("limit"), Some(&json!(10_000.0)));
    assert_eq!(serialized.get("sitemap"), Some(&json!("include")));
    assert_eq!(serialized.get("deduplicateSimilarURLs"), Some(&json!(true)));
    let mut final_value = serialized;
    for key in ["url", "scrapeOptions", "prompt"] {
      if let Value::Object(map) = &mut final_value {
        map.remove(key);
      }
    }
    assert!(final_value.get("url").is_none());
    assert!(final_value.get("scrapeOptions").is_none());
    assert!(final_value.get("limit").is_some());
  }

  #[test]
  fn request_base_uses_forwarded_proto_and_host() {
    let mut headers = HeaderMap::new();
    headers.insert(
      header::HOST,
      axum::http::HeaderValue::from_static("api.example.com"),
    );
    assert_eq!(
      request_base_with(&headers, 0, None),
      "http://api.example.com"
    );
    headers.insert(
      axum::http::HeaderName::from_static("x-forwarded-proto"),
      axum::http::HeaderValue::from_static("https"),
    );
    headers.insert(
      axum::http::HeaderName::from_static("x-forwarded-host"),
      axum::http::HeaderValue::from_static("public.example.com"),
    );
    // Without EXPRESS_TRUST_PROXY forwarded headers are ignored.
    assert_eq!(
      request_base_with(&headers, 0, None),
      "http://api.example.com"
    );
    assert_eq!(
      request_base_with(&headers, 1, None),
      "https://public.example.com"
    );
    // A configured public base URL wins over request headers.
    assert_eq!(
      request_base_with(&headers, 1, Some("https://public.example.com/")),
      "https://public.example.com"
    );
    // Malformed Host values fall back instead of being echoed into links.
    let mut bad = HeaderMap::new();
    bad.insert(
      header::HOST,
      axum::http::HeaderValue::from_static("evil.example/path?x=1"),
    );
    assert_eq!(request_base_with(&bad, 0, None), "http://localhost");
    // Forwarded proto is restricted to http/https.
    let mut weird = HeaderMap::new();
    weird.insert(
      axum::http::HeaderName::from_static("x-forwarded-proto"),
      axum::http::HeaderValue::from_static("javascript"),
    );
    weird.insert(
      header::HOST,
      axum::http::HeaderValue::from_static("api.example.com"),
    );
    assert_eq!(request_base_with(&weird, 1, None), "http://api.example.com");
  }

  #[test]
  fn iso_format_matches_to_iso_string() {
    assert_eq!(iso_ms(0).as_deref(), Some("1970-01-01T00:00:00.000Z"));
    assert!(iso_ms(1_767_264_000_000).is_some());
  }

  #[derive(Debug)]
  struct ReadyMockFdb {
    healthy: std::sync::atomic::AtomicBool,
  }

  impl firecrawl_queue::queue::FdbQueueClient for ReadyMockFdb {
    fn health(&self) -> firecrawl_queue::queue::FdbFuture<'_, i64> {
      Box::pin(async move {
        if self.healthy.load(std::sync::atomic::Ordering::SeqCst) {
          Ok(1)
        } else {
          Err("fdb unavailable".to_string())
        }
      })
    }

    fn enqueue(
      &self,
      _queue: &str,
      _job: firecrawl_queue::queue::FdbEnqueueJob,
    ) -> firecrawl_queue::queue::FdbFuture<'_, bool> {
      Box::pin(async { Ok(true) })
    }

    fn read_job(
      &self,
      _queue: &str,
      _id: &str,
    ) -> firecrawl_queue::queue::FdbFuture<'_, Option<firecrawl_queue::queue::FdbJobSnapshot>> {
      Box::pin(async { Ok(None) })
    }

    fn claim_any(
      &self,
      _queue: &str,
      _token: &str,
      _ttl: Duration,
    ) -> firecrawl_queue::queue::FdbFuture<'_, Option<firecrawl_queue::queue::FdbClaimedJob>> {
      Box::pin(async { Ok(None) })
    }

    fn claim(
      &self,
      _queue: &str,
      _shard: u32,
      _token: &str,
      _ttl: Duration,
    ) -> firecrawl_queue::queue::FdbFuture<'_, Option<firecrawl_queue::queue::FdbClaimedJob>> {
      Box::pin(async { Ok(None) })
    }

    fn create_group(
      &self,
      _queue: &str,
      _id: &str,
      _owner: &str,
    ) -> firecrawl_queue::queue::FdbFuture<'_, bool> {
      Box::pin(async { Ok(true) })
    }

    fn renew(
      &self,
      _queue: &str,
      _id: &str,
      _token: &str,
      _ttl: Duration,
    ) -> firecrawl_queue::queue::FdbFuture<'_, bool> {
      Box::pin(async { Ok(false) })
    }

    fn finish(
      &self,
      _queue: &str,
      _id: &str,
      _token: &str,
      _outcome: firecrawl_queue::queue::FdbJobOutcome,
    ) -> firecrawl_queue::queue::FdbFuture<'_, bool> {
      Box::pin(async { Ok(false) })
    }

    fn requeue_expired(
      &self,
      _queue: &str,
      _id: &str,
      _expiry_ms: i64,
    ) -> firecrawl_queue::queue::FdbFuture<'_, bool> {
      Box::pin(async { Ok(false) })
    }

    fn counts(
      &self,
      _queue: &str,
    ) -> firecrawl_queue::queue::FdbFuture<'_, firecrawl_queue::queue::FdbQueueCounts> {
      Box::pin(async { Ok(firecrawl_queue::queue::FdbQueueCounts::default()) })
    }

    fn sweep_expired(
      &self,
      _queue: &str,
    ) -> firecrawl_queue::queue::FdbFuture<'_, firecrawl_queue::queue::FdbSweepSummary> {
      Box::pin(async { Ok(firecrawl_queue::queue::FdbSweepSummary::default()) })
    }

    fn ready_shards(
      &self,
      _queue: &str,
    ) -> firecrawl_queue::queue::FdbFuture<'_, Option<Vec<u32>>> {
      Box::pin(async { Ok(Some(Vec::new())) })
    }
  }

  #[tokio::test]
  async fn readiness_checks_fdb_then_redis_store() {
    let mock = Arc::new(ReadyMockFdb {
      healthy: std::sync::atomic::AtomicBool::new(true),
    });
    let queue = firecrawl_queue::QueueService::connect_fdb(
      mock.clone(),
      firecrawl_queue::queue::FdbQueueOptions::default(),
    );
    assert_eq!(readiness_check(&queue, async { Ok(()) }).await, Ok(()));
    mock
      .healthy
      .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(readiness_check(&queue, async { Ok(()) }).await, Err("fdb"));
    mock
      .healthy
      .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
      readiness_check(&queue, async { Err("redis down".to_string()) }).await,
      Err("redis")
    );
  }
}
