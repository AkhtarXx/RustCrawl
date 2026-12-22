//! Prometheus metrics, ported from `apps/api/src/lib/http-metrics.ts`,
//! `job-metrics.ts`, `search-metrics.ts`, `crawl-state-metrics.ts` and
//! `admin-metrics-registry.ts`, plus the request-outcome classification from
//! `apps/api/src/lib/error.ts` (`classifyRequestOutcome`, `normalizeErrorCode`)
//! and `redactAdminKey` from `admin-auth.ts` (the `route` label's key
//! redaction).
//!
//! Design: hand-rolled atomic counters/histograms instead of the `metrics`
//! facade — the needed surface (two fixed-bucket histograms, five counters,
//! one gauge, Prometheus text rendering) is small, dependency-free, and
//! unit-testable without a network; the facade + exporter crates are not in
//! the workspace dependency set. Storage is a `BTreeMap` from label tuple to
//! `Arc`-shared atomic state, so rendering is deterministic and label sets
//! stay bounded (callers pass fixed route patterns / known label values,
//! never raw URLs or IDs — same cardinality discipline as the original's
//! "fixed labels only" comments).
//!
//! Deviation from the original: `node-runtime-metrics.ts` (Node event-loop
//! lag, heap and GC series via prom-client's default registry) has no std
//! Rust equivalent; only `process_uptime_seconds` (via `std::time::Instant`)
//! is exported here. Process RSS would need a platform crate and is omitted
//! rather than adding a dependency.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use regex::Regex;

use firecrawl_types::ScrapeOptions;
use firecrawl_types::error::{ErrorCode, FaultDomain, ScrapeFailure};
use firecrawl_types::options::ProxyMode;

// ---------------------------------------------------------------------------
// Shared plumbing
// ---------------------------------------------------------------------------

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One histogram series: per-boundary counts plus an overflow bucket (values
/// above the last boundary), a total count and a nanosecond sum, all atomic so
/// recording never holds a lock (the map lock only hands out the `Arc`).
#[derive(Debug)]
struct Histogram {
  boundaries: Vec<f64>,
  buckets: Vec<AtomicU64>,
  overflow: AtomicU64,
  count: AtomicU64,
  sum_nanos: AtomicU64,
}

impl Histogram {
  fn new(boundaries: &[f64]) -> Self {
    Self {
      boundaries: boundaries.to_vec(),
      buckets: (0..boundaries.len()).map(|_| AtomicU64::new(0)).collect(),
      overflow: AtomicU64::new(0),
      count: AtomicU64::new(0),
      sum_nanos: AtomicU64::new(0),
    }
  }

  fn observe(&self, value: f64) {
    let mut index = None;
    for (i, boundary) in self.boundaries.iter().enumerate() {
      if value <= *boundary {
        index = Some(i);
        break;
      }
    }
    match index {
      Some(i) => {
        if let Some(bucket) = self.buckets.get(i) {
          bucket.fetch_add(1, Ordering::Relaxed);
        }
      }
      None => {
        self.overflow.fetch_add(1, Ordering::Relaxed);
      }
    }
    self.count.fetch_add(1, Ordering::Relaxed);
    let nanos = value * 1_000_000_000.0;
    if nanos.is_finite() && nanos > 0.0 {
      self.sum_nanos.fetch_add(nanos as u64, Ordering::Relaxed);
    }
  }
}

fn escape_label_value(value: &str) -> String {
  let mut out = String::with_capacity(value.len());
  for ch in value.chars() {
    match ch {
      '\\' => out.push_str("\\\\"),
      '"' => out.push_str("\\\""),
      '\n' => out.push_str("\\n"),
      other => out.push(other),
    }
  }
  out
}

/// `{k1="v1",k2="v2"}` for a series' label set.
fn labels_text(pairs: &[(&str, &str)]) -> String {
  let mut out = String::new();
  for (i, (key, value)) in pairs.iter().enumerate() {
    if i > 0 {
      out.push(',');
    }
    out.push_str(key);
    out.push_str("=\"");
    out.push_str(&escape_label_value(value));
    out.push('"');
  }
  out
}

fn series_labels(key_labels: &[&str], values: &[String]) -> String {
  labels_text(
    &key_labels
      .iter()
      .zip(values.iter())
      .map(|(label, value)| (*label, value.as_str()))
      .collect::<Vec<_>>(),
  )
}

fn render_histogram_family<K: Ord>(
  out: &mut String,
  map: &Mutex<BTreeMap<K, Arc<Histogram>>>,
  name: &str,
  help: &str,
  key_labels: &[&str],
  key_value: impl Fn(&K) -> Vec<String>,
) {
  let series = lock(map);
  if series.is_empty() {
    return;
  }
  out.push_str(&format!("# HELP {name} {help}\n"));
  out.push_str(&format!("# TYPE {name} histogram\n"));
  for (key, histogram) in series.iter() {
    let values = key_value(key);
    let labels = series_labels(key_labels, &values);
    let mut running: u64 = 0;
    for (i, boundary) in histogram.boundaries.iter().enumerate() {
      if let Some(bucket) = histogram.buckets.get(i) {
        running = running.saturating_add(bucket.load(Ordering::Relaxed));
      }
      let le = format!("{boundary}");
      out.push_str(&format!(
        "{name}_bucket{{{labels},le=\"{le}\"}} {running}\n"
      ));
    }
    let total = running.saturating_add(histogram.overflow.load(Ordering::Relaxed));
    out.push_str(&format!("{name}_bucket{{{labels},le=\"+Inf\"}} {total}\n"));
    let sum_secs = histogram.sum_nanos.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
    out.push_str(&format!("{name}_sum{{{labels}}} {sum_secs}\n"));
    out.push_str(&format!(
      "{name}_count{{{labels}}} {}\n",
      histogram.count.load(Ordering::Relaxed)
    ));
  }
}

fn render_counter_family<K: Ord>(
  out: &mut String,
  map: &Mutex<BTreeMap<K, Arc<AtomicU64>>>,
  name: &str,
  help: &str,
  key_labels: &[&str],
  key_value: impl Fn(&K) -> Vec<String>,
) {
  let series = lock(map);
  if series.is_empty() {
    return;
  }
  out.push_str(&format!("# HELP {name} {help}\n"));
  out.push_str(&format!("# TYPE {name} counter\n"));
  for (key, counter) in series.iter() {
    let labels = series_labels(key_labels, &key_value(key));
    out.push_str(&format!(
      "{name}{{{labels}}} {}\n",
      counter.load(Ordering::Relaxed)
    ));
  }
}

// ---------------------------------------------------------------------------
// http-metrics.ts
// ---------------------------------------------------------------------------

/// `http_request_duration_seconds` buckets, verbatim from http-metrics.ts.
const HTTP_DURATION_BUCKETS: [f64; 11] =
  [0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HttpDurationKey {
  version: String,
  method: String,
  route: String,
  status: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HttpErrorsKey {
  version: String,
  method: String,
  route: String,
  status: u16,
  code: String,
}

static HTTP_DURATION: LazyLock<Mutex<BTreeMap<HttpDurationKey, Arc<Histogram>>>> =
  LazyLock::new(|| Mutex::new(BTreeMap::new()));
static HTTP_ERRORS: LazyLock<Mutex<BTreeMap<HttpErrorsKey, Arc<AtomicU64>>>> =
  LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Codes in the upstream `ERROR_CODE_FAULT_DOMAIN` table that
/// `firecrawl-types`' `ErrorCode` enum does not carry (cloud-only or
/// endpoint-specific codes). They still get their exact `code` label in
/// `http_request_errors_total` when a response body names one.
const UPSTREAM_EXTRA_ERROR_CODES: [&str; 29] = [
  "THIRD_PARTY_DATA_TERMS_REQUIRED",
  "THIRD_PARTY_DATA_NOT_FOUND",
  "THIRD_PARTY_DATA_UNSUPPORTED_URL",
  "THIRD_PARTY_DATA_UNSUPPORTED_OPTION",
  "THIRD_PARTY_DATA_NOT_ENABLED",
  "THIRD_PARTY_DATA_ENRICHMENT_NOT_ENABLED",
  "INDEX_DAILY_LIMIT",
  "TOOL_DISCOVERY_UNAVAILABLE",
  "LLM_NOT_CONFIGURED",
  "US_ONLY_UNAVAILABLE",
  "ZDR_UNAVAILABLE",
  "SEARCH_MODE_UNAVAILABLE",
  "RESERVED_CAPACITY_UNAVAILABLE",
  "PARSE_UNSUPPORTED_OPTIONS",
  "CATEGORY_REMOVED",
  "SAFE_MODE_BLOCKED",
  "unsafe_domain_blocked",
  "thread_not_found",
  "thread_busy",
  "thread_expired",
  "threads_disabled",
  "exchange_not_enabled",
  "agent_not_found",
  "agent_status_unavailable",
  "zdr_threads_unsupported",
  "zdr_expired",
  "zdr_no_snapshots",
  "zdr_not_enabled",
  "zdr_retention_misconfigured",
];

fn is_registered_error_code(code: &str) -> bool {
  error_code_from_str(code).is_some() || UPSTREAM_EXTRA_ERROR_CODES.contains(&code)
}

/// The bounded `code` label for an error response, ported from
/// `getErrorMetricCode` in http-metrics.ts: `SCRAPE_SITE_ERROR_PROXY` for
/// proxy-caused site errors (the `markErrorForMetrics` case), the registered
/// error code from the response body, `none` without one, and `other` for
/// unregistered free text.
pub fn error_metric_code(proxy_site_error: bool, body_code: Option<&str>) -> String {
  const PROXY_SITE_ERROR_METRIC_CODE: &str = "SCRAPE_SITE_ERROR_PROXY";
  const NO_ERROR_CODE: &str = "none";
  const UNREGISTERED_ERROR_CODE: &str = "other";

  if proxy_site_error {
    return PROXY_SITE_ERROR_METRIC_CODE.to_string();
  }
  let Some(code) = body_code.filter(|code| !code.is_empty()) else {
    return NO_ERROR_CODE.to_string();
  };
  if is_registered_error_code(code) {
    code.to_string()
  } else {
    UNREGISTERED_ERROR_CODE.to_string()
  }
}

/// Records one HTTP request, ported from the timing middleware's observations
/// in `apps/api/src/routes/shared.ts`: the duration histogram for every
/// request, plus the error counter for status 400+ carrying the bounded
/// `code` label (resolve it first with [`error_metric_code`]). `route` must be
/// a matched route pattern ([`route_pattern`] for unmatched requests) — never
/// the raw request path.
pub fn record_http_request(
  version: &str,
  method: &str,
  route: &str,
  status: u16,
  duration_seconds: f64,
  error_code: Option<&str>,
) {
  let duration_key = HttpDurationKey {
    version: version.to_string(),
    method: method.to_string(),
    route: route.to_string(),
    status,
  };
  let histogram = {
    let mut series = lock(&HTTP_DURATION);
    Arc::clone(
      series
        .entry(duration_key)
        .or_insert_with(|| Arc::new(Histogram::new(&HTTP_DURATION_BUCKETS))),
    )
  };
  histogram.observe(duration_seconds);

  if status >= 400 {
    let error_key = HttpErrorsKey {
      version: version.to_string(),
      method: method.to_string(),
      route: route.to_string(),
      status,
      code: error_code.unwrap_or("none").to_string(),
    };
    let counter = {
      let mut series = lock(&HTTP_ERRORS);
      Arc::clone(series.entry(error_key).or_default())
    };
    counter.fetch_add(1, Ordering::Relaxed);
  }
}

/// UUID pattern from http-metrics.ts: matched request paths collapse to
/// `:id` so unmatched routes cannot mint a series per scanned URL. Stored as
/// an `Option` so construction never panics (the pattern is static and valid;
/// the `None` path simply skips collapsing).
static UUID_REGEX: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").ok()
});

/// Constant-time equality, port of `secretsMatch`'s timing-safe compare in
/// admin-auth.ts: scans the full length even on mismatch.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
  let mut diff = left.len() ^ right.len();
  let len = left.len().max(right.len());
  for i in 0..len {
    let l = left.get(i).copied().unwrap_or(0);
    let r = right.get(i).copied().unwrap_or(0);
    diff |= usize::from(l ^ r);
  }
  diff == 0
}

