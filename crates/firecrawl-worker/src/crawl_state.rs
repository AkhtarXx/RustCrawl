//! Crawl-state Redis keys and URL normalization, ported from
//! `apps/api/src/lib/crawl-redis.ts` (the `crawlStateStore` operations that the
//! pinned `CrawlStore` contract does not already cover) plus
//! `apps/api/src/lib/crawl-scope.ts` and `apps/api/src/lib/canonical-url.ts`.
//!
//! Key schema is byte-for-byte the original's (`crawl:<id>:<suffix>`) so the
//! server's crawl-status endpoints and the queue's `CrawlStore` agree with the
//! worker regardless of which side wrote a key.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use redis::aio::ConnectionManager;
use serde_json::Value;
use url::Url;

use crate::WorkerError;

/// Every crawl-state key lives this long, like the original's `24 * 60 * 60`.
pub const CRAWL_TTL_SECS: u64 = 24 * 60 * 60;

/// How soon a job that found every crawl slot taken looks again, at least.
const SLOT_POLL_MS: u64 = 500;

/// KEYS: slot leases, next-start marker. ARGV: job id, slots, lease ms, poll
/// ms. Returns 0 when the job holds a slot, else how long to wait.
const ACQUIRE_SLOT_SCRIPT: &str = r#"
local t = redis.call('TIME')
local now = t[1] * 1000 + math.floor(t[2] / 1000)
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now)
if not redis.call('ZSCORE', KEYS[1], ARGV[1]) then
  local wait = redis.call('PTTL', KEYS[2])
  if wait > 0 then return wait end
  if redis.call('ZCARD', KEYS[1]) >= tonumber(ARGV[2]) then return tonumber(ARGV[4]) end
end
redis.call('ZADD', KEYS[1], now + ARGV[3], ARGV[1])
redis.call('PEXPIRE', KEYS[1], ARGV[3])
return 0
"#;

/// `crawl:<id>` key builder used by every operation here.
fn key(crawl_id: &str, suffix: &str) -> String {
  format!("crawl:{crawl_id}{suffix}")
}

/// A direct connection to the crawl-state Redis. Ports the `crawlStateStore`
/// usage in `lib/crawl-redis.ts`; the pinned `CrawlStore` covers the crawl
/// document, URL locking and the job bookkeeping sets.
#[derive(Debug, Clone)]
pub struct CrawlState {
  conn: ConnectionManager,
}

