//! The scrape error taxonomy, ported from `apps/api/src/lib/error.ts` and
//! `apps/api/src/scraper/scrapeURL/error.ts`.
//!
//! The original models errors as a `TransportableError` class hierarchy plus a
//! few plain-Error control signals (feature toggles, waterfall timing). Rust
//! models the same thing as one enum: transportable errors map 1:1 to
//! [`ErrorCode`] variants, control signals are the variants without a code.
//! Behavior flags (`ends_engine_loop`, `aborts_engine_race`, …) become plain
//! methods, mirroring the getter overrides of the original classes.

use std::fmt;

/// Every user-facing error code, ported verbatim from `lib/error.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
  ThirdPartyDataTermsRequired,
  ThirdPartyDataNotFound,
  ThirdPartyDataUnsupportedUrl,
  ThirdPartyDataUnsupportedOption,
  ThirdPartyDataNotEnabled,
  ThirdPartyDataEnrichmentNotEnabled,
  ScrapeCapacityExceeded,
  ScrapeUpstreamConnection,
  ScrapeTimeout,
  MapTimeout,
  UnknownError,
  ScrapeAllEnginesFailed,
  ScrapeSslError,
  ScrapeSiteError,
  ScrapeProxySelectionError,
  ScrapePdfPrefetchFailed,
  ScrapeDocumentPrefetchFailed,
  ScrapeJobCancelled,
  ScrapeRetryLimit,
  ScrapeZdrViolationError,
  ScrapeDnsResolutionError,
  ScrapePdfInsufficientTimeError,
  ScrapePdfAntibotError,
  ScrapePdfFetchProxyError,
  ScrapePdfOcrRequired,
  ScrapeDocumentAntibotError,
  ScrapeDocumentFetchProxyError,
  ScrapeUnsupportedFileError,
  ScrapeActionError,
  ScrapeRacedRedirectError,
  ScrapeNoCachedData,
  ScrapeLockdownCacheMiss,
  ScrapeSitemapError,
  ScrapeMarkdownNotAvailable,
  ScrapeActionsNotSupported,
  AgentIndexOnly,
  IndexDailyLimit,
  ToolDiscoveryUnavailable,
  ScrapePromptInjectionDetected,
  ScrapePaywalledContent,
  ScrapeJsonContentTooLarge,
  LlmNotConfigured,
  UsOnlyUnavailable,
  ZdrUnavailable,
  SearchModeUnavailable,
  ReservedCapacityUnavailable,
  ParseUnsupportedOptions,
  UnsupportedFileType,
  CrawlDenial,
  UnsupportedSite,
  MapFailed,
  BadRequestInvalidJson,
  BadRequest,
  CategoryRemoved,
  ConcurrencyQueueTimeout,
  SafeModeBlocked,
  ScrapeSiteRestrictionBlocked,
  UnsafeDomainBlocked,
  ThreadNotFound,
  ThreadBusy,
  ThreadExpired,
  ThreadsDisabled,
  ExchangeNotEnabled,
  AgentNotFound,
  AgentStatusUnavailable,
  ZdrThreadsUnsupported,
  ZdrExpired,
  ZdrNoSnapshots,
  ZdrNotEnabled,
  ZdrRetentionMisconfigured,
}