fn percent_decode(segment: &str) -> String {
  let bytes = segment.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    let hex_start = i.saturating_add(1);
    let hex_end = i.saturating_add(3);
    if bytes.get(i) == Some(&b'%')
      && let Some(digits) = bytes.get(hex_start..hex_end)
      && let Ok(digits) = std::str::from_utf8(digits)
      && let Ok(byte) = u8::from_str_radix(digits, 16)
    {
      out.push(byte);
      i = hex_end;
    } else {
      if let Some(byte) = bytes.get(i) {
        out.push(*byte);
      }
      i = i.saturating_add(1);
    }
  }
  String::from_utf8_lossy(&out).into_owned()
}

/// Replaces every path segment that is an admin key, so the path is safe to
/// log — port of `redactAdminKey` in `apps/api/src/lib/admin-auth.ts`,
/// including percent-decoding each segment before matching. Pass the current
/// and previous keys (`BULL_AUTH_KEY`, `BULL_AUTH_KEY_PREVIOUS`).
pub fn redact_admin_key(path: &str, keys: &[&str]) -> String {
  path
    .split('/')
    .map(|segment| {
      let decoded = percent_decode(segment);
      let matches_key = keys.iter().any(|key| {
        let trimmed = key.trim();
        !trimmed.is_empty()
          && (constant_time_eq(segment.as_bytes(), trimmed.as_bytes())
            || constant_time_eq(decoded.as_bytes(), trimmed.as_bytes()))
      });
      if matches_key { ":bullAuthKey" } else { segment }
    })
    .collect::<Vec<_>>()
    .join("/")
}

/// The `route` label for a request that matched no route pattern, ported from
/// `getRoutePattern` in http-metrics.ts: the admin-key-redacted path with
/// UUIDs collapsed to `:id`.
pub fn route_pattern(path: &str, keys: &[&str]) -> String {
  let redacted = redact_admin_key(path, keys);
  match UUID_REGEX.as_ref() {
    Some(regex) => regex.replace_all(&redacted, ":id").into_owned(),
    None => redacted,
  }
}

// ---------------------------------------------------------------------------
// Request outcome classification (lib/error.ts)
// ---------------------------------------------------------------------------

/// Bounded request outcome, port of `RequestOutcome` in
/// `apps/api/src/lib/error.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOutcome {
  Ok,
  PlatformError,
  TargetBlocked,
  RateLimit,
  ClientError,
}

impl RequestOutcome {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Ok => "ok",
      Self::PlatformError => "platform_error",
      Self::TargetBlocked => "target_blocked",
      Self::RateLimit => "rate_limit",
      Self::ClientError => "client_error",
    }
  }
}