impl CrawlState {
  /// Connects to the crawl-state Redis, defaulting like the original's
  /// `new IORedis()` when `REDIS_URL` is unset.
  pub fn connect<'a>(
    config: &'a firecrawl_types::Config,
  ) -> Pin<Box<dyn Future<Output = Result<Self, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let url = config
        .redis_url
        .clone()
        .unwrap_or_else(|| "redis://127.0.0.1:6379".to_string());
      let conn = firecrawl_queue::connect_redis(&url).await?;
      Ok(Self { conn })
    })
  }

  pub(crate) fn connection(&self) -> ConnectionManager {
    self.conn.clone()
  }

  /// Runs a single Redis command that yields an integer reply. The
  /// connection manager is cloned per call, like the queue crate's
  /// `CrawlStore` — it is an `Arc` over one multiplexed socket, so every
  /// method here takes `&self` and the worker can share it behind
  /// `Arc<WorkerState>`.
  fn integer<'a>(
    &'a self,
    cmd: &'a mut redis::Cmd,
  ) -> Pin<Box<dyn Future<Output = Result<i64, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let mut conn = self.conn.clone();
      cmd
        .query_async::<i64>(&mut conn)
        .await
        .map_err(WorkerError::Redis)
    })
  }

  /// Runs a single Redis command that yields no reply.
  fn unit<'a>(
    &'a self,
    cmd: &'a mut redis::Cmd,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let mut conn = self.conn.clone();
      cmd
        .query_async::<()>(&mut conn)
        .await
        .map_err(WorkerError::Redis)
    })
  }

  /// `SADD`, returning the number of members that were newly added.
  fn sadd<'a>(
    &'a self,
    key: String,
    members: &'a [String],
  ) -> Pin<Box<dyn Future<Output = Result<i64, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let mut cmd = redis::cmd("SADD");
      cmd.arg(key);
      for member in members {
        cmd.arg(member);
      }
      self.integer(&mut cmd).await
    })
  }

  /// `SCARD`.
  fn scard<'a>(
    &'a self,
    key: String,
  ) -> Pin<Box<dyn Future<Output = Result<u64, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let count = self.integer(redis::cmd("SCARD").arg(key)).await?;
      Ok(count.max(0) as u64)
    })
  }

  /// `EXPIRE` in seconds, like the original's pipelines.
  fn expire_secs<'a>(
    &'a self,
    key: String,
    secs: u64,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move { self.unit(redis::cmd("EXPIRE").arg(key).arg(secs)).await })
  }

  /// `SET key value EX secs` — the shape of every marker write in the
  /// original (`finishCrawlKickoff`, `setCrawlError`, `finishCrawl`, ...).
  fn set_expiring<'a>(
    &'a self,
    key: String,
    value: &'a str,
    secs: u64,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      self
        .unit(redis::cmd("SET").arg(key).arg(value).arg("EX").arg(secs))
        .await
    })
  }

  // --- visited sets (lib/crawl-redis.ts lockURL / finishCrawl) --------------

  /// Marks URL permutations as visited (the redirect-race guard in
  /// scrape-worker.ts). Returns how many members were newly added.
  pub fn visited_add_many<'a>(
    &'a self,
    crawl_id: &'a str,
    members: &'a [String],
  ) -> Pin<Box<dyn Future<Output = Result<u64, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      if members.is_empty() {
        return Ok(0);
      }
      let added = self.sadd(key(crawl_id, ":visited"), members).await?;
      self
        .expire_secs(key(crawl_id, ":visited"), CRAWL_TTL_SECS)
        .await?;
      Ok(added.max(0) as u64)
    })
  }

  /// `SCARD crawl:<id>:visited_unique` — the crawl-limit counter.
  pub fn visited_unique_count<'a>(
    &'a self,
    crawl_id: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<u64, WorkerError>> + Send + 'a>> {
    Box::pin(async move { self.scard(key(crawl_id, ":visited_unique")).await })
  }

  /// Removes a normalized URL from `visited_unique`, like the scrape-worker
  /// failure path does so the crawl-limit budget is not consumed by a failed
  /// scrape.
  pub fn visited_unique_remove<'a>(
    &'a self,
    crawl_id: &'a str,
    url: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      self
        .unit(
          redis::cmd("SREM")
            .arg(key(crawl_id, ":visited_unique"))
            .arg(url),
        )
        .await
    })
  }

  // --- job bookkeeping (SCARDs the sweeper needs) ---------------------------

  /// How many page jobs are still outstanding (`SCARD jobs - SCARD jobs_done`).
  pub fn outstanding_jobs<'a>(
    &'a self,
    crawl_id: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<u64, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let jobs = self.scard(key(crawl_id, ":jobs")).await?;
      Ok(jobs.saturating_sub(self.scard(key(crawl_id, ":jobs_done")).await?))
    })
  }

  /// Claims one of the crawl's page slots (`maxConcurrency`, or a single slot
  /// when `delay` is set). `None` means the job may run; otherwise it should
  /// come back after the returned wait. Slots are leased so a crashed worker
  /// frees them, and a job that already holds one keeps it.
  pub fn acquire_crawl_slot<'a>(
    &'a self,
    crawl_id: &'a str,
    job_id: &'a str,
    slots: u32,
    lease: Duration,
  ) -> Pin<Box<dyn Future<Output = Result<Option<Duration>, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let wait_ms = self
        .integer(
          redis::cmd("EVAL")
            .arg(ACQUIRE_SLOT_SCRIPT)
            .arg(2)
            .arg(key(crawl_id, ":slots"))
            .arg(key(crawl_id, ":next_start"))
            .arg(job_id)
            .arg(slots)
            .arg(u64::try_from(lease.as_millis()).unwrap_or(u64::MAX))
            .arg(SLOT_POLL_MS),
        )
        .await?;
      Ok(
        u64::try_from(wait_ms)
          .ok()
          .filter(|ms| *ms > 0)
          .map(Duration::from_millis),
      )
    })
  }

  /// Returns a page slot; with a `delay`, the next page waits that long.
  pub fn release_crawl_slot<'a>(
    &'a self,
    crawl_id: &'a str,
    job_id: &'a str,
    delay: Duration,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
      if delay_ms > 0 {
        self
          .unit(
            redis::cmd("SET")
              .arg(key(crawl_id, ":next_start"))
              .arg(1)
              .arg("PX")
              .arg(delay_ms),
          )
          .await?;
      }
      self
        .unit(redis::cmd("ZREM").arg(key(crawl_id, ":slots")).arg(job_id))
        .await
    })
  }

  /// `ZCARD crawl:<id>:jobs_donez_ordered` — the completed-documents count
  /// (`getDoneJobsOrderedLength` with `until: Infinity`).
  pub fn done_jobs_ordered_count<'a>(
    &'a self,
    crawl_id: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<u64, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let count = self
        .integer(redis::cmd("ZCARD").arg(key(crawl_id, ":jobs_donez_ordered")))
        .await?;
      Ok(count.max(0) as u64)
    })
  }

  /// `SREM crawl:<id>:jobs_qualified` on the scrape failure path.
  pub fn jobs_qualified_remove<'a>(
    &'a self,
    crawl_id: &'a str,
    job_id: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      self
        .unit(
          redis::cmd("SREM")
            .arg(key(crawl_id, ":jobs_qualified"))
            .arg(job_id),
        )
        .await
    })
  }

  // --- sitemap bookkeeping (scrape-worker.ts addKickoffSitemapJob) -----------

  /// `SCARD crawl:<id>:sitemaps` — the "max 20 sitemaps per crawl" cap.
  pub fn sitemaps_count<'a>(
    &'a self,
    crawl_id: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<u64, WorkerError>> + Send + 'a>> {
    Box::pin(async move { self.scard(key(crawl_id, ":sitemaps")).await })
  }

  /// `SADD crawl:<id>:sitemaps`; returns `true` when the sitemap was newly
  /// added (the original's "sitemap already hit" check).
  pub fn sitemap_lock<'a>(
    &'a self,
    crawl_id: &'a str,
    sitemap_url: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<bool, WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      let added = self
        .sadd(key(crawl_id, ":sitemaps"), &[sitemap_url.to_string()])
        .await?;
      self
        .expire_secs(key(crawl_id, ":sitemaps"), CRAWL_TTL_SECS)
        .await?;
      Ok(added == 1)
    })
  }

  // --- crawl lifecycle markers ----------------------------------------------

  /// `finishCrawlKickoff`: sets `crawl:<id>:kickoff:finish`.
  pub fn finish_crawl_kickoff<'a>(
    &'a self,
    crawl_id: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      self
        .set_expiring(key(crawl_id, ":kickoff:finish"), "yes", CRAWL_TTL_SECS)
        .await
    })
  }

  /// `setCrawlError`.
  pub fn set_crawl_error<'a>(
    &'a self,
    crawl_id: &'a str,
    error: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>> {
    Box::pin(async move {
      self
        .set_expiring(key(crawl_id, ":error"), error, CRAWL_TTL_SECS)
        .await
    })
  }
}

