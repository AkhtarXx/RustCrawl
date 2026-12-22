//! Serializable job payloads, ported from `ScrapeJobData`,
//! `JobCrawlerOptions`, `ScrapeJobSingleUrlsUnique`, `ScrapeJobKickoffUnique`
//! and `ScrapeJobKickoffSitemapUnique` in `apps/api/src/types.ts`, the
//! `InternalOptions` type in `apps/api/src/scraper/scrapeURL/index.ts`
//! (mirroring the self-host field set of the scrape crate's `InternalOptions`
//! plus the fields the worker reads off job data), and the
//! `webhookSchema` in `apps/api/src/services/webhook/schema.ts`.
//!
//! Wire names are kept identical to the original JSON payloads: `team_id`
//! and `crawl_id` stay snake_case, `scrapeOptions`/`internalOptions`/
//! `crawlerOptions` ride under their original camelCase keys, and the job
//! kind additionally travels as the BullMQ job *name* (see [`JobName`]).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use firecrawl_types::ScrapeOptions;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Which stage of the crawl pipeline a job belongs to. The original
/// discriminates jobs on the `mode` field of `ScrapeJobData`
/// (`"single_urls" | "kickoff" | "kickoff_sitemap"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobMode {
  /// Scrape one URL — the workhorse for single scrapes, crawl pages and
  /// batch members.
  SingleUrls,
  /// Crawl kickoff: scrape the origin URL, discover sitemaps/links, enqueue
  /// the child jobs.
  Kickoff,
  /// Parse a sitemap and enqueue `single_urls` jobs for its URLs.
  KickoffSitemap,
}

impl JobMode {
  /// The wire name, identical to the original's `mode` literals.
  pub const fn as_str(&self) -> &'static str {
    match self {
      Self::SingleUrls => "single_urls",
      Self::Kickoff => "kickoff",
      Self::KickoffSitemap => "kickoff_sitemap",
    }
  }
}

/// BullMQ job names, kept as the port's pinned contract specifies: the job
/// kind is carried by the BullMQ job name exactly like the original's
/// pre-nuq BullMQ producers did (`"scrape"`, `"crawl_kickoff"`,
/// `"sitemap"`, `"batch_scrape_kickoff"`, `"batch_scrape"`, `"crawl"`,
/// plus `"single_urls"` for crawl/batch member scrapes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobName {
  /// A standalone scrape of a single URL.
  Scrape,
  /// A crawl-internal job on the crawl queue (generic kind).
  Crawl,
  /// The kickoff job of a crawl.
  CrawlKickoff,
  /// A sitemap parse job.
  Sitemap,
  /// A crawl/batch member scrape of a single URL.
  SingleUrls,
  /// The kickoff job of a batch scrape.
  BatchScrapeKickoff,
  /// A batch scrape member scrape.
  BatchScrape,
}

impl JobName {
  /// The BullMQ job name string.
  pub const fn as_str(&self) -> &'static str {
    match self {
      Self::Scrape => "scrape",
      Self::Crawl => "crawl",
      Self::CrawlKickoff => "crawl_kickoff",
      Self::Sitemap => "sitemap",
      Self::SingleUrls => "single_urls",
      Self::BatchScrapeKickoff => "batch_scrape_kickoff",
      Self::BatchScrape => "batch_scrape",
    }
  }
}

impl fmt::Display for JobName {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

impl FromStr for JobName {
  type Err = String;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s {
      "scrape" => Ok(Self::Scrape),
      "crawl" => Ok(Self::Crawl),
      "crawl_kickoff" => Ok(Self::CrawlKickoff),
      "sitemap" => Ok(Self::Sitemap),
      "single_urls" => Ok(Self::SingleUrls),
      "batch_scrape_kickoff" => Ok(Self::BatchScrapeKickoff),
      "batch_scrape" => Ok(Self::BatchScrape),
      other => Err(format!("unknown job name: {other}")),
    }
  }
}