/// `ErrorCode` lookup by wire string — the `CORE_FAULT_DOMAIN_MAP` lookup of
/// `lookupFaultDomain` in error.ts. Only the codes `firecrawl-types` carries
/// (its `ErrorCode::as_str` values) resolve; cloud-only codes fall through to
/// the HTTP-status classification like the original's `extraDomains` gap.
fn error_code_from_str(code: &str) -> Option<ErrorCode> {
  use ErrorCode::*;
  Some(match code {
    "SCRAPE_TIMEOUT" => ScrapeTimeout,
    "MAP_TIMEOUT" => MapTimeout,
    "UNKNOWN_ERROR" => UnknownError,
    "SCRAPE_ALL_ENGINES_FAILED" => ScrapeAllEnginesFailed,
    "SCRAPE_SSL_ERROR" => ScrapeSslError,
    "SCRAPE_SITE_ERROR" => ScrapeSiteError,
    "SCRAPE_PROXY_SELECTION_ERROR" => ScrapeProxySelectionError,
    "SCRAPE_PDF_PREFETCH_FAILED" => ScrapePdfPrefetchFailed,
    "SCRAPE_DOCUMENT_PREFETCH_FAILED" => ScrapeDocumentPrefetchFailed,
    "SCRAPE_JOB_CANCELLED" => ScrapeJobCancelled,
    "SCRAPE_RETRY_LIMIT" => ScrapeRetryLimit,
    "SCRAPE_ZDR_VIOLATION_ERROR" => ScrapeZdrViolationError,
    "SCRAPE_DNS_RESOLUTION_ERROR" => ScrapeDnsResolutionError,
    "SCRAPE_PDF_INSUFFICIENT_TIME_ERROR" => ScrapePdfInsufficientTimeError,
    "SCRAPE_PDF_ANTIBOT_ERROR" => ScrapePdfAntibotError,
    "SCRAPE_PDF_FETCH_PROXY_ERROR" => ScrapePdfFetchProxyError,
    "SCRAPE_PDF_OCR_REQUIRED" => ScrapePdfOcrRequired,
    "SCRAPE_DOCUMENT_ANTIBOT_ERROR" => ScrapeDocumentAntibotError,
    "SCRAPE_DOCUMENT_FETCH_PROXY_ERROR" => ScrapeDocumentFetchProxyError,
    "SCRAPE_UNSUPPORTED_FILE_ERROR" => ScrapeUnsupportedFileError,
    "SCRAPE_ACTION_ERROR" => ScrapeActionError,
    "SCRAPE_RACED_REDIRECT_ERROR" => ScrapeRacedRedirectError,
    "SCRAPE_NO_CACHED_DATA" => ScrapeNoCachedData,
    "SCRAPE_LOCKDOWN_CACHE_MISS" => ScrapeLockdownCacheMiss,
    "SCRAPE_SITEMAP_ERROR" => ScrapeSitemapError,
    "SCRAPE_MARKDOWN_NOT_AVAILABLE" => ScrapeMarkdownNotAvailable,
    "SCRAPE_ACTIONS_NOT_SUPPORTED" => ScrapeActionsNotSupported,
    "AGENT_INDEX_ONLY" => AgentIndexOnly,
    "SCRAPE_PROMPT_INJECTION_DETECTED" => ScrapePromptInjectionDetected,
    "SCRAPE_PAYWALLED_CONTENT" => ScrapePaywalledContent,
    "SCRAPE_JSON_CONTENT_TOO_LARGE" => ScrapeJsonContentTooLarge,
    "UNSUPPORTED_FILE_TYPE" => UnsupportedFileType,
    "CRAWL_DENIAL" => CrawlDenial,
    "UNSUPPORTED_SITE" => UnsupportedSite,
    "MAP_FAILED" => MapFailed,
    "BAD_REQUEST_INVALID_JSON" => BadRequestInvalidJson,
    "BAD_REQUEST" => BadRequest,
    "CONCURRENCY_QUEUE_TIMEOUT" => ConcurrencyQueueTimeout,
    "SCRAPE_SITE_RESTRICTION_BLOCKED" => ScrapeSiteRestrictionBlocked,
    _ => return None,
  })
}

/// Classifies an HTTP status code and optional error code into a bounded
/// [`RequestOutcome`], port of `classifyRequestOutcome` in error.ts: 2xx wins,
/// 429 is always `rate_limit`, a registered code maps through its fault
/// domain, and the status class decides the rest.
pub fn classify_request_outcome(status: u16, error_code: Option<&str>) -> RequestOutcome {
  if (200..300).contains(&status) {
    return RequestOutcome::Ok;
  }
  if status == 429 {
    return RequestOutcome::RateLimit;
  }
  if let Some(domain) = error_code
    .and_then(error_code_from_str)
    .map(ErrorCode::fault_domain)
  {
    return match domain {
      FaultDomain::Platform => RequestOutcome::PlatformError,
      FaultDomain::TargetBlocked => RequestOutcome::TargetBlocked,
      FaultDomain::Client => RequestOutcome::ClientError,
    };
  }
  if status == 408 || status >= 500 {
    return RequestOutcome::PlatformError;
  }
  if (400..500).contains(&status) {
    return RequestOutcome::ClientError;
  }
  RequestOutcome::Ok
}

/// Normalizes an error code to a strictly bounded label value, port of
/// `normalizeErrorCode` in error.ts: the exact registered code, or an
/// `HTTP_408` / `HTTP_429` / `HTTP_5XX` / `HTTP_4XX` / `NONE` fallback.
pub fn normalize_error_code(status: u16, error_code: Option<&str>) -> String {
  if let Some(code) = error_code.filter(|code| error_code_from_str(code).is_some()) {
    return code.to_string();
  }
  if status == 408 {
    return "HTTP_408".to_string();
  }
  if status == 429 {
    return "HTTP_429".to_string();
  }
  if status >= 500 {
    return "HTTP_5XX".to_string();
  }
  if (400..500).contains(&status) {
    return "HTTP_4XX".to_string();
  }
  "NONE".to_string()
}

// ---------------------------------------------------------------------------
// job-metrics.ts
// ---------------------------------------------------------------------------