/// `normalizeURL` from `lib/crawl-redis.ts`: drops query parameters when the
/// crawl asks for it and strips section anchors while preserving hash-based
/// routes. This is the key that dedupes visited URLs, so it is the heart of
/// the URL-locking behavior.
pub fn normalize_url(url: &str, ignore_query_parameters: bool) -> String {
  let Ok(mut parsed) = Url::parse(url) else {
    return url.to_string();
  };
  if ignore_query_parameters {
    parsed.set_query(None);
  }
  // allow hash-based routes
  let hash = parsed.fragment().map(|fragment| format!("#{fragment}"));
  let keep_hash = matches!(hash.as_deref(), Some(h) if h.len() > 2 && (h.starts_with("#/") || h.starts_with("#!/")));
  if !keep_hash {
    parsed.set_fragment(None);
  }
  parsed.to_string()
}

/// `stripNonRouteHash` from `lib/crawl-scope.ts`.
pub fn strip_non_route_hash(url: &str) -> String {
  if !url.contains('#') {
    return url.to_string();
  }
  let Ok(mut parsed) = Url::parse(url) else {
    return url.to_string();
  };
  let hash = parsed.fragment().map(|fragment| format!("#{fragment}"));
  let keep_hash = matches!(hash.as_deref(), Some(h) if h.len() > 2 && (h.starts_with("#/") || h.starts_with("#!/")));
  if !keep_hash {
    parsed.set_fragment(None);
  }
  parsed.to_string()
}