impl ErrorCode {
  /// The wire string, matching the original TypeScript constants exactly.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::ThirdPartyDataTermsRequired => "THIRD_PARTY_DATA_TERMS_REQUIRED",
      Self::ThirdPartyDataNotFound => "THIRD_PARTY_DATA_NOT_FOUND",
      Self::ThirdPartyDataUnsupportedUrl => "THIRD_PARTY_DATA_UNSUPPORTED_URL",
      Self::ThirdPartyDataUnsupportedOption => "THIRD_PARTY_DATA_UNSUPPORTED_OPTION",
      Self::ThirdPartyDataNotEnabled => "THIRD_PARTY_DATA_NOT_ENABLED",
      Self::ThirdPartyDataEnrichmentNotEnabled => "THIRD_PARTY_DATA_ENRICHMENT_NOT_ENABLED",
      Self::ScrapeCapacityExceeded => "SCRAPE_CAPACITY_EXCEEDED",
      Self::ScrapeUpstreamConnection => "SCRAPE_UPSTREAM_CONNECTION",
      Self::ScrapeTimeout => "SCRAPE_TIMEOUT",
      Self::MapTimeout => "MAP_TIMEOUT",
      Self::UnknownError => "UNKNOWN_ERROR",
      Self::ScrapeAllEnginesFailed => "SCRAPE_ALL_ENGINES_FAILED",
      Self::ScrapeSslError => "SCRAPE_SSL_ERROR",
      Self::ScrapeSiteError => "SCRAPE_SITE_ERROR",
      Self::ScrapeProxySelectionError => "SCRAPE_PROXY_SELECTION_ERROR",
      Self::ScrapePdfPrefetchFailed => "SCRAPE_PDF_PREFETCH_FAILED",
      Self::ScrapeDocumentPrefetchFailed => "SCRAPE_DOCUMENT_PREFETCH_FAILED",
      Self::ScrapeJobCancelled => "SCRAPE_JOB_CANCELLED",
      Self::ScrapeRetryLimit => "SCRAPE_RETRY_LIMIT",
      Self::ScrapeZdrViolationError => "SCRAPE_ZDR_VIOLATION_ERROR",
      Self::ScrapeDnsResolutionError => "SCRAPE_DNS_RESOLUTION_ERROR",
      Self::ScrapePdfInsufficientTimeError => "SCRAPE_PDF_INSUFFICIENT_TIME_ERROR",
      Self::ScrapePdfAntibotError => "SCRAPE_PDF_ANTIBOT_ERROR",
      Self::ScrapePdfFetchProxyError => "SCRAPE_PDF_FETCH_PROXY_ERROR",
      Self::ScrapePdfOcrRequired => "SCRAPE_PDF_OCR_REQUIRED",
      Self::ScrapeDocumentAntibotError => "SCRAPE_DOCUMENT_ANTIBOT_ERROR",
      Self::ScrapeDocumentFetchProxyError => "SCRAPE_DOCUMENT_FETCH_PROXY_ERROR",
      Self::ScrapeUnsupportedFileError => "SCRAPE_UNSUPPORTED_FILE_ERROR",
      Self::ScrapeActionError => "SCRAPE_ACTION_ERROR",
      Self::ScrapeRacedRedirectError => "SCRAPE_RACED_REDIRECT_ERROR",
      Self::ScrapeNoCachedData => "SCRAPE_NO_CACHED_DATA",
      Self::ScrapeLockdownCacheMiss => "SCRAPE_LOCKDOWN_CACHE_MISS",
      Self::ScrapeSitemapError => "SCRAPE_SITEMAP_ERROR",
      Self::ScrapeMarkdownNotAvailable => "SCRAPE_MARKDOWN_NOT_AVAILABLE",
      Self::ScrapeActionsNotSupported => "SCRAPE_ACTIONS_NOT_SUPPORTED",
      Self::AgentIndexOnly => "AGENT_INDEX_ONLY",
      Self::IndexDailyLimit => "INDEX_DAILY_LIMIT",
      Self::ToolDiscoveryUnavailable => "TOOL_DISCOVERY_UNAVAILABLE",
      Self::ScrapePromptInjectionDetected => "SCRAPE_PROMPT_INJECTION_DETECTED",
      Self::ScrapePaywalledContent => "SCRAPE_PAYWALLED_CONTENT",
      Self::ScrapeJsonContentTooLarge => "SCRAPE_JSON_CONTENT_TOO_LARGE",
      Self::LlmNotConfigured => "LLM_NOT_CONFIGURED",
      Self::UsOnlyUnavailable => "US_ONLY_UNAVAILABLE",
      Self::ZdrUnavailable => "ZDR_UNAVAILABLE",
      Self::SearchModeUnavailable => "SEARCH_MODE_UNAVAILABLE",
      Self::ReservedCapacityUnavailable => "RESERVED_CAPACITY_UNAVAILABLE",
      Self::ParseUnsupportedOptions => "PARSE_UNSUPPORTED_OPTIONS",
      Self::UnsupportedFileType => "UNSUPPORTED_FILE_TYPE",
      Self::CrawlDenial => "CRAWL_DENIAL",
      Self::UnsupportedSite => "UNSUPPORTED_SITE",
      Self::MapFailed => "MAP_FAILED",
      Self::BadRequestInvalidJson => "BAD_REQUEST_INVALID_JSON",
      Self::BadRequest => "BAD_REQUEST",
      Self::CategoryRemoved => "CATEGORY_REMOVED",
      Self::ConcurrencyQueueTimeout => "CONCURRENCY_QUEUE_TIMEOUT",
      Self::SafeModeBlocked => "SAFE_MODE_BLOCKED",
      Self::ScrapeSiteRestrictionBlocked => "SCRAPE_SITE_RESTRICTION_BLOCKED",
      Self::UnsafeDomainBlocked => "unsafe_domain_blocked",
      Self::ThreadNotFound => "thread_not_found",
      Self::ThreadBusy => "thread_busy",
      Self::ThreadExpired => "thread_expired",
      Self::ThreadsDisabled => "threads_disabled",
      Self::ExchangeNotEnabled => "exchange_not_enabled",
      Self::AgentNotFound => "agent_not_found",
      Self::AgentStatusUnavailable => "agent_status_unavailable",
      Self::ZdrThreadsUnsupported => "zdr_threads_unsupported",
      Self::ZdrExpired => "zdr_expired",
      Self::ZdrNoSnapshots => "zdr_no_snapshots",
      Self::ZdrNotEnabled => "zdr_not_enabled",
      Self::ZdrRetentionMisconfigured => "zdr_retention_misconfigured",
    }
  }

  /// Fault-domain classification, ported from `ERROR_CODE_FAULT_DOMAIN`.
  pub const fn fault_domain(self) -> FaultDomain {
    use ErrorCode::*;
    match self {
      ScrapeCapacityExceeded
      | ScrapeTimeout
      | MapTimeout
      | UnknownError
      | ScrapeProxySelectionError
      | ScrapeRetryLimit
      | ScrapeZdrViolationError
      | ScrapePdfFetchProxyError
      | ScrapeDocumentFetchProxyError
      | ScrapeRacedRedirectError
      | MapFailed
      | ConcurrencyQueueTimeout
      | ToolDiscoveryUnavailable
      | SearchModeUnavailable
      | ReservedCapacityUnavailable
      | AgentStatusUnavailable
      | ZdrRetentionMisconfigured => FaultDomain::Platform,
      ThirdPartyDataTermsRequired
      | ThirdPartyDataNotFound
      | ThirdPartyDataUnsupportedUrl
      | ThirdPartyDataUnsupportedOption
      | ThirdPartyDataNotEnabled
      | ThirdPartyDataEnrichmentNotEnabled
      | ScrapeJobCancelled
      | ScrapeActionError
      | ScrapeNoCachedData
      | ScrapeLockdownCacheMiss
      | ScrapeMarkdownNotAvailable
      | ScrapeActionsNotSupported
      | AgentIndexOnly
      | IndexDailyLimit
      | ScrapeJsonContentTooLarge
      | LlmNotConfigured
      | UsOnlyUnavailable
      | ZdrUnavailable
      | ParseUnsupportedOptions
      | UnsupportedFileType
      | BadRequestInvalidJson
      | BadRequest
      | CategoryRemoved
      | UnsafeDomainBlocked
      | ThreadNotFound
      | ThreadBusy
      | ThreadExpired
      | ThreadsDisabled
      | ExchangeNotEnabled
      | AgentNotFound
      | ZdrThreadsUnsupported
      | ZdrExpired
      | ZdrNoSnapshots
      | ZdrNotEnabled => FaultDomain::Client,
      ScrapeUpstreamConnection
      | ScrapeAllEnginesFailed
      | ScrapeSslError
      | ScrapeSiteError
      | ScrapePdfPrefetchFailed
      | ScrapeDocumentPrefetchFailed
      | ScrapeDnsResolutionError
      | ScrapePdfInsufficientTimeError
      | ScrapePdfAntibotError
      | ScrapePdfOcrRequired
      | ScrapeDocumentAntibotError
      | ScrapeUnsupportedFileError
      | ScrapeSitemapError
      | ScrapePromptInjectionDetected
      | ScrapePaywalledContent
      | CrawlDenial
      | UnsupportedSite
      | SafeModeBlocked
      | ScrapeSiteRestrictionBlocked => FaultDomain::TargetBlocked,
    }
  }
}