/// `job_duration_seconds` buckets, verbatim from job-metrics.ts.
const JOB_DURATION_BUCKETS: [f64; 14] = [
  0.1, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0,
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct JobDurationKey {
  job_type: String,
  status: String,
}

static JOB_DURATION: LazyLock<Mutex<BTreeMap<JobDurationKey, Arc<Histogram>>>> =
  LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Records one background job's duration, the `jobDurationSeconds` histogram
/// (labels `type`, `status`; the original observes it around each queue job in
/// `nuq-worker-runner.ts` with statuses "success"/"failed").
pub fn record_job_duration(job_type: &str, status: &str, duration_seconds: f64) {
  let key = JobDurationKey {
    job_type: job_type.to_string(),
    status: status.to_string(),
  };
  let histogram = {
    let mut series = lock(&JOB_DURATION);
    Arc::clone(
      series
        .entry(key)
        .or_insert_with(|| Arc::new(Histogram::new(&JOB_DURATION_BUCKETS))),
    )
  };
  histogram.observe(duration_seconds);
}

/// `KNOWN_ERROR_RESULTS` from job-metrics.ts, verbatim.
const KNOWN_ERROR_RESULTS: [&str; 11] = [
  "SCRAPE_ALL_ENGINES_FAILED",
  "SCRAPE_TIMEOUT",
  "SCRAPE_SITE_ERROR",
  "SCRAPE_SSL_ERROR",
  "SCRAPE_DNS_RESOLUTION_ERROR",
  "SCRAPE_PROXY_SELECTION_ERROR",
  "SCRAPE_JOB_CANCELLED",
  "SCRAPE_RACED_REDIRECT_ERROR",
  "SCRAPE_ACTION_ERROR",
  "SCRAPE_UNSUPPORTED_FILE_ERROR",
  "UNKNOWN_ERROR",
];

/// The ISO-3166 alpha-2 codes of `countries` in
/// `apps/api/src/lib/validate-country.ts` (250 entries), lowercased and
/// sorted, plus the two Firecrawl pseudo-codes from job-metrics.ts
/// (`us-generic`, `us-whitelist`).
const KNOWN_COUNTRIES: [&str; 252] = [
  "ad",
  "ae",
  "af",
  "ag",
  "ai",
  "al",
  "am",
  "ao",
  "aq",
  "ar",
  "as",
  "at",
  "au",
  "aw",
  "ax",
  "az",
  "ba",
  "bb",
  "bd",
  "be",
  "bf",
  "bg",
  "bh",
  "bi",
  "bj",
  "bl",
  "bm",
  "bn",
  "bo",
  "bq",
  "br",
  "bs",
  "bt",
  "bv",
  "bw",
  "by",
  "bz",
  "ca",
  "cc",
  "cd",
  "cf",
  "cg",
  "ch",
  "ci",
  "ck",
  "cl",
  "cm",
  "cn",
  "co",
  "cr",
  "cu",
  "cv",
  "cw",
  "cx",
  "cy",
  "cz",
  "de",
  "dj",
  "dk",
  "dm",
  "do",
  "dz",
  "ec",
  "ee",
  "eg",
  "eh",
  "er",
  "es",
  "et",
  "fi",
  "fj",
  "fk",
  "fm",
  "fo",
  "fr",
  "ga",
  "gb",
  "gd",
  "ge",
  "gf",
  "gg",
  "gh",
  "gi",
  "gl",
  "gm",
  "gn",
  "gp",
  "gq",
  "gr",
  "gs",
  "gt",
  "gu",
  "gw",
  "gy",
  "hk",
  "hm",
  "hn",
  "hr",
  "ht",
  "hu",
  "id",
  "ie",
  "il",
  "im",
  "in",
  "io",
  "iq",
  "ir",
  "is",
  "it",
  "je",
  "jm",
  "jo",
  "jp",
  "ke",
  "kg",
  "kh",
  "ki",
  "km",
  "kn",
  "kp",
  "kr",
  "kw",
  "ky",
  "kz",
  "la",
  "lb",
  "lc",
  "li",
  "lk",
  "lr",
  "ls",
  "lt",
  "lu",
  "lv",
  "ly",
  "ma",
  "mc",
  "md",
  "me",
  "mf",
  "mg",
  "mh",
  "mk",
  "ml",
  "mm",
  "mn",
  "mo",
  "mp",
  "mq",
  "mr",
  "ms",
  "mt",
  "mu",
  "mv",
  "mw",
  "mx",
  "my",
  "mz",
  "na",
  "nc",
  "ne",
  "nf",
  "ng",
  "ni",
  "nl",
  "no",
  "np",
  "nr",
  "nu",
  "nz",
  "om",
  "pa",
  "pe",
  "pf",
  "pg",
  "ph",
  "pk",
  "pl",
  "pm",
  "pn",
  "pr",
  "ps",
  "pt",
  "pw",
  "py",
  "qa",
  "re",
  "ro",
  "rs",
  "ru",
  "rw",
  "sa",
  "sb",
  "sc",
  "sd",
  "se",
  "sg",
  "sh",
  "si",
  "sj",
  "sk",
  "sl",
  "sm",
  "sn",
  "so",
  "sr",
  "ss",
  "st",
  "sv",
  "sx",
  "sy",
  "sz",
  "tc",
  "td",
  "tf",
  "tg",
  "th",
  "tj",
  "tk",
  "tl",
  "tm",
  "tn",
  "to",
  "tr",
  "tt",
  "tv",
  "tw",
  "tz",
  "ua",
  "ug",
  "um",
  "us",
  "us-generic",
  "us-whitelist",
  "uy",
  "uz",
  "va",
  "vc",
  "ve",
  "vg",
  "vi",
  "vn",
  "vu",
  "wf",
  "ws",
  "xk",
  "ye",
  "yt",
  "za",
  "zm",
  "zw",
];

fn country_label(country: Option<&str>) -> String {
  let Some(country) = country else {
    return "none".to_string();
  };
  let lower = country.to_ascii_lowercase();
  if KNOWN_COUNTRIES.binary_search(&lower.as_str()).is_ok() {
    lower
  } else {
    "other".to_string()
  }
}

fn proxy_label(proxy: ProxyMode) -> &'static str {
  // The original reads the effective proxy string ("basic" | "auto" |
  // "stealth"→"enhanced", unset); this port's `ScrapeOptions::proxy` is the
  // two-valued enum, so the mapping is total.
  match proxy {
    ProxyMode::Basic => "basic",
    ProxyMode::Auto => "auto",
  }
}

fn result_label(error: Option<&ScrapeFailure>) -> &'static str {
  let Some(failure) = error else {
    return "success";
  };
  if matches!(failure, ScrapeFailure::JobCancelled) {
    return "SCRAPE_JOB_CANCELLED";
  }
  match failure.code().map(|code| code.as_str()) {
    Some(code) if KNOWN_ERROR_RESULTS.contains(&code) => code,
    _ => "other",
  }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ScrapeFinishedKey {
  country: String,
  proxy: String,
  result: &'static str,
}

static SCRAPE_FINISHED: LazyLock<Mutex<BTreeMap<ScrapeFinishedKey, Arc<AtomicU64>>>> =
  LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Counts one finished scrape job, port of `recordScrapeJobFinished` in
/// job-metrics.ts (labels: requested location country, proxy mode after
/// request defaults, and the final result — success, a known error code, or
/// other). Pass the error for a failed job.
pub fn record_scrape_job_finished(scrape_options: &ScrapeOptions, error: Option<&ScrapeFailure>) {
  record_scrape_finished(scrape_options, result_label(error));
}

/// Counts one finished scrape job whose failure has no transportable
/// `ScrapeFailure` to classify — the original's `resultLabel` fallback to
/// `"other"` when `processJob` throws a plain error (for example a retryable
/// Redis or worker error).
pub fn record_scrape_job_finished_other(scrape_options: &ScrapeOptions) {
  record_scrape_finished(scrape_options, "other");
}

fn record_scrape_finished(scrape_options: &ScrapeOptions, result: &'static str) {
  let key = ScrapeFinishedKey {
    country: country_label(
      scrape_options
        .location
        .as_ref()
        .and_then(|location| location.country.as_deref()),
    ),
    proxy: proxy_label(scrape_options.proxy).to_string(),
    result,
  };
  let counter = {
    let mut series = lock(&SCRAPE_FINISHED);
    Arc::clone(series.entry(key).or_default())
  };
  counter.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// search-metrics.ts
// ---------------------------------------------------------------------------

/// Outcome labels of `firecrawl_search_provider_total`, port of the
/// `outcomeOf` helper in search-metrics.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchOutcome {
  Served,
  Empty,
  Skipped,
  Error,
}