/// `getCrawlScope(initialUrl).prefix` from `lib/crawl-scope.ts` — the directory
/// a crawl is scoped to; always ends with "/".
pub fn crawl_scope_prefix(initial_url: &str) -> String {
  let Ok(parsed) = Url::parse(initial_url) else {
    return "/".to_string();
  };
  let mut pathname = parsed.path().to_string();
  if !pathname.starts_with('/') {
    pathname = format!("/{pathname}");
  }
  if pathname.ends_with('/') {
    let trimmed = pathname.trim_end_matches('/').to_string();
    if trimmed.is_empty() {
      return "/".to_string();
    }
    return format!("{trimmed}/");
  }
  // `DOCUMENT_SEGMENT = /\.[A-Za-z0-9]{2,}$/`: the last path segment ends with
  // a dot followed by at least two alphanumerics.
  let is_document_segment = pathname
    .rsplit_once('.')
    .map(|(_, extension)| {
      extension.len() >= 2 && extension.chars().all(|c| c.is_ascii_alphanumeric())
    })
    .unwrap_or(false);
  if is_document_segment {
    return pathname
      .rfind('/')
      .and_then(|idx| pathname.get(..=idx))
      .map(str::to_string)
      .unwrap_or_else(|| "/".to_string());
  }
  format!("{pathname}/")
}

/// The registrable domain of a hostname (last label before the public suffix
/// plus the suffix), like `parseHostname(...).domain`. Returns `None` for
/// hosts without a registrable domain (IP literals, `localhost`).
pub fn registrable_domain(hostname: &str) -> Option<String> {
  if hostname.parse::<std::net::IpAddr>().is_ok() {
    return None;
  }
  // `psl::suffix_str` yields `None` for hosts it cannot classify.
  let suffix = psl::suffix_str(hostname)?;
  if suffix.is_empty() || hostname == suffix {
    return None;
  }
  let prefix = hostname.strip_suffix(suffix)?.trim_end_matches('.');
  let label = prefix.rsplit('.').next()?;
  if label.is_empty() {
    None
  } else {
    Some(format!("{label}.{suffix}"))
  }
}

/// Reads `crawlerOptions.<field>` off a serialized `StoredCrawl` value,
/// accepting the legacy alias when present. The stored crawl is handled as a
/// JSON value so the worker stays decoupled from the exact `StoredCrawl` Rust
/// type of the queue crate; the wire keys are pinned by `lib/crawl-redis.ts`.
pub fn stored_crawler_option<'a>(
  stored: &'a Value,
  field: &str,
  legacy: &str,
) -> Option<&'a Value> {
  let options = stored.get("crawlerOptions")?;
  if !options.is_null()
    && let Some(value) = options.get(field)
    && !value.is_null()
  {
    return Some(value);
  }
  options.get(legacy).filter(|value| !value.is_null())
}

/// Reads a boolean crawl option with the original's truthiness rules
/// (`sitemapOnly`, `ignoreSitemap`, `deduplicateSimilarURLs`, ...).
pub fn stored_crawler_bool(stored: &Value, field: &str) -> bool {
  stored_crawler_option(stored, field, field)
    .and_then(Value::as_bool)
    .unwrap_or(false)
}

/// Reads a numeric crawl option with the original's tolerance for
/// string-encoded legacy values (`limit`, `maxDepth`, `delay`, ...).
pub fn stored_crawler_number(stored: &Value, field: &str) -> Option<f64> {
  let value = stored_crawler_option(stored, field, field)?;
  match value {
    Value::Number(number) => number.as_f64(),
    Value::String(text) => text.trim().parse::<f64>().ok(),
    _ => None,
  }
}