/// The payload stored as a BullMQ job's data. Ported from `ScrapeJobData` in
/// `apps/api/src/types.ts`: the three mode-specific variants are folded into
/// one struct whose mode-specific fields are optional
/// (`url` is empty and `sitemapUrl` is set for sitemap kickoffs, etc.).
///
/// Cloud-only fields (billing metadata, ACUC snapshots, monitoring,
/// `listenable`) do not ride self-host jobs and are not ported. The W3C
/// `traceContext` the original carries on the job's common fields lives in
/// [`ScrapeJobInternal::trace_context`] in this port.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrapeJobData {
  /// Job variant; the worker dispatches on it like the original's
  /// `processJobInternal`.
  pub mode: JobMode,
  /// The URL to scrape. Empty for `kickoff_sitemap` jobs, which carry
  /// [`ScrapeJobData::sitemap_url`] instead.
  #[serde(default)]
  pub url: String,
  /// Sitemap URL for `kickoff_sitemap` jobs (`ScrapeJobKickoffSitemapUnique`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sitemap_url: Option<String>,
  /// Scrape options; the original wire key is `scrapeOptions`.
  #[serde(rename = "scrapeOptions", default)]
  pub options: ScrapeOptions,
  /// Internal options; the original wire key is `internalOptions`.
  #[serde(rename = "internalOptions", default)]
  pub internal: ScrapeJobInternal,
  /// Owning team. The original wire key stays snake_case.
  #[serde(rename = "team_id", default)]
  pub team_id: String,
  /// Parent crawl/batch id; the original wire key stays snake_case.
  #[serde(rename = "crawl_id", default, skip_serializing_if = "Option::is_none")]
  pub crawl_id: Option<String>,
  /// Where the request came from (`"api"`, dashboard, etc.).
  #[serde(default = "default_origin")]
  pub origin: String,
  /// Queue priority for this job, when already decided by the caller.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub priority: Option<i32>,
  /// Crawler options for crawl kickoffs (the original passes the merged
  /// `finalCrawlerOptions`); `null` for batch members.
  #[serde(
    rename = "crawlerOptions",
    default,
    skip_serializing_if = "Option::is_none"
  )]
  pub crawler_options: Option<JobCrawlerOptions>,
  /// Webhook configuration for crawl/batch completion events.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub webhook: Option<WebhookConfig>,
  /// v1-style response shape (the v2 API sets `v1: true`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub v1: Option<bool>,
  /// Whether the URL came from a sitemap (batch members are `sitemapped:
  /// true`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sitemapped: Option<bool>,
  /// Whether this scrape job doubles as the crawl's origin-page scrape.
  #[serde(
    rename = "isCrawlSourceScrape",
    default,
    skip_serializing_if = "Option::is_none"
  )]
  pub is_crawl_source_scrape: Option<bool>,
  /// Zero data retention flag.
  #[serde(
    rename = "zeroDataRetention",
    default,
    skip_serializing_if = "Option::is_none"
  )]
  pub zero_data_retention: Option<bool>,
  /// Request id this job belongs to.
  #[serde(rename = "requestId", default, skip_serializing_if = "Option::is_none")]
  pub request_id: Option<String>,
  /// API key id that started the crawl (self-host: absent).
  #[serde(rename = "apiKeyId", default, skip_serializing_if = "Option::is_none")]
  pub api_key_id: Option<i64>,
  /// When the job's request started.
  #[serde(rename = "startTime", default, skip_serializing_if = "Option::is_none")]
  pub start_time: Option<i64>,
  /// The originating request context (`ctx` on the original's job payload),
  /// copied whole from the request that accepted the work. Read back with
  /// `job_context`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ctx: Option<Value>,
}

fn default_origin() -> String {
  "api".to_string()
}

impl Default for ScrapeJobData {
  fn default() -> Self {
    Self {
      mode: JobMode::SingleUrls,
      url: String::new(),
      sitemap_url: None,
      options: ScrapeOptions::default(),
      internal: ScrapeJobInternal::default(),
      team_id: String::new(),
      crawl_id: None,
      origin: default_origin(),
      priority: None,
      crawler_options: None,
      webhook: None,
      v1: None,
      sitemapped: None,
      is_crawl_source_scrape: None,
      zero_data_retention: None,
      request_id: None,
      api_key_id: None,
      start_time: None,
      ctx: None,
    }
  }
}

impl ScrapeJobData {
  /// The BullMQ job name carrying this job's kind, per the pinned contract.
  pub const fn job_name(&self) -> JobName {
    match self.mode {
      JobMode::Kickoff => JobName::CrawlKickoff,
      JobMode::KickoffSitemap => JobName::Sitemap,
      JobMode::SingleUrls => match self.crawl_id {
        Some(_) => JobName::BatchScrape,
        None => JobName::Scrape,
      },
    }
  }