/// Where the responsibility for an error lies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultDomain {
  Platform,
  TargetBlocked,
  Client,
}

impl fmt::Display for ErrorCode {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

/// Structured details attached to a [`ScrapeFailure::Timeout`] when a
/// large-PDF job keeps processing server-side past the request's window.
/// Ported from `scrapeTimeoutProcessingDetailsSchema`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeoutProcessing {
  pub state: TimeoutProcessingState,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub document_pages: Option<u32>,
  pub job_status: JobProcessingStatus,
  pub estimated_remaining_seconds: u64,
  pub retry_after_seconds: u64,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub may_exceed_processing_window: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutProcessingState {
  ProcessingContinues,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobProcessingStatus {
  Queued,
  Running,
}

/// Why a scrape gave up retrying. Ported from `ScrapeRetryLimitReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrapeRetryLimitReason {
  Global,
  FeatureToggle,
  FeatureRemoval,
  PdfAntibot,
  DocumentAntibot,
  PdfFetchProxy,
  DocumentFetchProxy,
}

impl ScrapeRetryLimitReason {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Global => "global",
      Self::FeatureToggle => "feature_toggle",
      Self::FeatureRemoval => "feature_removal",
      Self::PdfAntibot => "pdf_antibot",
      Self::DocumentAntibot => "document_antibot",
      Self::PdfFetchProxy => "pdf_fetch_proxy",
      Self::DocumentFetchProxy => "document_fetch_proxy",
    }
  }

  pub fn from_wire(value: &str) -> Option<Self> {
    Some(match value {
      "global" => Self::Global,
      "feature_toggle" => Self::FeatureToggle,
      "feature_removal" => Self::FeatureRemoval,
      "pdf_antibot" => Self::PdfAntibot,
      "document_antibot" => Self::DocumentAntibot,
      "pdf_fetch_proxy" => Self::PdfFetchProxy,
      "document_fetch_proxy" => Self::DocumentFetchProxy,
      _ => return None,
    })
  }
}

/// Retry counters serialized with the retry-limit error across the queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScrapeRetryStats {
  pub total_attempts: u32,
  pub add_feature_attempts: u32,
  pub remove_feature_attempts: u32,
  pub pdf_antibot_attempts: u32,
  pub document_antibot_attempts: u32,
  pub pdf_fetch_proxy_attempts: u32,
  pub document_fetch_proxy_attempts: u32,
}

const SCRAPE_TIMEOUT_DEFAULT_MESSAGE: &str = "The scrape operation timed out before completing. This happens when a page takes too long to load, render, or process. Possible causes: (1) The website is slow or unresponsive, (2) The page has heavy JavaScript that takes time to execute, (3) The page is very large or has many resources to load, (4) Network latency is high. To fix this, try increasing the timeout parameter in your scrape request, or if using actions, ensure your selectors are correct and the page is ready before actions are executed.";