impl SearchOutcome {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Served => "served",
      Self::Empty => "empty",
      Self::Skipped => "skipped",
      Self::Error => "error",
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SearchKey {
  provider: String,
  outcome: &'static str,
}

static SEARCH_CALLS: LazyLock<Mutex<BTreeMap<SearchKey, Arc<AtomicU64>>>> =
  LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Counts one search provider call by outcome, port of `searchWithProvider`'s
/// counter increments in search-metrics.ts (the caller wraps the provider call
/// and records `Error` on throw, `Skipped` for a `None` result, `Served` /
/// `Empty` otherwise). Fixed labels only — never the query.
pub fn record_search_provider_call(provider: &str, outcome: SearchOutcome) {
  let key = SearchKey {
    provider: provider.to_string(),
    outcome: outcome.as_str(),
  };
  let counter = {
    let mut series = lock(&SEARCH_CALLS);
    Arc::clone(series.entry(key).or_default())
  };
  counter.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// crawl-state-metrics.ts
// ---------------------------------------------------------------------------

/// The `site` label of `firecrawl_crawl_state_missing_total`, port of the
/// union in crawl-state-metrics.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrawlStateSite {
  Gate,
  Finalizer,
}

impl CrawlStateSite {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Gate => "gate",
      Self::Finalizer => "finalizer",
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CrawlStateKey {
  site: &'static str,
}

static CRAWL_STATE_MISSING: LazyLock<Mutex<BTreeMap<CrawlStateKey, Arc<AtomicU64>>>> =
  LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Counts and logs a crawl job whose stored crawl document is missing, port of
/// `recordCrawlStateMissing` in crawl-state-metrics.ts (counter by site, plus
/// the warn log). Fixed labels only — never team or crawl IDs.
pub fn record_crawl_state_missing(site: CrawlStateSite, crawl_id: &str) {
  let key = CrawlStateKey {
    site: site.as_str(),
  };
  let counter = {
    let mut series = lock(&CRAWL_STATE_MISSING);
    Arc::clone(series.entry(key).or_default())
  };
  counter.fetch_add(1, Ordering::Relaxed);
  tracing::warn!(
    site = site.as_str(),
    crawl_id,
    "Stored crawl document missing for a live crawl"
  );
}

// ---------------------------------------------------------------------------
// admin-metrics-registry.ts
// ---------------------------------------------------------------------------

/// A Prometheus text collector appended after the registry output, port of
/// `AdminMetricsCollector` in admin-metrics-registry.ts (the original may
/// return a promise; collectors here are synchronous local reads).
pub type AdminMetricsCollector = Arc<dyn Fn() -> String + Send + Sync>;

static ADMIN_COLLECTORS: LazyLock<Mutex<Vec<AdminMetricsCollector>>> =
  LazyLock::new(|| Mutex::new(Vec::new()));

/// Registers an additional Prometheus text collector appended to
/// [`admin_metrics_text`]. Deduplicates by identity, like the original's
/// `includes` check.
pub fn register_admin_metrics_collector(collector: AdminMetricsCollector) {
  let mut collectors = lock(&ADMIN_COLLECTORS);
  if !collectors
    .iter()
    .any(|existing| Arc::ptr_eq(existing, &collector))
  {
    collectors.push(collector);
  }
}

/// Returns the registered admin metrics collectors.
pub fn get_admin_metrics_collectors() -> Vec<AdminMetricsCollector> {
  lock(&ADMIN_COLLECTORS).clone()
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

static PROCESS_START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Renders every metric this crate owns in Prometheus text format: the
/// histograms, the counters, and the process uptime gauge that stands in for
/// `node-runtime-metrics.ts`. Deterministic order (fixed families, sorted
/// label sets). This is the text the server's `/admin/ops/metrics` endpoint
/// serves.
pub fn render_prometheus() -> String {
  let mut out = String::new();
  if let Ok(handle) = tokio::runtime::Handle::try_current() {
    let runtime = handle.metrics();
    for (name, value) in [
      ("rust_tokio_workers", runtime.num_workers()),
      ("rust_tokio_alive_tasks", runtime.num_alive_tasks()),
      (
        "rust_tokio_global_queue_depth",
        runtime.global_queue_depth(),
      ),
    ] {
      out.push_str(&format!("# TYPE {name} gauge\n{name} {value}\n"));
    }
  }
  #[cfg(target_os = "linux")]
  if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
    for (field, name) in [
      ("VmRSS:", "process_resident_memory_bytes"),
      ("Threads:", "process_threads"),
    ] {
      let value = status
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok());
      if let Some(n) = value {
        let value = if field == "VmRSS:" {
          n.saturating_mul(1024)
        } else {
          n
        };
        out.push_str(&format!("# TYPE {name} gauge\n{name} {value}\n"));
      }
    }
  }

  render_histogram_family(
    &mut out,
    &HTTP_DURATION,
    "http_request_duration_seconds",
    "Duration of HTTP requests in seconds",
    &["version", "method", "route", "status"],
    |key| {
      vec![
        key.version.clone(),
        key.method.clone(),
        key.route.clone(),
        key.status.to_string(),
      ]
    },
  );
  render_counter_family(
    &mut out,
    &HTTP_ERRORS,
    "http_request_errors_total",
    "HTTP responses with status 400 or above, by error code",
    &["version", "method", "route", "status", "code"],
    |key| {
      vec![
        key.version.clone(),
        key.method.clone(),
        key.route.clone(),
        key.status.to_string(),
        key.code.clone(),
      ]
    },
  );
  render_histogram_family(
    &mut out,
    &JOB_DURATION,
    "job_duration_seconds",
    "Duration of background jobs in seconds",
    &["type", "status"],
    |key| vec![key.job_type.clone(), key.status.clone()],
  );
  render_counter_family(
    &mut out,
    &SCRAPE_FINISHED,
    "scrape_jobs_finished_total",
    "Finished scrape jobs by requested location country, proxy mode after request defaults (unset when the job carries none) and final result: success, a known error code, or other",
    &["country", "proxy", "result"],
    |key| {
      vec![
        key.country.clone(),
        key.proxy.clone(),
        key.result.to_string(),
      ]
    },
  );
  render_counter_family(
    &mut out,
    &SEARCH_CALLS,
    "firecrawl_search_provider_total",
    "Search provider calls by outcome: served (answered with results), empty (answered with no results), skipped (returned null, so the next provider was tried) or error (threw)",
    &["provider", "outcome"],
    |key| vec![key.provider.clone(), key.outcome.to_string()],
  );
  render_counter_family(
    &mut out,
    &CRAWL_STATE_MISSING,
    "firecrawl_crawl_state_missing_total",
    "Times a live crawl or batch scrape job found no stored crawl document, by site: gate (concurrency admission) or finalizer (crawl completion)",
    &["site"],
    |key| vec![key.site.to_string()],
  );

  out.push_str("# HELP process_uptime_seconds Process uptime in seconds\n");
  out.push_str("# TYPE process_uptime_seconds gauge\n");
  out.push_str(&format!(
    "process_uptime_seconds {}\n",
    PROCESS_START.elapsed().as_secs()
  ));

  out
}

/// The full `/admin/ops/metrics` body: [`render_prometheus`] followed by the
/// registered [`AdminMetricsCollector`] outputs joined like
/// `metricsController` in `apps/api/src/controllers/admin/metrics.ts` (extra
/// chunks are appended with a newline separator, empty ones dropped).
pub fn admin_metrics_text() -> String {
  let mut out = render_prometheus();
  for collector in get_admin_metrics_collectors() {
    let chunk = collector();
    if chunk.is_empty() {
      continue;
    }
    out.push('\n');
    out.push_str(&chunk);
  }
  out
}

#[cfg(test)]
mod tests {
  use firecrawl_types::error::ScrapeFailure;
  use firecrawl_types::options::Location;

  use super::*;