  /// Whether this job belongs to a crawl or batch scrape, like the original's
  /// `isCrawlOrBatchScrape` helper in `services/queue-jobs.ts`.
  pub const fn is_crawl_or_batch(&self) -> bool {
    self.crawler_options.is_some() || self.crawl_id.is_some()
  }
}

/// Serializable mirror of the scrape crate's `InternalOptions`
/// (`firecrawl_scrape::internal::InternalOptions`), ported from the
/// `InternalOptions` type in `apps/api/src/scraper/scrapeURL/index.ts`.
/// Every field is optional-with-default so payloads written by older
/// revisions keep parsing; the original's non-serializable fields
/// (`externalAbort`, `uploadedFile`, `ctx`, ACUC snapshots) are not ported.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScrapeJobInternal {
  /// Owning team (`teamId`).
  pub team_id: String,
  /// Parent crawl id (`crawlId`).
  pub crawl_id: Option<String>,
  /// Request origin (`origin`).
  pub origin: Option<String>,
  /// Priority passed along to engines (`priority`).
  pub priority: Option<i32>,
  /// Restrict the engine waterfall to these engines (`forceEngine`; the
  /// original allows a single engine or an array — both deserialize here).
  #[serde(deserialize_with = "deserialize_string_or_vec")]
  pub force_engine: Vec<String>,
  /// Sitemap fetch strategy hint for sitemap scrapes (`sitemapFetch`).
  pub sitemap_fetch: Option<SitemapFetch>,
  /// Anti-bot solver flag, beta (`atsv`).
  pub atsv: bool,
  /// v0 crawl-only-urls flag (`v0CrawlOnlyUrls`).
  pub v0_crawl_only_urls: bool,
  /// v0 jsdom-disable flag (`v0DisableJsDom`).
  pub v0_disable_js_dom: bool,
  /// Passed along to engines (`disableSmartWaitCache`).
  pub disable_smart_wait_cache: bool,
  /// Whether the URL is excluded from `visited` bookkeeping while still being
  /// scraped (`urlInvisibleInCurrentCrawl`).
  pub url_invisible_in_current_crawl: bool,
  /// The URL as the caller sent it, before normalization
  /// (`unnormalizedSourceURL`).
  #[serde(rename = "unnormalizedSourceURL")]
  pub unnormalized_source_url: Option<String>,
  /// v1 compatibility: which field the response must carry
  /// (`v1OriginalFormat`).
  pub v1_original_format: Option<V1OriginalFormat>,
  /// Attributes LLM calls to the feature that asked for the scrape (the
  /// scrape crate's `llm_function_id`; the original carries this inside
  /// `llmTelemetry`).
  pub llm_function_id: Option<String>,
  /// Whether this scrape is part of a precrawl job (`isPreCrawl`).
  pub is_pre_crawl: bool,
  /// Whether this scrape originated from the parse endpoint (`isParse`).
  pub is_parse: bool,
  /// Zero data retention flag (`zeroDataRetention`).
  pub zero_data_retention: Option<bool>,
  /// Disables billing on the worker side (`bypassBilling`).
  pub bypass_billing: Option<bool>,
  /// W3C trace context of the request that enqueued this job
  /// (`traceContext`), so the worker continues the API's trace —
  /// `serializeTraceContext` in `apps/api/src/lib/otel-tracer.ts`. The
  /// original carries it on the job's common fields; the port keeps it with
  /// the other internal options.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub trace_context: Option<firecrawl_telemetry::SerializedTraceContext>,
}

/// Which v1 field the response must carry. Ported from the
/// `v1OriginalFormat` union in `apps/api/src/scraper/scrapeURL/index.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum V1OriginalFormat {
  Extract,
  Json,
}

/// Sitemap fetch strategy hint, ported from the `sitemapFetch` union in
/// `apps/api/src/scraper/scrapeURL/index.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SitemapFetch {
  /// Plain HTTP fetch.
  Direct,
  /// Lightweight HTTP clients.
  Http,
  /// Allow browser fallback.
  Full,
}