const CONCURRENCY_QUEUE_TIMEOUT_MESSAGE: &str = "The operation timed out while waiting for a concurrency slot to become available. This means that your requests are exhausting your concurrent browsers limit. Consider using batch endpoints which wait for concurrency slots to become available indefinitely, or consider upgrading your plan to incrase your concurrency limit at https://firecrawl.dev/pricing.";

const RACED_REDIRECT_MESSAGE: &str = "This URL was not scraped because another scrape job in this same crawl or batch scrape has already scraped this URL (usually due to a redirect). This is an expected error used to prevent duplicate scrapes of the same URL and ensure efficiency. No action is needed - the content is already captured by the other scrape job.";

const UNSUPPORTED_SITE_MESSAGE: &str = "This site is not supported on Firecrawl. Contact help@firecrawl.dev if you believe this is an error.";

const JOB_CANCELLED_MESSAGE: &str = "This scrape was not completed because the parent crawl or batch scrape was cancelled. This happens when you call the cancel endpoint on a crawl or batch scrape, or when the operation is stopped for another reason. Any URLs that were already scraped before cancellation are still available in the results.";

/// Every error the scrape pipeline can produce. Variants without an
/// [`ErrorCode`] are internal control signals used by the engine waterfall.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ScrapeFailure {
  #[error("Scraping capacity is temporarily exhausted. Retry after a short delay.")]
  CapacityExceeded,

  #[error("Could not complete the connection to the upstream page.")]
  UpstreamConnection,
  /// `ScrapeJobTimeoutError`.
  #[error("{SCRAPE_TIMEOUT_DEFAULT_MESSAGE}")]
  Timeout {
    processing: Option<TimeoutProcessing>,
  },

  /// `ConcurrencyQueueTimeoutError`.
  #[error("{CONCURRENCY_QUEUE_TIMEOUT_MESSAGE}")]
  ConcurrencyQueueTimeout,

  /// `UnknownError`: wraps an unexpected internal error.
  #[error(
    "An unexpected internal error occurred while processing your request. Error details: \"{inner}\". This is typically a temporary issue. Please try your request again. If the problem persists, contact support with your request ID and this error message for investigation."
  )]
  Unknown { inner: String },

  /// `MapTimeoutError`.
  #[error(
    "The map operation timed out before completing. This happens when discovering URLs on a large website takes too long. Try using a more specific starting URL, or increase the timeout parameter if available."
  )]
  MapTimeout,

  /// `MapFailedError`.
  #[error("{message}")]
  MapFailed { message: String },

  /// `RacedRedirectError`.
  #[error("{RACED_REDIRECT_MESSAGE}")]
  RacedRedirect,

  /// `SitemapError`. `cause` is the optional upstream `ErrorOptions.cause`
  /// value (arbitrary JSON: an error object, HTTP status code, or string).
  #[error("{message}")]
  Sitemap {
    message: String,
    cause: Option<serde_json::Value>,
  },

  /// `CrawlDenialError`.
  #[error("{reason}")]
  CrawlDenial {
    reason: String,
    robots_blocked_url: Option<String>,
  },

  /// `UnsupportedSiteError`.
  #[error("{UNSUPPORTED_SITE_MESSAGE}")]
  UnsupportedSite,

  #[error("{message}")]
  MarkdownNotAvailable { message: String },

  /// `ActionsNotSupportedError`.
  #[error("{message}")]
  ActionsNotSupported { message: String },

  /// `NoEnginesLeftError`.
  #[error(
    "All scraping engines failed to retrieve content from this URL. Engines tried: [{engines}]. This usually happens when: (1) The URL is invalid or the page doesn't exist (404), (2) The website is blocking automated access, (3) The website is down or unreachable, (4) The page requires authentication. Double check the URL is correct and accessible in a browser. Check your server logs for more detailed error information from each engine."
  )]
  NoEnginesLeft { engines: String },

  /// `SSLError`.
  #[error(
    "An SSL/TLS certificate error occurred while trying to establish a secure connection to this website. {hint}"
  )]
  Ssl {
    skip_tls_verification: bool,
    zero_data_retention: bool,
    hint: &'static str,
  },

  /// `SiteError`: the browser reported a load error code.
  #[error(
    "The URL failed to load in the browser with error code \"{error_code}\". {explanation} {follow_up}"
  )]
  Site {
    error_code: String,
    explanation: String,
    follow_up: &'static str,
  },

  /// `ProxySelectionError`.
  #[error(
    "The specified proxy location could not be selected for this scrape request. This happens when the requested geographic location or proxy type is not available or is incompatible with other options in your request. To fix this: (1) Try a different location value (e.g., 'US', 'GB', 'DE'), (2) Remove the location parameter to use the default, or (3) Check that your proxy settings are compatible with other scrape options you've specified."
  )]
  ProxySelection,

  /// `SiteRestrictionError`.
  #[error(
    "This site restricts automated access to the requested content. Safe Mode is enabled for your organization, so the site's restriction is returned instead of being worked around."
  )]
  SiteRestriction,

  /// `ActionError`.
  #[error("Action(s) failed to complete. Error code: {error_code}")]
  Action { error_code: String },

  /// `UnsupportedFileError`.
  #[error("{message}")]
  UnsupportedFile { reason: String, message: String },

  /// `PDFAntibotError`.
  #[error("PDF scrape was prevented by anti-bot")]
  PdfAntibot,

  /// `PDFFetchProxyError`.
  #[error(
    "Failed to fetch the PDF through the proxy. This is an internal Firecrawl error; please retry or contact support."
  )]
  PdfFetchProxy,

  /// `PDFInsufficientTimeError`.
  #[error(
    "The PDF has {page_count} pages, which requires more processing time than your current timeout allows. PDF processing time scales with page count - larger PDFs need longer timeouts. To successfully scrape this PDF, increase the timeout parameter in your scrape request to at least {min_timeout}ms ({min_timeout_seconds} seconds). For very large PDFs, consider using a timeout of {generous_seconds} seconds or more to account for network variability."
  )]
  PdfInsufficientTime {
    page_count: u32,
    min_timeout: u64,
    min_timeout_seconds: u32,
    generous_seconds: u32,
  },

  /// `DNSResolutionError`.
  #[error(
    "DNS resolution failed for hostname \"{hostname}\". This means the domain name could not be translated to an IP address. Possible causes: (1) The domain name is misspelled (check for typos), (2) The domain does not exist or has expired, (3) The DNS servers are temporarily unavailable, or (4) The domain was recently registered and DNS has not propagated yet. Please verify the URL is correct and the website exists."
  )]
  DnsResolution { hostname: String },

  /// `NoCachedDataError`.
  #[error(
    "No cached data is available for this URL that meets your specified age requirements. This error occurs when you use the minAge parameter to request only cached data, but Firecrawl has no cached version of this URL (or no version within the specified age range). To resolve this, either remove the minAge parameter to allow a fresh scrape, or try again later after the URL has been scraped and cached."
  )]
  NoCachedData,

  /// `LockdownMissError`.
  #[error(
    "No cached data is available for this request in lockdown mode. Lockdown mode only serves previously cached responses and never makes outbound requests. To resolve this, either disable lockdown mode to allow a fresh scrape, or try again after the URL has been scraped and cached."
  )]
  LockdownMiss,

  /// `ZDRViolationError`.
  #[error(
    "The feature \"{feature}\" is not available when using Zero Data Retention (ZDR) mode. ZDR mode ensures that no scraped content is stored on Firecrawl servers, but this limits certain features that require data storage (such as the index engine, certain proxy modes, or advanced processing). To use this feature, you need to disable ZDR mode. Contact support@firecrawl.com if you need help."
  )]
  ZdrViolation { feature: String },

  /// `PDFOCRRequiredError`.
  #[error(
    "This PDF is {pdf_kind} and requires OCR for text extraction, but the requested PDF mode is \"fast\" which only supports text-based PDFs. To process this PDF, use mode \"auto\" (which falls back to OCR automatically) or mode \"ocr\" (which forces OCR processing). Example: parsers: [{{ type: \"pdf\", mode: \"auto\" }}]"
  )]
  PdfOcrRequired { pdf_kind: String },

  /// `PDFPrefetchFailed`.
  #[error(
    "Failed to prefetch the PDF file because the website's anti-bot protection blocked the initial download attempt. This typically happens when the PDF is protected by a CAPTCHA, login wall, or aggressive bot detection. Firecrawl tried to bypass the protection but was unsuccessful. Contact help@firecrawl.dev if the issue persists."
  )]
  PdfPrefetchFailed,

  /// `DocumentAntibotError`.
  #[error("Document scrape was prevented by anti-bot")]
  DocumentAntibot,

  /// `DocumentFetchProxyError`.
  #[error(
    "Failed to fetch the document through the proxy. This is an internal Firecrawl error; please retry or contact support."
  )]
  DocumentFetchProxy,

  /// `DocumentPrefetchFailed`.
  #[error(
    "Failed to prefetch the document file because the website's anti-bot protection blocked the initial download attempt. This typically happens when the document (DOCX, XLSX, etc.) is protected by a CAPTCHA, login wall, or aggressive bot detection. Firecrawl tried to bypass the protection but was unsuccessful. Contact help@firecrawl.dev if the issue persists."
  )]
  DocumentPrefetchFailed,

  /// `AgentIndexOnlyError`.
  #[error(
    "This page is not available in Firecrawl's index. Your API key was provisioned by an agent and the account has not yet been confirmed by the account holder. Until the account is confirmed, only pages already in Firecrawl's index can be served. Please ask the account holder to check their email and confirm the account to unlock full scraping capabilities, or visit https://firecrawl.dev/signin to claim the account."
  )]
  AgentIndexOnly,

  /// `PromptInjectionDetectedError`.
  #[error(
    "The scraped page content appears to contain a prompt injection attempt, so the scrape was aborted for safety."
  )]
  PromptInjectionDetected { message: Option<String> },

  /// `PaywalledContentError`.
  #[error(
    "The page is marked as paywalled (schema.org isAccessibleForFree is false), so Safe Mode refused the scrape."
  )]
  PaywalledContent { message: Option<String> },

  /// `JsonExtractionContentTooLargeError`.
  #[error("The scraped page content is too large for JSON extraction, so extraction was aborted.")]
  JsonContentTooLarge { message: Option<String> },

  /// `ScrapeJobCancelledError` (from the queue) and `JobCancelledError`.
  #[error("{JOB_CANCELLED_MESSAGE}")]
  JobCancelled,

  /// `ScrapeRetryLimitError`.
  #[error("Scrape aborted after exceeding retry limit ({reason}).")]
  ScrapeRetryLimit {
    reason: ScrapeRetryLimitReason,
    stats: ScrapeRetryStats,
  },

  /// `BadRequestError`.
  #[error("{message}")]
  BadRequest { message: String },

  /// `ExchangeRefusedError`: a definitive third-party data refusal carrying
  /// one of the `THIRD_PARTY_DATA_*` codes.
  #[error("{message}")]
  ExchangeRefused { code: ErrorCode, message: String },

  /// `LlmNotConfiguredError`.
  #[error("{message}")]
  LlmNotConfigured { message: String },

  /// `UsOnlyUnavailableError`.
  #[error("{message}")]
  UsOnlyUnavailable { message: String },

  /// `SearchModeUnavailableError`.
  #[error("Search with this data retention mode is temporarily unavailable.")]
  SearchModeUnavailable { message: Option<String> },

  /// `ReservedCapacityUnavailableError`.
  #[error("PDF processing is unavailable for this team's configuration. Please retry later.")]
  ReservedCapacityUnavailable { message: Option<String> },

  // --- control signals (no error code) -------------------------------------
  /// `AddFeatureError`: the engine discovered features it needs enabled.
  #[error("New feature flags have been discovered: {}", feature_flags.join(", "))]
  AddFeature { feature_flags: Vec<String> },

  /// `RemoveFeatureError`: requested features are impossible; strip them.
  #[error("Incorrect feature flags have been discovered: {}", feature_flags.join(", "))]
  RemoveFeature { feature_flags: Vec<String> },

  /// `EngineSnipedError`: another racing engine won; abandon this one.
  #[error("Engine got sniped")]
  EngineSniped,

  /// `EngineUnsuccessfulError`: the engine declined the page.
  #[error("Engine {engine} was unsuccessful")]
  EngineUnsuccessful { engine: String },

  /// `WaterfallNextEngineSignal`: time to start the next engine.
  #[error("Waterfall next engine")]
  WaterfallNextEngine,
}