  /// The metric registries are process-wide statics, so tests that record or
  /// render metrics take this lock to keep before/after deltas exact.
  static METRICS_TEST_LOCK: Mutex<()> = Mutex::new(());

  fn test_guard() -> MutexGuard<'static, ()> {
    lock(&METRICS_TEST_LOCK)
  }

  fn sample_value(text: &str, series: &str) -> f64 {
    let prefix = format!("{series} ");
    text
      .lines()
      .find_map(|line| line.strip_prefix(&prefix))
      .and_then(|value| value.trim().parse::<f64>().ok())
      .unwrap_or(0.0)
  }

  fn counter_value(text: &str, name: &str, labels: &str) -> f64 {
    sample_value(text, &format!("{name}{{{labels}}}"))
  }

  // --- error_metric_code / classify / normalize ---------------------------

  #[test]
  fn runtime_metrics_follow_the_current_executor() {
    let _test_guard = test_guard();
    let rt = tokio::runtime::Builder::new_current_thread()
      .build()
      .expect("runtime");
    let _guard = rt.enter();
    let text = render_prometheus();
    assert!(text.contains("rust_tokio_workers 1\n"));
    assert!(text.contains("# TYPE rust_tokio_global_queue_depth gauge"));
    #[cfg(target_os = "linux")]
    assert!(text.contains("# TYPE process_resident_memory_bytes gauge"));
  }

  #[test]
  fn error_metric_code_bounds_the_code_label() {
    assert_eq!(error_metric_code(true, None), "SCRAPE_SITE_ERROR_PROXY");
    assert_eq!(error_metric_code(false, None), "none");
    assert_eq!(error_metric_code(false, Some("")), "none");
    assert_eq!(
      error_metric_code(false, Some("SCRAPE_SITE_ERROR")),
      "SCRAPE_SITE_ERROR"
    );
    assert_eq!(
      error_metric_code(false, Some("LLM_NOT_CONFIGURED")),
      "LLM_NOT_CONFIGURED"
    );
    assert_eq!(
      error_metric_code(false, Some("PARSE_UNSUPPORTED_OPTIONS")),
      "PARSE_UNSUPPORTED_OPTIONS"
    );
    assert_eq!(
      error_metric_code(false, Some("PARSE_UPLOAD_UNPARSED_LIMIT_REACHED")),
      "other"
    );
    assert_eq!(error_metric_code(false, Some("totally free text")), "other");
  }

  #[test]
  fn classify_request_outcome_matches_the_original_rules() {
    use RequestOutcome::*;
    assert_eq!(classify_request_outcome(200, None), Ok);
    assert_eq!(classify_request_outcome(202, None), Ok);
    assert_eq!(
      classify_request_outcome(200, Some("SCRAPE_DNS_RESOLUTION_ERROR")),
      Ok
    );
    assert_eq!(classify_request_outcome(429, None), RateLimit);
    assert_eq!(classify_request_outcome(429, Some("none")), RateLimit);
    // Known codes map through ERROR_CODE_FAULT_DOMAIN (ported to
    // `ErrorCode::fault_domain` in firecrawl-types).
    assert_eq!(
      classify_request_outcome(500, Some("SCRAPE_ALL_ENGINES_FAILED")),
      TargetBlocked
    );
    assert_eq!(
      classify_request_outcome(500, Some("SCRAPE_SITE_ERROR")),
      TargetBlocked
    );
    assert_eq!(
      classify_request_outcome(408, Some("SCRAPE_TIMEOUT")),
      PlatformError
    );
    assert_eq!(
      classify_request_outcome(500, Some("SCRAPE_RETRY_LIMIT")),
      PlatformError
    );
    assert_eq!(
      classify_request_outcome(500, Some("UNKNOWN_ERROR")),
      PlatformError
    );
    assert_eq!(
      classify_request_outcome(400, Some("BAD_REQUEST")),
      ClientError
    );
    // Unknown / missing codes (including codes the cloud-only original has,
    // like SAFE_MODE_BLOCKED) fall back to the HTTP status class.
    assert_eq!(classify_request_outcome(408, None), PlatformError);
    assert_eq!(classify_request_outcome(500, None), PlatformError);
    assert_eq!(classify_request_outcome(502, Some("other")), PlatformError);
    assert_eq!(
      classify_request_outcome(500, Some("SAFE_MODE_BLOCKED")),
      PlatformError
    );
    assert_eq!(classify_request_outcome(400, None), ClientError);
    assert_eq!(
      classify_request_outcome(404, Some("arbitrary text")),
      ClientError
    );
  }

  #[test]
  fn normalize_error_code_bounds_the_label_value() {
    assert_eq!(
      normalize_error_code(500, Some("SCRAPE_ALL_ENGINES_FAILED")),
      "SCRAPE_ALL_ENGINES_FAILED"
    );
    assert_eq!(
      normalize_error_code(408, Some("SCRAPE_TIMEOUT")),
      "SCRAPE_TIMEOUT"
    );
    assert_eq!(normalize_error_code(408, None), "HTTP_408");
    assert_eq!(normalize_error_code(429, Some("other")), "HTTP_429");
    assert_eq!(normalize_error_code(500, None), "HTTP_5XX");
    assert_eq!(
      normalize_error_code(503, Some("https://example.com/secret")),
      "HTTP_5XX"
    );
    assert_eq!(normalize_error_code(400, None), "HTTP_4XX");
    assert_eq!(normalize_error_code(401, Some("none")), "HTTP_4XX");
    assert_eq!(normalize_error_code(200, None), "NONE");
    assert_eq!(normalize_error_code(304, None), "NONE");
  }

  // --- redactAdminKey / route_pattern ---------------------------------------

  #[test]
  fn redact_admin_key_hides_key_segments_only() {
    let keys = ["sup3r-s3cret"];
    assert_eq!(
      redact_admin_key("/admin/sup3r-s3cret/metrics", &keys),
      "/admin/:bullAuthKey/metrics"
    );
    assert_eq!(redact_admin_key("/v2/scrape", &keys), "/v2/scrape");
    // Percent-encoded keys match too, like the original's decodeURIComponent.
    assert_eq!(
      redact_admin_key("/admin/key%2Fwith%2Bchars/metrics", &["key/with+chars"]),
      "/admin/:bullAuthKey/metrics"
    );
    // A malformed percent sequence keeps the raw segment (the original keeps
    // the raw segment when decodeURIComponent throws).
    assert_eq!(
      redact_admin_key("/admin/%E0%A4%/metrics", &keys),
      "/admin/%E0%A4%/metrics"
    );
  }

  #[test]
  fn route_pattern_collapses_uuids() {
    let path = "/v2/crawl/d39e6b84-6c1f-4f4e-9c68-3b8b16953a7b";
    assert_eq!(route_pattern(path, &[]), "/v2/crawl/:id");
  }

  // --- recorders + rendering -------------------------------------------------

  #[test]
  fn http_request_recording_renders_prometheus_text() {
    let _test_guard = test_guard();
    let route = "/__test/http/basic";
    record_http_request("v2", "POST", route, 200, 0.03, None);
    record_http_request("v2", "POST", route, 500, 2.0, Some("SCRAPE_TIMEOUT"));

    let text = render_prometheus();
    assert!(text.contains("# TYPE http_request_duration_seconds histogram"));
    assert!(text.contains(
      "http_request_duration_seconds_bucket{version=\"v2\",method=\"POST\",route=\"/__test/http/basic\",status=\"200\",le=\"0.05\"} 1"
    ));
    assert!(text.contains(
      "http_request_duration_seconds_bucket{version=\"v2\",method=\"POST\",route=\"/__test/http/basic\",status=\"500\",le=\"+Inf\"} 1"
    ));
    assert!(text.contains(
      "http_request_duration_seconds_sum{version=\"v2\",method=\"POST\",route=\"/__test/http/basic\",status=\"500\"} 2"
    ));
    assert!(text.contains(
      "# TYPE http_request_errors_total counter\nhttp_request_errors_total{version=\"v2\",method=\"POST\",route=\"/__test/http/basic\",status=\"500\",code=\"SCRAPE_TIMEOUT\"} 1"
    ));
    assert!(text.contains("# TYPE process_uptime_seconds gauge"));
  }