/// Deserializes a value that the original writes as either a bare string or
/// an array of strings (e.g. `forceEngine?: Engine | Array<Engine>`).
fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
  D: serde::Deserializer<'de>,
{
  #[derive(Deserialize)]
  #[serde(untagged)]
  enum StringOrVec {
    One(String),
    Many(Vec<String>),
  }
  Ok(match StringOrVec::deserialize(deserializer)? {
    StringOrVec::One(value) => vec![value],
    StringOrVec::Many(values) => values,
  })
}

/// Sitemap handling mode, ported from the `sitemap` enum of
/// `crawlerOptions` in `apps/api/src/controllers/v2/types.ts`
/// (`"skip" | "include" | "only"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SitemapMode {
  Skip,
  Include,
  Only,
}

/// Crawl delay as stored on crawler options: the original accepts a number or
/// a numeric string (`crawlerDelaySchema` in
/// `apps/api/src/services/queue-jobs.ts`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CrawlDelay {
  /// Delay in seconds as a JSON number.
  Number(f64),
  /// Delay in seconds as a numeric string (legacy payloads).
  Text(String),
}

impl CrawlDelay {
  /// The delay in seconds, if finite. Port of `getCrawlerDelay` in
  /// `apps/api/src/services/queue-jobs.ts`: numbers must be finite, strings
  /// are trimmed and parsed, anything else is `None`.
  pub fn as_seconds(&self) -> Option<f64> {
    match self {
      Self::Number(value) if value.is_finite() => Some(*value),
      Self::Text(raw) => {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
          return None;
        }
        trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
      }
      _ => None,
    }
  }
}

/// Crawler options that ride job payloads and stored crawls. Ported from
/// `JobCrawlerOptions` in `apps/api/src/types.ts` (=
/// `Partial<CrawlerOptions>` plus `allowBackwardCrawling`,
/// `currentDiscoveryDepth` and `urlInvisibleInCurrentCrawl`) united with the
/// v0-era extras of `StoredCrawlerOptions` in
/// `apps/api/src/lib/crawl-redis.ts` (`includes`/`excludes`,
/// `maxCrawledLinks`, `maxDepth`, `generateImgAltText`,
/// `allowExternalContentLinks`, `sitemapOnly`, `ignoreSitemap`, `timeout`,
/// `useMock`). All fields are optional, mirroring `Partial<>`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JobCrawlerOptions {
  /// v2 `includePaths`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub include_paths: Option<Vec<String>>,
  /// v2 `excludePaths`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub exclude_paths: Option<Vec<String>>,
  /// v0 `includes` (stored crawls written by `toV0CrawlerOptions`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub includes: Option<Vec<String>>,
  /// v0 `excludes`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub excludes: Option<Vec<String>>,
  /// Page budget of the crawl (`limit`, default 10 000 when absent).
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "firecrawl_types::jsnum::option_u32"
  )]
  pub limit: Option<u32>,
  /// v0 `maxCrawledLinks`.
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "firecrawl_types::jsnum::option_u32"
  )]
  pub max_crawled_links: Option<u32>,
  /// v0 `maxDepth` (the v2 API pins 9999 via `toV0CrawlerOptions`).
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "firecrawl_types::jsnum::option_u32"
  )]
  pub max_depth: Option<u32>,
  /// v0 `generateImgAltText`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub generate_img_alt_text: Option<bool>,
  /// Crawl the whole domain, ignoring link direction (`crawlEntireDomain`;
  /// stored as `allowBackwardCrawling`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub crawl_entire_domain: Option<bool>,
  /// Stored form of [`JobCrawlerOptions::crawl_entire_domain`].
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub allow_backward_crawling: Option<bool>,
  /// Follow links to external content (`allowExternalLinks`; stored as
  /// `allowExternalContentLinks`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub allow_external_links: Option<bool>,
  /// Stored form of [`JobCrawlerOptions::allow_external_links`].
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub allow_external_content_links: Option<bool>,
  /// Crawl subdomains of the origin host.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub allow_subdomains: Option<bool>,
  /// Ignore robots.txt rules.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ignore_robots_txt: Option<bool>,
  /// Custom robots.txt user agent.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub robots_user_agent: Option<String>,
  /// Skip sitemap discovery (`ignoreSitemap`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ignore_sitemap: Option<bool>,
  /// Discover only through the sitemap (`sitemapOnly`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sitemap_only: Option<bool>,
  /// v2 sitemap mode (`"skip" | "include" | "only"`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sitemap: Option<SitemapMode>,
  /// Collapse `www.`/`http(s)`/`index.html` spelling variants of a URL into
  /// one visited entry.
  #[serde(
    rename = "deduplicateSimilarURLs",
    default,
    skip_serializing_if = "Option::is_none"
  )]
  pub deduplicate_similar_urls: Option<bool>,
  /// Strip query parameters before the visited-set check.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ignore_query_parameters: Option<bool>,
  /// Match `include`/`exclude` patterns against the full URL.
  #[serde(
    rename = "regexOnFullURL",
    default,
    skip_serializing_if = "Option::is_none"
  )]
  pub regex_on_full_url: Option<bool>,
  /// Depth limit for the discovery tree (`maxDiscoveryDepth`).
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "firecrawl_types::jsnum::option_u32"
  )]
  pub max_discovery_depth: Option<u32>,
  /// Current depth of the discovery tree (`currentDiscoveryDepth`).
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "firecrawl_types::jsnum::option_u32"
  )]
  pub current_discovery_depth: Option<u32>,
  /// Scrape the URL but keep it out of `visited` bookkeeping
  /// (`urlInvisibleInCurrentCrawl`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub url_invisible_in_current_crawl: Option<bool>,
  /// Crawl pacing, in seconds.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub delay: Option<CrawlDelay>,
  /// Per-request timeout override.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub timeout: Option<u64>,
  /// Mock engine selector.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub use_mock: Option<String>,
}