/// Reads a numeric crawl option and passes it through unchanged (keeping the
/// wire's int-vs-float distinction), falling back to an integer default.
/// Passing the stored value through verbatim matters because a `10000.0`
/// float would not deserialize into the crawler crate's integer-typed
/// `CrawlerOptions` fields.
pub fn stored_number_value(stored: &Value, field: &str, default: i64) -> Value {
  match stored_crawler_option(stored, field, field) {
    Some(Value::Number(number)) => Value::Number(number.clone()),
    Some(Value::String(text)) => text
      .trim()
      .parse::<f64>()
      .ok()
      .and_then(serde_json::Number::from_f64)
      .map(Value::Number)
      .unwrap_or_else(|| Value::Number(default.into())),
    _ => Value::Number(default.into()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn normalize_url_strips_queries_only_when_asked() {
    // The exact URLs the original's lockURL dedupes on.
    assert_eq!(
      normalize_url("https://example.com/a?b=1#section", true),
      "https://example.com/a"
    );
    assert_eq!(
      normalize_url("https://example.com/a?b=1#section", false),
      "https://example.com/a?b=1"
    );
  }

  #[test]
  fn normalize_url_keeps_hash_routes() {
    // Route hashes (#/ and #!/) survive; section anchors do not.
    assert_eq!(
      normalize_url("https://example.com/#/dashboard", false),
      "https://example.com/#/dashboard"
    );
    assert_eq!(
      normalize_url("https://example.com/#!/dashboard", false),
      "https://example.com/#!/dashboard"
    );
    assert_eq!(
      normalize_url("https://example.com/page#intro", false),
      "https://example.com/page"
    );
    // Length-2 hashes ("#/") are ambiguous; the original drops them.
    assert_eq!(
      normalize_url("https://example.com/#/", false),
      "https://example.com/"
    );
  }

  #[test]
  fn strip_non_route_hash_matches_normalize() {
    assert_eq!(
      strip_non_route_hash("https://example.com/a#x"),
      "https://example.com/a"
    );
    assert_eq!(
      strip_non_route_hash("https://example.com/#/y"),
      "https://example.com/#/y"
    );
    assert_eq!(
      strip_non_route_hash("https://example.com/a"),
      "https://example.com/a"
    );
  }

  #[test]
  fn crawl_scope_prefix_ports_get_crawl_scope() {
    assert_eq!(crawl_scope_prefix("https://example.com"), "/");
    assert_eq!(crawl_scope_prefix("https://example.com/"), "/");
    assert_eq!(crawl_scope_prefix("https://example.com/docs/"), "/docs/");
    assert_eq!(crawl_scope_prefix("https://example.com/docs"), "/docs/");
    assert_eq!(
      crawl_scope_prefix("https://example.com/docs/page"),
      "/docs/page/"
    );
    assert_eq!(crawl_scope_prefix("https://example.com/file.html"), "/");
  }

  #[test]
  fn registrable_domain_basics() {
    assert_eq!(
      registrable_domain("www.example.co.uk").as_deref(),
      Some("example.co.uk")
    );
    assert_eq!(
      registrable_domain("a.example.com").as_deref(),
      Some("example.com")
    );
    assert_eq!(
      registrable_domain("example.com").as_deref(),
      Some("example.com")
    );
    assert_eq!(registrable_domain("127.0.0.1"), None);
    assert_eq!(registrable_domain("localhost"), None);
  }

  #[test]
  fn stored_crawler_options_prefer_current_names() {
    let stored = serde_json::json!({
      "crawlerOptions": { "limit": 5, "includes": ["/blog"] }
    });
    assert_eq!(stored_crawler_number(&stored, "limit"), Some(5.0));
    assert_eq!(
      stored_crawler_option(&stored, "includePaths", "includes").and_then(Value::as_str),
      None
    );
    assert_eq!(
      stored_crawler_option(&stored, "excludePaths", "excludes"),
      None
    );
    assert!(!stored_crawler_bool(&stored, "sitemapOnly"));
  }

  #[test]
  fn stored_number_value_preserves_the_wire_representation() {
    let stored = serde_json::json!({
      "crawlerOptions": { "limit": 10, "maxDepth": "3", "delay": 1.5 }
    });
    // Ints stay ints, so integer-typed CrawlerOptions fields still parse.
    assert_eq!(
      stored_number_value(&stored, "limit", 5),
      serde_json::json!(10)
    );
    assert!(stored_number_value(&stored, "limit", 5).is_i64());
    // Legacy string spellings parse to floats.
    assert_eq!(
      stored_number_value(&stored, "maxDepth", 10),
      serde_json::json!(3.0)
    );
    assert!(stored_number_value(&stored, "maxDepth", 10).is_f64());
    assert_eq!(
      stored_number_value(&stored, "delay", 0),
      serde_json::json!(1.5)
    );
    // Missing fields fall back to the integer default.
    assert_eq!(
      stored_number_value(&stored, "missing", 7),
      serde_json::json!(7)
    );
  }

  #[test]
  fn normalize_url_survives_unparseable_input() {
    // The original would throw; the coarse port echoes the input back.
    assert_eq!(normalize_url("not a url", false), "not a url");
  }
}
