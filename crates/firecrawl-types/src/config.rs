//! Environment configuration, ported from `apps/api/src/config.ts`.
//!
//! Parsing mirrors zod's `coerce.number().default()`: a missing or malformed
//! value falls back to the default instead of failing startup. Empty strings
//! count as unset (Docker Compose passes those through).

use std::env;
use std::str::FromStr;

use tracing::warn;

fn raw(key: &str) -> Option<String> {
  match env::var(key) {
    Ok(value) => {
      let trimmed = value.trim();
      (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
    Err(_) => None,
  }
}

fn str_or(key: &str, default: &str) -> String {
  raw(key).unwrap_or_else(|| default.to_string())
}

fn opt_str(key: &str) -> Option<String> {
  raw(key)
}

fn num_or<T: FromStr + Copy>(key: &str, default: T) -> T {
  match raw(key) {
    Some(value) => value.parse().unwrap_or(default),
    None => default,
  }
}

/// `z.stringbool()`: true for "true"/"1", false for "false"/"0", None on
/// anything a missing value would parse as.
fn opt_bool(key: &str) -> Option<bool> {
  match raw(key).as_deref().map(str::to_ascii_lowercase) {
    Some(value) => match value.as_str() {
      "true" | "1" | "yes" => Some(true),
      "false" | "0" | "no" => Some(false),
      other => {
        warn!(key, value = other, "invalid boolean environment variable");
        None
      }
    },
    None => None,
  }
}

fn comma_list(key: &str) -> Vec<String> {
  match raw(key) {
    Some(value) => value
      .split(',')
      .map(str::trim)
      .filter(|part| !part.is_empty())
      .map(str::to_string)
      .collect(),
    None => Vec::new(),
  }
}

/// Process configuration. Loaded once at startup with [`Config::from_env`].
#[derive(Debug, Clone)]
pub struct Config {
  // Application
  pub env: Option<String>,
  pub host: String,
  pub port: u16,
  pub api_listen_backlog: u32,
  pub api_max_active_requests: usize,
  pub api_max_queued_requests: usize,
  pub api_queue_timeout_ms: u64,
  pub logging_level: Option<String>,

  // Admin & AI keys
  pub bull_auth_key: Option<String>,
  pub bull_auth_key_previous: Option<String>,
  pub openai_api_key: Option<String>,
  pub openai_base_url: Option<String>,
  pub model_name: Option<String>,
  pub ollama_base_url: Option<String>,

  // Redis
  pub redis_url: Option<String>,
  pub redis_rate_limit_url: Option<String>,

  // Concurrency & workers
  pub num_workers_per_queue: u32,
  pub crawl_concurrent_requests: u32,
  pub max_concurrent_jobs: u32,
  pub browser_pool_size: u32,
  pub browser_max_queued_pages: usize,
  pub browser_queue_timeout_ms: u64,
  pub worker_port: u16,

  // Proxy
  pub proxy_server: Option<String>,
  pub proxy_username: Option<String>,
  pub proxy_password: Option<String>,

  // External services
  pub playwright_microservice_url: Option<String>,

  // Search
  pub searxng_endpoint: Option<String>,
  pub searxng_engines: Option<String>,
  pub searxng_categories: Option<String>,

  // Webhooks
  pub self_hosted_webhook_url: Option<String>,
  pub self_hosted_webhook_hmac_secret: Option<String>,
  pub allow_local_webhooks: bool,

  // Scrape behavior
  pub scrapeurl_engine_waterfall_delay_ms: u64,
  pub scrape_max_attempts: u32,
  pub scrape_max_feature_toggles: u32,
  pub scrape_max_feature_removals: u32,
  pub scrape_max_pdf_prefetches: u32,
  pub scrape_max_document_prefetches: u32,
  pub job_lock_extend_interval: u64,
  pub job_lock_extension_time: u64,

  // Parse uploads
  pub parse_upload_storage_driver: Option<String>,

  // Testing
  pub test_api_key: Option<String>,
  pub test_suite_self_hosted: bool,

  // OpenTelemetry
  pub otel_exporter_otlp_endpoint: Option<String>,
  pub otel_service_name: Option<String>,

  // Feature flags
  pub restricted_countries: Vec<String>,
  pub geoip_country_db: Option<String>,
  pub express_trust_proxy: usize,
  pub ocr_languages: String,
  pub image_ocr_enabled: bool,
  /// Use content-stream order for selectable PDF text.
  pub pdf_source_text: bool,
  pub forced_engine_domains: Option<String>,
  pub wikipedia_enterprise_username: Option<String>,
  pub wikipedia_enterprise_password: Option<String>,
}

impl Config {
  /// Reads configuration from process environment variables.
  pub fn from_env() -> Self {
    Self {
      env: opt_str("ENV"),
      host: str_or("HOST", "localhost"),
      port: num_or("PORT", 3002),
      api_listen_backlog: num_or("API_LISTEN_BACKLOG", 4096_u32).clamp(1, 65_535),
      api_max_active_requests: num_or("API_MAX_ACTIVE_REQUESTS", 256),
      api_max_queued_requests: num_or("API_MAX_QUEUED_REQUESTS", 1024),
      api_queue_timeout_ms: num_or("API_QUEUE_TIMEOUT_MS", 5_000),
      logging_level: opt_str("LOGGING_LEVEL"),

      bull_auth_key: opt_str("BULL_AUTH_KEY"),
      bull_auth_key_previous: opt_str("BULL_AUTH_KEY_PREVIOUS"),
      openai_api_key: opt_str("OPENAI_API_KEY"),
      // The Node server deletes an empty OPENAI_BASE_URL before anything
      // reads it; raw() already treats blank as unset.
      openai_base_url: opt_str("OPENAI_BASE_URL"),
      model_name: opt_str("MODEL_NAME"),
      ollama_base_url: opt_str("OLLAMA_BASE_URL"),

      redis_url: opt_str("REDIS_URL"),
      redis_rate_limit_url: opt_str("REDIS_RATE_LIMIT_URL"),

      num_workers_per_queue: num_or("NUM_WORKERS_PER_QUEUE", 8),
      crawl_concurrent_requests: num_or("CRAWL_CONCURRENT_REQUESTS", 10),
      max_concurrent_jobs: num_or("MAX_CONCURRENT_JOBS", 5),
      browser_pool_size: num_or("BROWSER_POOL_SIZE", 5),
      browser_max_queued_pages: num_or("BROWSER_MAX_QUEUED_PAGES", 64),
      browser_queue_timeout_ms: num_or("BROWSER_QUEUE_TIMEOUT_MS", 5_000),
      worker_port: num_or("WORKER_PORT", 3005),

      proxy_server: opt_str("PROXY_SERVER"),
      proxy_username: opt_str("PROXY_USERNAME"),
      proxy_password: opt_str("PROXY_PASSWORD"),

      playwright_microservice_url: opt_str("PLAYWRIGHT_MICROSERVICE_URL"),

      searxng_endpoint: opt_str("SEARXNG_ENDPOINT"),
      searxng_engines: opt_str("SEARXNG_ENGINES"),
      searxng_categories: opt_str("SEARXNG_CATEGORIES"),

      self_hosted_webhook_url: opt_str("SELF_HOSTED_WEBHOOK_URL"),
      self_hosted_webhook_hmac_secret: opt_str("SELF_HOSTED_WEBHOOK_HMAC_SECRET"),
      allow_local_webhooks: opt_bool("ALLOW_LOCAL_WEBHOOKS").unwrap_or(false),

      scrapeurl_engine_waterfall_delay_ms: num_or("SCRAPEURL_ENGINE_WATERFALL_DELAY_MS", 0),
      scrape_max_attempts: num_or("SCRAPE_MAX_ATTEMPTS", 6),
      scrape_max_feature_toggles: num_or("SCRAPE_MAX_FEATURE_TOGGLES", 3),
      scrape_max_feature_removals: num_or("SCRAPE_MAX_FEATURE_REMOVALS", 3),
      scrape_max_pdf_prefetches: num_or("SCRAPE_MAX_PDF_PREFETCHES", 2),
      scrape_max_document_prefetches: num_or("SCRAPE_MAX_DOCUMENT_PREFETCHES", 2),
      job_lock_extend_interval: num_or("JOB_LOCK_EXTEND_INTERVAL", 10_000),
      job_lock_extension_time: num_or("JOB_LOCK_EXTENSION_TIME", 60_000),

      parse_upload_storage_driver: opt_str("PARSE_UPLOAD_STORAGE_DRIVER"),

      test_api_key: opt_str("TEST_API_KEY"),
      test_suite_self_hosted: opt_bool("TEST_SUITE_SELF_HOSTED").unwrap_or(false),

      otel_exporter_otlp_endpoint: opt_str("OTEL_EXPORTER_OTLP_ENDPOINT"),
      otel_service_name: opt_str("OTEL_SERVICE_NAME"),

      restricted_countries: comma_list("RESTRICTED_COUNTRIES"),
      geoip_country_db: opt_str("GEOIP_COUNTRY_DB"),
      express_trust_proxy: num_or("EXPRESS_TRUST_PROXY", 0),
      ocr_languages: str_or("OCR_LANGUAGES", "eng"),
      pdf_source_text: opt_str("RUSTCRAWL_PDF_OUTPUT").as_deref() == Some("source"),
      image_ocr_enabled: opt_bool("IMAGE_OCR_ENABLED").unwrap_or(false),
      forced_engine_domains: opt_str("FORCED_ENGINE_DOMAINS"),
      wikipedia_enterprise_username: opt_str("WIKIPEDIA_ENTERPRISE_USERNAME"),
      wikipedia_enterprise_password: opt_str("WIKIPEDIA_ENTERPRISE_PASSWORD"),
    }
  }

  /// Whether the SearXNG search backend is configured.
  pub fn search_backend_configured(&self) -> bool {
    self.searxng_endpoint.is_some()
  }

  /// Whether the Playwright browser microservice is configured.
  pub fn playwright_configured(&self) -> bool {
    self.playwright_microservice_url.is_some()
  }
}