impl JobCrawlerOptions {
  /// The include patterns, preferring the v0 `includes` key like the
  /// original's `toV2CrawlerOptions` (`includePaths: x.includes ?? []`).
  pub fn include_patterns(&self) -> Vec<String> {
    self
      .includes
      .clone()
      .or_else(|| self.include_paths.clone())
      .unwrap_or_default()
  }

  /// The exclude patterns, preferring the v0 `excludes` key.
  pub fn exclude_patterns(&self) -> Vec<String> {
    self
      .excludes
      .clone()
      .or_else(|| self.exclude_paths.clone())
      .unwrap_or_default()
  }

  /// The effective sitemap mode, ported from `toV2CrawlerOptions`:
  /// `sitemapOnly ? "only" : ignoreSitemap ? "skip" : "include"`. When the
  /// v2 `sitemap` enum is already present (job payloads from the crawl
  /// controller), it wins.
  pub fn sitemap_mode(&self) -> SitemapMode {
    if let Some(mode) = self.sitemap {
      return mode;
    }
    if self.sitemap_only.unwrap_or(false) {
      return SitemapMode::Only;
    }
    if self.ignore_sitemap.unwrap_or(false) {
      return SitemapMode::Skip;
    }
    SitemapMode::Include
  }

  /// The crawl delay in seconds, porting `getCrawlerDelay` (see
  /// [`CrawlDelay::as_seconds`]).
  pub fn delay_seconds(&self) -> Option<f64> {
    self.delay.as_ref().and_then(CrawlDelay::as_seconds)
  }
}

/// Webhook delivery event, ported from the `events` enum of
/// `webhookSchema` in `apps/api/src/services/webhook/schema.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookEvent {
  Completed,
  Failed,
  Page,
  Started,
}

/// All webhook events, in the schema's default order
/// (`events: z.array(z.enum(events)).prefault([...events])`).
const ALL_WEBHOOK_EVENTS: [WebhookEvent; 4] = [
  WebhookEvent::Completed,
  WebhookEvent::Failed,
  WebhookEvent::Page,
  WebhookEvent::Started,
];

/// Webhook configuration, ported from `webhookSchema` in
/// `apps/api/src/services/webhook/schema.ts`. Like the original's
/// `z.preprocess`, a bare URL string deserializes into a config with
/// default headers/metadata and all events.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookConfig {
  /// Target URL.
  pub url: String,
  /// Headers to send with every delivery.
  #[serde(default)]
  pub headers: BTreeMap<String, String>,
  /// Arbitrary metadata attached to deliveries.
  #[serde(default)]
  pub metadata: BTreeMap<String, String>,
  /// Events that trigger a delivery; defaults to all of them.
  #[serde(default = "default_webhook_events")]
  pub events: Vec<WebhookEvent>,
}