impl ScrapeFailure {
  /// The stable API error code, or `None` for internal control signals.
  pub fn code(&self) -> Option<ErrorCode> {
    use ScrapeFailure::*;
    Some(match self {
      CapacityExceeded => ErrorCode::ScrapeCapacityExceeded,
      UpstreamConnection => ErrorCode::ScrapeUpstreamConnection,
      Timeout { .. } => ErrorCode::ScrapeTimeout,
      ConcurrencyQueueTimeout => ErrorCode::ConcurrencyQueueTimeout,
      Unknown { .. } => ErrorCode::UnknownError,
      MapTimeout => ErrorCode::MapTimeout,
      MapFailed { .. } => ErrorCode::MapFailed,
      RacedRedirect => ErrorCode::ScrapeRacedRedirectError,
      Sitemap { .. } => ErrorCode::ScrapeSitemapError,
      CrawlDenial { .. } => ErrorCode::CrawlDenial,
      UnsupportedSite => ErrorCode::UnsupportedSite,
      MarkdownNotAvailable { .. } => ErrorCode::ScrapeMarkdownNotAvailable,
      ActionsNotSupported { .. } => ErrorCode::ScrapeActionsNotSupported,
      NoEnginesLeft { .. } => ErrorCode::ScrapeAllEnginesFailed,
      Ssl { .. } => ErrorCode::ScrapeSslError,
      Site { .. } => ErrorCode::ScrapeSiteError,
      ProxySelection => ErrorCode::ScrapeProxySelectionError,
      SiteRestriction => ErrorCode::ScrapeSiteRestrictionBlocked,
      Action { .. } => ErrorCode::ScrapeActionError,
      UnsupportedFile { .. } => ErrorCode::ScrapeUnsupportedFileError,
      PdfAntibot => ErrorCode::ScrapePdfAntibotError,
      PdfFetchProxy => ErrorCode::ScrapePdfFetchProxyError,
      PdfInsufficientTime { .. } => ErrorCode::ScrapePdfInsufficientTimeError,
      DnsResolution { .. } => ErrorCode::ScrapeDnsResolutionError,
      NoCachedData => ErrorCode::ScrapeNoCachedData,
      LockdownMiss => ErrorCode::ScrapeLockdownCacheMiss,
      ZdrViolation { .. } => ErrorCode::ScrapeZdrViolationError,
      PdfOcrRequired { .. } => ErrorCode::ScrapePdfOcrRequired,
      PdfPrefetchFailed => ErrorCode::ScrapePdfPrefetchFailed,
      DocumentAntibot => ErrorCode::ScrapeDocumentAntibotError,
      DocumentFetchProxy => ErrorCode::ScrapeDocumentFetchProxyError,
      DocumentPrefetchFailed => ErrorCode::ScrapeDocumentPrefetchFailed,
      AgentIndexOnly => ErrorCode::AgentIndexOnly,
      PromptInjectionDetected { .. } => ErrorCode::ScrapePromptInjectionDetected,
      PaywalledContent { .. } => ErrorCode::ScrapePaywalledContent,
      JsonContentTooLarge { .. } => ErrorCode::ScrapeJsonContentTooLarge,
      JobCancelled => ErrorCode::ScrapeJobCancelled,
      ScrapeRetryLimit { reason, .. } => {
        let _ = reason;
        ErrorCode::ScrapeRetryLimit
      }
      BadRequest { .. } => ErrorCode::BadRequest,
      ExchangeRefused { code, .. } => *code,
      LlmNotConfigured { .. } => ErrorCode::LlmNotConfigured,
      UsOnlyUnavailable { .. } => ErrorCode::UsOnlyUnavailable,
      SearchModeUnavailable { .. } => ErrorCode::SearchModeUnavailable,
      ReservedCapacityUnavailable { .. } => ErrorCode::ReservedCapacityUnavailable,
      AddFeature { .. }
      | RemoveFeature { .. }
      | EngineSniped
      | EngineUnsuccessful { .. }
      | WaterfallNextEngine => return None,
    })
  }