  #[test]
  fn http_histogram_boundaries_and_error_counter_deltas() {
    let _test_guard = test_guard();
    let route = "/__test/http/buckets";
    for duration in [0.01, 0.05, 1.0, 60.0, 60.001] {
      record_http_request("v2", "POST", route, 200, duration, None);
    }
    let text = render_prometheus();
    let labels = format!("version=\"v2\",method=\"POST\",route=\"{route}\",status=\"200\"");
    let bucket = |le: &str| {
      sample_value(
        &text,
        &format!("http_request_duration_seconds_bucket{{{labels},le=\"{le}\"}}"),
      )
    };
    // Buckets are cumulative at the exact upstream boundaries from
    // http-metrics.ts: [0.01, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60].
    assert_eq!(bucket("0.01"), 1.0);
    assert_eq!(bucket("0.05"), 2.0);
    assert_eq!(bucket("0.1"), 2.0);
    assert_eq!(bucket("1"), 3.0);
    assert_eq!(bucket("60"), 4.0);
    assert_eq!(bucket("+Inf"), 5.0);
    assert_eq!(
      sample_value(
        &text,
        &format!("http_request_duration_seconds_count{{{labels}}}")
      ),
      5.0
    );
    let sum = sample_value(
      &text,
      &format!("http_request_duration_seconds_sum{{{labels}}}"),
    );
    assert!((sum - 121.061).abs() < 1e-6, "sum was {sum}");

    // Error counter deltas: only 400+ responses, bounded code label.
    let error_labels = |status: u16, code: &str| {
      format!(
        "version=\"v2\",method=\"POST\",route=\"/__test/http/errors\",status=\"{status}\",code=\"{code}\""
      )
    };
    let bad_request_code = error_metric_code(false, Some("BAD_REQUEST"));
    let free_text_code = error_metric_code(false, Some("free text"));
    let timeout_code = error_metric_code(false, Some("SCRAPE_TIMEOUT"));
    let proxy_code = error_metric_code(true, None);
    let cases: [(u16, Option<&str>, &str); 5] = [
      (400, Some(bad_request_code.as_str()), "BAD_REQUEST"),
      (500, None, "none"),
      (500, Some(free_text_code.as_str()), "other"),
      (500, Some(timeout_code.as_str()), "SCRAPE_TIMEOUT"),
      (500, Some(proxy_code.as_str()), "SCRAPE_SITE_ERROR_PROXY"),
    ];
    let before_success = sample_value(
      &render_prometheus(),
      "http_request_errors_total{version=\"v2\",method=\"POST\",route=\"/__test/http/errors\",status=\"200\",code=\"none\"}",
    );
    record_http_request("v2", "POST", "/__test/http/errors", 200, 0.02, None);
    for (status, code, expected) in cases {
      let labels = error_labels(status, expected);
      let before = counter_value(&render_prometheus(), "http_request_errors_total", &labels);
      record_http_request("v2", "POST", "/__test/http/errors", status, 0.02, code);
      let after = counter_value(&render_prometheus(), "http_request_errors_total", &labels);
      assert_eq!(
        after - before,
        1.0,
        "delta for status {status} code {expected}"
      );
    }
    let after_success = sample_value(
      &render_prometheus(),
      "http_request_errors_total{version=\"v2\",method=\"POST\",route=\"/__test/http/errors\",status=\"200\",code=\"none\"}",
    );
    assert_eq!(after_success, before_success);
    let text = render_prometheus();
    assert!(text.contains(
      "http_request_duration_seconds_bucket{version=\"v2\",method=\"POST\",route=\"/__test/http/errors\",status=\"400\",le=\"0.05\"} 1"
    ));
    assert!(text.contains(
      "http_request_duration_seconds_bucket{version=\"v2\",method=\"POST\",route=\"/__test/http/errors\",status=\"400\",le=\"0.01\"} 0"
    ));
  }

  #[test]
  fn scrape_job_finished_labels_follow_job_metrics_ts() {
    let _test_guard = test_guard();
    let options = ScrapeOptions {
      location: Some(Location {
        country: Some("US".to_string()),
        languages: None,
      }),
      ..ScrapeOptions::default()
    };
    let delta = |label: &str, record: &dyn Fn()| {
      let labels = format!("country=\"us\",proxy=\"auto\",result=\"{label}\"");
      let before = counter_value(&render_prometheus(), "scrape_jobs_finished_total", &labels);
      record();
      let after = counter_value(&render_prometheus(), "scrape_jobs_finished_total", &labels);
      assert_eq!(after - before, 1.0, "delta for {label}");
    };
    delta("success", &|| record_scrape_job_finished(&options, None));
    delta("SCRAPE_JOB_CANCELLED", &|| {
      record_scrape_job_finished(&options, Some(&ScrapeFailure::JobCancelled))
    });

    let none_delta = |label: &str, record: &dyn Fn()| {
      let labels = format!("country=\"none\",proxy=\"auto\",result=\"{label}\"");
      let before = counter_value(&render_prometheus(), "scrape_jobs_finished_total", &labels);
      record();
      let after = counter_value(&render_prometheus(), "scrape_jobs_finished_total", &labels);
      assert_eq!(after - before, 1.0, "delta for {label}");
    };
    none_delta("SCRAPE_TIMEOUT", &|| {
      record_scrape_job_finished(
        &ScrapeOptions::default(),
        Some(&ScrapeFailure::Timeout { processing: None }),
      )
    });
    none_delta("other", &|| {
      record_scrape_job_finished(
        &ScrapeOptions::default(),
        Some(&ScrapeFailure::MapFailed {
          message: "nope".to_string(),
        }),
      )
    });
    none_delta("other", &|| {
      record_scrape_job_finished_other(&ScrapeOptions::default())
    });
  }

  #[test]
  fn unknown_countries_collapse_to_other() {
    let _test_guard = test_guard();
    let options = ScrapeOptions {
      location: Some(Location {
        country: Some("XX".to_string()),
        languages: None,
      }),
      ..ScrapeOptions::default()
    };
    let labels = "country=\"other\",proxy=\"auto\",result=\"success\"";
    let before = counter_value(&render_prometheus(), "scrape_jobs_finished_total", labels);
    record_scrape_job_finished(&options, None);
    let after = counter_value(&render_prometheus(), "scrape_jobs_finished_total", labels);
    assert_eq!(after - before, 1.0);
  }