fn default_webhook_events() -> Vec<WebhookEvent> {
  ALL_WEBHOOK_EVENTS.to_vec()
}

impl<'de> Deserialize<'de> for WebhookConfig {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: serde::Deserializer<'de>,
  {
    // Port of the schema's z.preprocess: a plain string becomes { url }.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
      Url(String),
      Config(WebhookFields),
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct WebhookFields {
      url: String,
      #[serde(default)]
      headers: BTreeMap<String, String>,
      #[serde(default)]
      metadata: BTreeMap<String, String>,
      #[serde(default = "default_webhook_events")]
      events: Vec<WebhookEvent>,
    }

    match Raw::deserialize(deserializer)? {
      Raw::Url(url) => Ok(Self {
        url,
        headers: BTreeMap::new(),
        metadata: BTreeMap::new(),
        events: default_webhook_events(),
      }),
      Raw::Config(WebhookFields {
        url,
        headers,
        metadata,
        events,
      }) => Ok(Self {
        url,
        headers,
        metadata,
        events,
      }),
    }
  }
}

impl WebhookConfig {
  /// The header blacklist refinement of `webhookSchema`:
  /// `x-firecrawl-signature` is reserved for the HMAC signature.
  pub fn validate(&self) -> Result<(), String> {
    if self
      .headers
      .keys()
      .any(|key| key.eq_ignore_ascii_case("x-firecrawl-signature"))
    {
      return Err("The following headers are not allowed: x-firecrawl-signature".to_string());
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn job_data_round_trips_original_wire_names() {
    // Payload shaped like the original's batch member job
    // (controllers/v2/batch-scrape.ts).
    let raw = r#"{
      "mode": "single_urls",
      "url": "https://firecrawl.dev",
      "team_id": "team-1",
      "crawl_id": "crawl-1",
      "origin": "api",
      "scrapeOptions": { "formats": ["markdown"] },
      "internalOptions": { "teamId": "team-1", "disableSmartWaitCache": true },
      "crawlerOptions": null,
      "sitemapped": true,
      "v1": true,
      "zeroDataRetention": false
    }"#;
    let data: ScrapeJobData = serde_json::from_str(raw).expect("parse job data");
    assert_eq!(data.mode, JobMode::SingleUrls);
    assert_eq!(data.team_id, "team-1");
    assert_eq!(data.crawl_id.as_deref(), Some("crawl-1"));
    assert_eq!(data.internal.team_id, "team-1");
    assert!(data.internal.disable_smart_wait_cache);
    assert_eq!(data.sitemapped, Some(true));
    assert!(data.crawler_options.is_none());

    let serialized = serde_json::to_value(&data).expect("serialize job data");
    let object = serialized.as_object().expect("object");
    assert!(object.contains_key("scrapeOptions"));
    assert!(object.contains_key("internalOptions"));
    assert!(object.contains_key("team_id"));
    assert!(object.contains_key("crawl_id"));
    assert_eq!(object.get("origin").and_then(|v| v.as_str()), Some("api"));
  }

  #[test]
  fn job_data_mode_wire_names_stay_snake_case() {
    for (mode, wire) in [
      (JobMode::SingleUrls, "single_urls"),
      (JobMode::Kickoff, "kickoff"),
      (JobMode::KickoffSitemap, "kickoff_sitemap"),
    ] {
      assert_eq!(mode.as_str(), wire);
      assert_eq!(
        serde_json::to_string(&mode).expect("serialize mode"),
        format!("\"{wire}\"")
      );
    }
  }

  #[test]
  fn job_name_maps_modes_like_the_original() {
    let scrape = ScrapeJobData {
      mode: JobMode::SingleUrls,
      url: "https://firecrawl.dev".to_string(),
      team_id: "team-1".to_string(),
      ..ScrapeJobData::default()
    };
    assert_eq!(scrape.job_name(), JobName::Scrape);
    assert!(!scrape.is_crawl_or_batch());

    let mut member = scrape.clone();
    member.crawl_id = Some("crawl-1".to_string());
    assert_eq!(member.job_name(), JobName::BatchScrape);
    assert!(member.is_crawl_or_batch());

    let kickoff = ScrapeJobData {
      mode: JobMode::Kickoff,
      crawl_id: Some("crawl-1".to_string()),
      ..ScrapeJobData::default()
    };
    assert_eq!(kickoff.job_name(), JobName::CrawlKickoff);

    let sitemap = ScrapeJobData {
      mode: JobMode::KickoffSitemap,
      sitemap_url: Some("https://firecrawl.dev/sitemap.xml".to_string()),
      ..ScrapeJobData::default()
    };
    assert_eq!(sitemap.job_name(), JobName::Sitemap);
  }

  #[test]
  fn job_names_round_trip_through_strings() {
    for name in [
      JobName::Scrape,
      JobName::Crawl,
      JobName::CrawlKickoff,
      JobName::Sitemap,
      JobName::SingleUrls,
      JobName::BatchScrapeKickoff,
      JobName::BatchScrape,
    ] {
      assert_eq!(JobName::from_str(name.as_str()), Ok(name));
      assert_eq!(name.as_str().parse::<JobName>(), Ok(name));
    }
    assert!("nope".parse::<JobName>().is_err());
  }

  #[test]
  fn internal_options_parse_original_spellings() {
    let raw = r#"{
      "teamId": "team-1",
      "crawlId": "crawl-1",
      "priority": 10,
      "forceEngine": "fetch",
      "sitemapFetch": "direct",
      "atsv": true,
      "v0CrawlOnlyUrls": true,
      "urlInvisibleInCurrentCrawl": true,
      "unnormalizedSourceURL": "https://firecrawl.dev",
      "v1OriginalFormat": "extract",
      "llmFunctionId": "fn-1",
      "isPreCrawl": true,
      "isParse": false,
      "zeroDataRetention": false
    }"#;
    let internal: ScrapeJobInternal = serde_json::from_str(raw).expect("parse internal options");
    assert_eq!(internal.team_id, "team-1");
    assert_eq!(internal.crawl_id.as_deref(), Some("crawl-1"));
    assert_eq!(internal.force_engine, vec!["fetch".to_string()]);
    assert_eq!(internal.sitemap_fetch, Some(SitemapFetch::Direct));
    assert!(internal.atsv);
    assert!(internal.v0_crawl_only_urls);
    assert!(internal.url_invisible_in_current_crawl);
    assert_eq!(
      internal.unnormalized_source_url.as_deref(),
      Some("https://firecrawl.dev")
    );
    assert_eq!(internal.v1_original_format, Some(V1OriginalFormat::Extract));
    assert_eq!(internal.llm_function_id.as_deref(), Some("fn-1"));
    assert!(internal.is_pre_crawl);
    assert!(!internal.is_parse);
  }