  /// Whether throwing this inside a scrape engine ends the waterfall loop and
  /// rethrows as-is. Ported from the `endsEngineLoop` getters.
  pub fn ends_engine_loop(&self) -> bool {
    use ScrapeFailure::*;
    matches!(
      self,
      UnsupportedSite
        | MarkdownNotAvailable { .. }
        | ActionsNotSupported { .. }
        | NoEnginesLeft { .. }
        | Ssl { .. }
        | Site { .. }
        | ProxySelection
        | SiteRestriction
        | Action { .. }
        | UnsupportedFile { .. }
        | PdfAntibot
        | PdfFetchProxy
        | PdfInsufficientTime { .. }
        | DnsResolution { .. }
        | NoCachedData
        | ZdrViolation { .. }
        | PdfOcrRequired { .. }
        | DocumentAntibot
        | DocumentFetchProxy
        | AgentIndexOnly
        | ExchangeRefused { .. }
        | UsOnlyUnavailable { .. }
        | SearchModeUnavailable { .. }
        | ReservedCapacityUnavailable { .. }
        | AddFeature { .. }
        | RemoveFeature { .. }
    )
  }

  /// Whether this aborts racing engines immediately. Ported from
  /// `abortsEngineRace`.
  pub fn aborts_engine_race(&self) -> bool {
    matches!(self, ScrapeFailure::UnsupportedSite)
  }