  #[test]
  fn search_and_crawl_state_counters_render() {
    let _test_guard = test_guard();
    let provider = "searxng";
    let provider_delta = |outcome: &str, record: &dyn Fn()| {
      let labels = format!("provider=\"{provider}\",outcome=\"{outcome}\"");
      let before = counter_value(
        &render_prometheus(),
        "firecrawl_search_provider_total",
        &labels,
      );
      record();
      let after = counter_value(
        &render_prometheus(),
        "firecrawl_search_provider_total",
        &labels,
      );
      assert_eq!(after - before, 1.0, "delta for outcome {outcome}");
    };
    provider_delta("served", &|| {
      record_search_provider_call(provider, SearchOutcome::Served)
    });
    provider_delta("error", &|| {
      record_search_provider_call(provider, SearchOutcome::Error)
    });

    let site_delta = |site: &str, crawl_id: &str| {
      let labels = format!("site=\"{site}\"");
      let before = counter_value(
        &render_prometheus(),
        "firecrawl_crawl_state_missing_total",
        &labels,
      );
      record_crawl_state_missing(
        if site == "gate" {
          CrawlStateSite::Gate
        } else {
          CrawlStateSite::Finalizer
        },
        crawl_id,
      );
      let after = counter_value(
        &render_prometheus(),
        "firecrawl_crawl_state_missing_total",
        &labels,
      );
      assert_eq!(after - before, 1.0, "delta for site {site}");
    };
    site_delta("gate", "crawl-1");
    site_delta("finalizer", "crawl-2");

    let text = render_prometheus();
    assert!(text.contains(
      "# HELP firecrawl_search_provider_total Search provider calls by outcome: served (answered with results), empty (answered with no results), skipped (returned null, so the next provider was tried) or error (threw)"
    ));
    assert!(text.contains(
      "# HELP firecrawl_crawl_state_missing_total Times a live crawl or batch scrape job found no stored crawl document, by site: gate (concurrency admission) or finalizer (crawl completion)"
    ));
  }

  #[test]
  fn search_metric_supports_all_outcomes_and_provider_labels() {
    let _test_guard = test_guard();
    let provider = "__test_search_provider";
    for (outcome, expected) in [
      (SearchOutcome::Served, "served"),
      (SearchOutcome::Empty, "empty"),
      (SearchOutcome::Skipped, "skipped"),
      (SearchOutcome::Error, "error"),
    ] {
      let labels = format!("provider=\"{provider}\",outcome=\"{expected}\"");
      let before = counter_value(
        &render_prometheus(),
        "firecrawl_search_provider_total",
        &labels,
      );
      record_search_provider_call(provider, outcome);
      let after = counter_value(
        &render_prometheus(),
        "firecrawl_search_provider_total",
        &labels,
      );
      assert_eq!(after - before, 1.0, "delta for outcome {expected}");
    }
    let text = render_prometheus();
    assert!(text.contains(
      "firecrawl_search_provider_total{provider=\"__test_search_provider\",outcome=\"empty\"}"
    ));
    assert!(text.contains(
      "firecrawl_search_provider_total{provider=\"__test_search_provider\",outcome=\"skipped\"}"
    ));
  }

  #[test]
  fn crawl_state_missing_sites_delta() {
    let _test_guard = test_guard();
    for site in ["gate", "finalizer"] {
      let labels = format!("site=\"{site}\"");
      let before = counter_value(
        &render_prometheus(),
        "firecrawl_crawl_state_missing_total",
        &labels,
      );
      let enum_site = if site == "gate" {
        CrawlStateSite::Gate
      } else {
        CrawlStateSite::Finalizer
      };
      record_crawl_state_missing(enum_site, "crawl-delta");
      let after = counter_value(
        &render_prometheus(),
        "firecrawl_crawl_state_missing_total",
        &labels,
      );
      assert_eq!(after - before, 1.0, "delta for {site}");
    }
    let text = render_prometheus();
    assert!(text.contains("# TYPE firecrawl_crawl_state_missing_total counter"));
  }

  #[test]
  fn job_duration_renders_with_buckets() {
    let _test_guard = test_guard();
    let job_type = "__test_job_buckets";
    for duration in [0.1, 0.5, 1.0, 3600.0, 3600.001] {
      record_job_duration(job_type, "success", duration);
    }
    record_job_duration("__test_job_transitions", "failed", 90.0);
    let text = render_prometheus();
    let labels = format!("type=\"{job_type}\",status=\"success\"");
    let bucket = |le: &str| {
      sample_value(
        &text,
        &format!("job_duration_seconds_bucket{{{labels},le=\"{le}\"}}"),
      )
    };
    // Buckets are cumulative at the exact upstream boundaries from
    // job-metrics.ts: [0.1, 0.5, 1, 2.5, 5, 10, 30, 60, 120, 300, 600, 900,
    // 1800, 3600].
    assert_eq!(bucket("0.1"), 1.0);
    assert_eq!(bucket("0.5"), 2.0);
    assert_eq!(bucket("1"), 3.0);
    assert_eq!(bucket("10"), 3.0);
    assert_eq!(bucket("3600"), 4.0);
    assert_eq!(bucket("+Inf"), 5.0);
    assert_eq!(
      sample_value(&text, &format!("job_duration_seconds_count{{{labels}}}")),
      5.0
    );
    let sum = sample_value(&text, &format!("job_duration_seconds_sum{{{labels}}}"));
    assert!((sum - 7201.601).abs() < 1e-6, "sum was {sum}");
    assert!(text.contains(
      "job_duration_seconds_bucket{type=\"__test_job_transitions\",status=\"failed\",le=\"120\"} 1"
    ));
    assert!(text.contains(
      "job_duration_seconds_bucket{type=\"__test_job_transitions\",status=\"failed\",le=\"+Inf\"} 1"
    ));
  }

  #[test]
  fn job_transition_counts_use_status_labels() {
    let _test_guard = test_guard();
    let job_type = "__test_job_transitions_delta";
    let delta = |status: &str, record: &dyn Fn()| {
      let labels = format!("type=\"{job_type}\",status=\"{status}\"");
      let before = sample_value(
        &render_prometheus(),
        &format!("job_duration_seconds_count{{{labels}}}"),
      );
      record();
      let after = sample_value(
        &render_prometheus(),
        &format!("job_duration_seconds_count{{{labels}}}"),
      );
      assert_eq!(after - before, 1.0, "delta for status {status}");
    };
    delta("failed", &|| record_job_duration(job_type, "failed", 1.5));
    delta("failed", &|| record_job_duration(job_type, "failed", 2.5));
    delta("success", &|| record_job_duration(job_type, "success", 0.4));
    let text = render_prometheus();
    assert!(text.contains(&format!(
      "job_duration_seconds_count{{type=\"{job_type}\",status=\"failed\"}} 2"
    )));
    assert!(text.contains(&format!(
      "job_duration_seconds_count{{type=\"{job_type}\",status=\"success\"}} 1"
    )));
  }

  #[test]
  fn admin_collectors_are_appended_once() {
    let _test_guard = test_guard();
    let collector: AdminMetricsCollector = Arc::new(|| {
      "# HELP concurrency_limit_queue_job_count_total gauge\nconcurrency_limit_queue_job_count_total 0"
        .to_string()
    });
    register_admin_metrics_collector(Arc::clone(&collector));
    register_admin_metrics_collector(Arc::clone(&collector));

    let text = admin_metrics_text();
    assert!(text.contains("concurrency_limit_queue_job_count_total 0"));
    assert_eq!(
      get_admin_metrics_collectors()
        .iter()
        .filter(|existing| Arc::ptr_eq(existing, &collector))
        .count(),
      1,
      "collector dedup by identity"
    );
  }

  #[test]
  fn label_values_are_escaped() {
    let _test_guard = test_guard();
    record_http_request("v2", "GET", "/a\"b\\c", 200, 0.0, None);
    assert!(render_prometheus().contains("route=\"/a\\\"b\\\\c\""));
  }

  #[test]
  fn constant_time_eq_never_short_circuits() {
    assert!(constant_time_eq(b"abc", b"abc"));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(!constant_time_eq(b"abc", b"ab"));
  }
}