  #[test]
  fn force_engine_accepts_string_and_array_forms() {
    #[derive(Deserialize)]
    struct Holder {
      #[serde(deserialize_with = "deserialize_string_or_vec")]
      force_engine: Vec<String>,
    }
    let single: Holder =
      serde_json::from_str(r#"{"force_engine": "playwright"}"#).expect("parse single");
    assert_eq!(single.force_engine, vec!["playwright".to_string()]);
    let many: Holder =
      serde_json::from_str(r#"{"force_engine": ["fetch", "playwright"]}"#).expect("parse array");
    assert_eq!(many.force_engine.len(), 2);
  }

  #[test]
  fn internal_options_carry_the_serialized_trace_context() {
    // The worker's trace-continuation payload: `traceContext` rides the
    // internal options in camelCase like the original's wire field.
    let raw = r#"{
      "teamId": "team-1",
      "traceContext": {
        "traceparent": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        "tracestate": "vendor=value",
        "baggage": "k=v"
      }
    }"#;
    let internal: ScrapeJobInternal = serde_json::from_str(raw).expect("parse internal options");
    let context = internal.trace_context.clone().unwrap_or_default();
    assert_eq!(
      context.traceparent.as_deref(),
      Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
    );
    assert_eq!(context.tracestate.as_deref(), Some("vendor=value"));
    assert_eq!(context.baggage.as_deref(), Some("k=v"));

    let serialized = serde_json::to_value(&internal).expect("serialize internal options");
    let object = serialized.as_object().expect("object");
    let context = object
      .get("traceContext")
      .and_then(|value| value.get("traceparent"))
      .and_then(|value| value.as_str());
    assert_eq!(
      context,
      Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
    );

    // Old payloads without a trace context keep parsing (default), and the
    // field is omitted rather than written as null.
    let internal: ScrapeJobInternal =
      serde_json::from_str(r#"{"teamId": "team-1"}"#).expect("parse legacy");
    assert!(internal.trace_context.is_none());
    let serialized = serde_json::to_value(&internal).expect("serialize legacy");
    assert!(serialized.get("traceContext").is_none());
  }

  #[test]
  fn crawler_options_keep_original_key_spellings() {
    let raw = r#"{
      "includes": ["/blog"],
      "excludes": ["/admin"],
      "limit": 50,
      "allowBackwardCrawling": true,
      "allowExternalContentLinks": true,
      "allowSubdomains": true,
      "ignoreRobotsTxt": true,
      "ignoreSitemap": true,
      "deduplicateSimilarURLs": true,
      "ignoreQueryParameters": true,
      "regexOnFullURL": true,
      "maxDiscoveryDepth": 3,
      "currentDiscoveryDepth": 1,
      "urlInvisibleInCurrentCrawl": false,
      "delay": 5,
      "timeout": 30000
    }"#;
    let options: JobCrawlerOptions = serde_json::from_str(raw).expect("parse crawler options");
    assert_eq!(options.include_patterns(), vec!["/blog".to_string()]);
    assert_eq!(options.exclude_patterns(), vec!["/admin".to_string()]);
    assert_eq!(options.limit, Some(50));
    assert!(options.allow_backward_crawling.unwrap_or(false));
    assert!(options.ignore_sitemap.unwrap_or(false));
    assert!(options.deduplicate_similar_urls.unwrap_or(false));
    assert!(options.regex_on_full_url.unwrap_or(false));
    assert_eq!(options.sitemap_mode(), SitemapMode::Skip);
    assert_eq!(options.delay_seconds(), Some(5.0));
    assert_eq!(options.timeout, Some(30_000));

    let serialized = serde_json::to_value(&options).expect("serialize crawler options");
    let object = serialized.as_object().expect("object");
    assert!(object.contains_key("deduplicateSimilarURLs"));
    assert!(object.contains_key("regexOnFullURL"));
    assert!(object.contains_key("urlInvisibleInCurrentCrawl"));
  }

  #[test]
  fn v2_crawler_option_names_parse_too() {
    let raw = r#"{
      "includePaths": ["/blog"],
      "excludePaths": [],
      "sitemap": "only",
      "crawlEntireDomain": true,
      "allowExternalLinks": true,
      "deduplicateSimilarURLs": false
    }"#;
    let options: JobCrawlerOptions = serde_json::from_str(raw).expect("parse crawler options");
    assert_eq!(options.include_patterns(), vec!["/blog".to_string()]);
    assert_eq!(options.exclude_patterns(), Vec::<String>::new());
    assert_eq!(options.sitemap_mode(), SitemapMode::Only);
    assert!(options.crawl_entire_domain.unwrap_or(false));
    assert!(options.allow_external_links.unwrap_or(false));
  }