  /// Whether a crawl-level retry loop should stop instead of retrying.
  /// Ported from `stopsCrawlRetry`.
  pub fn stops_crawl_retry(&self) -> bool {
    matches!(self, ScrapeFailure::PaywalledContent { .. })
  }

  /// Whether JSON extraction must rethrow this instead of warning.
  /// Ported from `propagateFromExtraction`.
  pub fn propagates_from_extraction(&self) -> bool {
    matches!(
      self,
      ScrapeFailure::PaywalledContent { .. }
        | ScrapeFailure::LlmNotConfigured { .. }
        | ScrapeFailure::UsOnlyUnavailable { .. }
        | ScrapeFailure::SearchModeUnavailable { .. }
    )
  }

  /// The HTTP status for API responses carrying this error, if prescribed.
  pub fn http_status(&self) -> Option<u16> {
    use ScrapeFailure::*;
    match self {
      CapacityExceeded => Some(503),
      UpstreamConnection => Some(502),
      AgentIndexOnly => Some(403),
      NoCachedData | LockdownMiss => Some(404),
      SiteRestriction => None,
      PaywalledContent { .. } => Some(403),
      UnsupportedFile { reason, .. } => {
        (reason.starts_with("File exceeds size limit")).then_some(422)
      }
      BadRequest { .. } => Some(400),
      Sitemap { .. } => None,
      ExchangeRefused { code, .. } => Some(match code {
        ErrorCode::ThirdPartyDataNotFound => 404,
        ErrorCode::ThirdPartyDataUnsupportedUrl => 400,
        ErrorCode::ThirdPartyDataNotEnabled | ErrorCode::ThirdPartyDataEnrichmentNotEnabled => 403,
        _ => 400,
      }),
      LlmNotConfigured { .. } => Some(400),
      UsOnlyUnavailable { .. } => Some(403),
      SearchModeUnavailable { .. } => Some(503),
      ReservedCapacityUnavailable { .. } => Some(403),
      _ => None,
    }
  }

  /// `retryAfterSeconds` declared by the error class, when any.
  pub fn retry_after_seconds(&self) -> Option<u64> {
    match self {
      ScrapeFailure::SearchModeUnavailable { .. } => Some(60),
      _ => None,
    }
  }

  /// Extra top-level fields merged into the HTTP JSON error response.
  pub fn http_response_fields(&self) -> Option<serde_json::Value> {
    match self {
      ScrapeFailure::AgentIndexOnly => Some(serde_json::json!({
        "sponsor_status": "pending",
        "login_url": "https://firecrawl.dev/signin",
      })),
      _ => None,
    }
  }