  #[test]
  fn crawl_delay_accepts_numbers_and_numeric_strings() {
    let number: CrawlDelay = serde_json::from_str("2.5").expect("parse number");
    assert_eq!(number.as_seconds(), Some(2.5));
    let text: CrawlDelay = serde_json::from_str("\" 30 \"").expect("parse text");
    assert_eq!(text.as_seconds(), Some(30.0));
    let junk: CrawlDelay = serde_json::from_str("\"soon\"").expect("parse junk text");
    assert_eq!(junk.as_seconds(), None);
  }

  #[test]
  fn webhook_accepts_bare_url_and_object_forms() {
    let bare: WebhookConfig =
      serde_json::from_str("\"https://example.com/hook\"").expect("parse bare url");
    assert_eq!(bare.url, "https://example.com/hook");
    assert_eq!(bare.events.len(), 4);
    assert!(bare.headers.is_empty());

    let full: WebhookConfig = serde_json::from_str(
      r#"{
        "url": "https://example.com/hook",
        "headers": {"X-Firecrawl-Signature": "nope"},
        "metadata": {"jobId": "crawl-1"},
        "events": ["completed", "page"]
      }"#,
    )
    .expect("parse full webhook");
    assert_eq!(full.events.len(), 2);
    assert_eq!(
      full.metadata.get("jobId").map(String::as_str),
      Some("crawl-1")
    );
    assert!(full.validate().is_err());

    assert!(bare.validate().is_ok());
  }
}