  /// The user-facing message, preferring an explicit message where the
  /// original allowed one to be supplied.
  pub fn message(&self) -> String {
    match self {
      ScrapeFailure::PromptInjectionDetected { message } => {
        message.clone().unwrap_or_else(|| self.to_string())
      }
      ScrapeFailure::PaywalledContent { message } => {
        message.clone().unwrap_or_else(|| self.to_string())
      }
      ScrapeFailure::JsonContentTooLarge { message } => {
        message.clone().unwrap_or_else(|| self.to_string())
      }
      ScrapeFailure::SearchModeUnavailable { message } => {
        message.clone().unwrap_or_else(|| self.to_string())
      }
      ScrapeFailure::ReservedCapacityUnavailable { message } => {
        message.clone().unwrap_or_else(|| self.to_string())
      }
      _ => self.to_string(),
    }
  }
}

impl ScrapeFailure {
  /// `SSL` hint text, chosen exactly like the original constructor.
  pub fn ssl(skip_tls_verification: bool, zero_data_retention: bool) -> Self {
    let hint: &'static str = if zero_data_retention {
      "This usually happens when a website has an expired, self-signed, or misconfigured SSL certificate. TLS verification can't be bypassed for zero data retention requests, so `skipTlsVerification` has no effect."
    } else if skip_tls_verification {
      "You already have `skipTlsVerification: true` enabled, which means the website's TLS configuration is severely broken (not just an expired or self-signed certificate). Possible solutions: (1) Try the plain HTTP version of the URL (http:// instead of https://), (2) The website may be completely down, or (3) Contact the website administrator about their broken SSL configuration."
    } else {
      "This usually happens when a website has an expired, self-signed, or misconfigured SSL certificate. If you trust this website and are not submitting sensitive data, you can bypass this error by setting `skipTlsVerification: true` in your scrape request. Note: Only do this for trusted sites as it disables certificate validation."
    };
    Self::Ssl {
      skip_tls_verification,
      zero_data_retention,
      hint,
    }
  }

  /// `SiteError`, with the explanation table from the original.
  pub fn site(error_code: &str) -> Self {
    let explanation = match error_code {
      "ERR_TUNNEL_CONNECTION_FAILED" => {
        "Firecrawl encountered an internal proxy error while establishing the tunnel."
      }
      "ERR_TIMED_OUT" => "The connection timed out. The server is not responding or is too slow.",
      "ERR_BLOCKED_BY_CLIENT" => {
        "The request was blocked by the client, possibly due to an ad blocker or network policy."
      }
      "ERR_CONNECTION_CLOSED" => "The connection was closed unexpectedly by the server.",
      "ERR_HTTP2_PROTOCOL_ERROR" => {
        "An HTTP/2 protocol error occurred. The server may have misconfigured HTTP/2."
      }
      "ERR_EMPTY_RESPONSE" => "The server closed the connection without sending any response.",
      "ERR_PROXY_CONNECTION_FAILED" => {
        "Firecrawl encountered an internal proxy error while connecting to the proxy."
      }
      "ERR_CONNECTION_RESET" => {
        "The connection was reset by the peer. The server may have dropped the connection."
      }
      "ERR_TOO_MANY_REDIRECTS" => {
        "The page has too many redirects. The website may be misconfigured."
      }
      _ => "The website returned an error or could not be loaded properly.",
    };
    let proxy_codes = [
      "ERR_TUNNEL_CONNECTION_FAILED",
      "ERR_PROXY_CONNECTION_FAILED",
    ];
    let follow_up: &'static str = if proxy_codes.contains(&error_code) {
      "This is an internal Firecrawl proxy error. Please retry or contact support."
    } else {
      "Please verify the URL is correct and the website is accessible."
    };
    Self::Site {
      error_code: error_code.to_string(),
      explanation: explanation.to_string(),
      follow_up,
    }
  }

  /// `UnsupportedFileError`, with the message picked by the original.
  pub fn unsupported_file(reason: &str) -> Self {
    let message = if reason.starts_with("File exceeds size limit") {
      format!("The file at this URL is too large for Firecrawl to process: {reason}.")
    } else {
      format!(
        "The URL returned a file type that Firecrawl cannot process: {reason}. Firecrawl supports HTML web pages, PDFs, and common document formats. Raster images (PNG, JPEG, JPEG 2000, TIFF, GIF, BMP, WebP, AVIF) are OCR'd when the parsers option includes \"image\" (the default), where image parsing is available. Other binary files like videos, executables, archives, and other image formats are not supported. If you expected this URL to return a web page, the server may be misconfigured or returning the wrong content type."
      )
    };
    Self::UnsupportedFile {
      reason: reason.to_string(),
      message,
    }
  }

  /// `PDFInsufficientTimeError`, precomputing the second/minute roundings.
  pub fn pdf_insufficient_time(page_count: u32, min_timeout: u64) -> Self {
    let seconds = min_timeout.div_ceil(1000) as u32;
    Self::PdfInsufficientTime {
      page_count,
      min_timeout,
      min_timeout_seconds: seconds,
      generous_seconds: seconds.saturating_mul(3).div_ceil(2),
    }
  }

  /// `ScrapeRetryLimitError` with its reason rendered as in the original.
  pub fn retry_limit(reason: ScrapeRetryLimitReason, stats: ScrapeRetryStats) -> Self {
    Self::ScrapeRetryLimit { reason, stats }
  }
}

impl fmt::Display for ScrapeRetryLimitReason {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}
