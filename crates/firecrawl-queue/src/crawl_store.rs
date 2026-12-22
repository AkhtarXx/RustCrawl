//! Redis-backed crawl state, ported from `apps/api/src/lib/crawl-redis.ts`
//! (crawl documents, visited sets, job bookkeeping and URL locking),
//! `apps/api/src/lib/crawl-state-store.ts` (store selection — self-host has
//! one Redis, so the fallback-store pinning collapses to the single
//! `REDIS_URL` store), `apps/api/src/lib/canonical-url.ts`
//! (`normalizeUrlOnlyHostname`) and the sitemap job bookkeeping in
//! `apps/api/src/services/worker/scrape-worker.ts`.
//!
//! Redis keys are kept byte-for-byte identical to the original so state
//! stays compatible: `crawl:{id}` plus the `:jobs`, `:jobs_qualified`,
//! `:jobs_done`, `:jobs_donez_ordered`, `:last_job_done_at`, `:visited`,
//! `:visited_unique`, `:robots_blocked`, `:threat_blocked`, `:sitemap_jobs`,
//! `:sitemap_jobs_done`, `:kickoff:finish`, `:error` and `:finish` sub-keys,
//! each expiring after 24 hours. The nuq-era completion-marker repair
//! (`queueCrawlJobDoneRepair`, drained by the nuq reconciler worker) is not
//! ported — BullMQ workers mark jobs done directly and `add_crawl_job_done`
//! already retries.

use chrono::{DateTime, Utc};
use firecrawl_types::{Config, ScrapeOptions};
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::error::QueueError;
use crate::job::{JobCrawlerOptions, ScrapeJobInternal, WebhookConfig};

/// Expiration for every crawl-state key: 24 hours
/// (`24 * 60 * 60` throughout `crawl-redis.ts`).
const CRAWL_TTL_SECONDS: i64 = 24 * 60 * 60;

/// Attempts for retried pipelines (`for (let attempt = 1; attempt <= 3;
/// attempt++)` in `crawl-redis.ts`).
const RETRY_ATTEMPTS: u8 = 3;

/// Base of the exponential backoff between retries (`50 * 2 ** attempt`).
const RETRY_BASE_DELAY_MS: u64 = 50;

/// Dragonfly rejects commands with more than 2^16 arguments, so variadic
/// commands are chunked below that (`REDIS_COMMAND_ARG_CHUNK_SIZE` in
/// `lib/redis-pipeline.ts`).
const REDIS_COMMAND_ARG_CHUNK_SIZE: usize = 16_000;

/// Fallback Redis URL when `REDIS_URL` is unset, mirroring the original's
/// `new IORedis(options)` (localhost:6379) branch.
const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// Sets KEYS[1] to ARGV[1] only if the stored value is missing or smaller,
/// then refreshes the TTL (ARGV[2], in seconds). Jobs can finish out of
/// order, so a plain SET could replace a newer finish time with an older
/// one. Copied verbatim from `SET_IF_GREATER_SCRIPT` in `crawl-redis.ts`.
const SET_IF_GREATER_SCRIPT: &str = r#"local current = tonumber(redis.call("get", KEYS[1]))
if current == nil or tonumber(ARGV[1]) > current then
  redis.call("set", KEYS[1], ARGV[1])
end
redis.call("expire", KEYS[1], ARGV[2])
return 1"#;

/// The crawl document stored under `crawl:{id}`, ported from `StoredCrawl`
/// in `apps/api/src/lib/crawl-redis.ts`. Wire names are camelCase like the
/// original's `JSON.stringify(crawl)` output, with `team_id` kept snake_case.
/// The original's cloud-only `ctx` and `queueBackend` fields are not ported
/// (no request-context service and no nuq backends in the self-host port).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StoredCrawl {
  /// The URL the crawl started from.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub origin_url: Option<String>,
  /// Crawler options in their stored (v0) shape; `null` for batch scrapes.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub crawler_options: Option<JobCrawlerOptions>,
  /// Scrape options applied to every page. The original types this as
  /// `Omit<ScrapeOptions, "timeout">`; the port keeps the full options and
  /// ignores the timeout field when re-scraping.
  #[serde(deserialize_with = "null_to_default")]
  pub scrape_options: ScrapeOptions,
  /// Internal options snapshot.
  #[serde(deserialize_with = "null_to_default")]
  pub internal_options: ScrapeJobInternal,
  /// Owning team (wire key stays snake_case, like the original).
  #[serde(rename = "team_id")]
  pub team_id: String,
  /// robots.txt body fetched at crawl start, if any.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub robots: Option<String>,
  /// Set when the crawl was cancelled.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cancelled: Option<bool>,
  /// `Date.now()` at crawl start, in milliseconds.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub created_at: Option<i64>,
  /// Effective crawl concurrency cap, when set on the request.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub max_concurrency: Option<u32>,
  /// Zero data retention flag.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub zero_data_retention: Option<bool>,
  /// v1-style response shape.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub v1: Option<bool>,
  /// Webhook to call on crawl completion.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub webhook: Option<WebhookConfig>,
  /// Request id for usage bookkeeping.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub request_id: Option<String>,
  /// Request origin (dashboard-started jobs get in-app notifications).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub origin: Option<String>,
  /// The request context the crawl was accepted under, copied whole from the
  /// originating request. Read back with `crawl_context`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ctx: Option<Value>,
}

/// Tolerates the explicit `null`s the original's zod schema allows for
/// legacy records (`z.looseObject().nullish()`), falling back to the type's
/// default.
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
  D: serde::Deserializer<'de>,
  T: Deserialize<'de> + Default,
{
  Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A `{ id, url }` pair for [`CrawlStore::lock_urls_individually`],
/// mirroring the `jobs: Array<{ id: string; url: string }>` parameter of
/// `lockURLsIndividually` in `crawl-redis.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrawlJobRef {
  /// The job id the URL belongs to.
  pub id: String,
  /// The URL to lock.
  pub url: String,
}

/// The `crawl:{id}` key.
fn crawl_key(id: &str) -> String {
  format!("crawl:{id}")
}

/// Any `crawl:{id}:{suffix}` key, matching the original's
/// `"crawl:" + id + ":" + suffix` concatenations.
fn key(id: &str, suffix: &str) -> String {
  format!("crawl:{id}:{suffix}")
}

/// Current time in milliseconds, the original's `Date.now()`.
fn now_ms() -> i64 {
  Utc::now().timestamp_millis()
}

/// Normalizes a URL the way `normalizeURL` in `crawl-redis.ts` does: strip
/// query parameters when the crawler options ask for it, and keep the
/// fragment only for hash-based routes (`#/…` or `#!/…` of more than one
/// character).
pub fn normalize_url(url: &str, sc: &StoredCrawl) -> Result<String, QueueError> {
  let mut parsed =
    Url::parse(url).map_err(|error| QueueError::InvalidUrl(format!("{url}: {error}")))?;
  if sc
    .crawler_options
    .as_ref()
    .and_then(|options| options.ignore_query_parameters)
    .unwrap_or(false)
  {
    // `url.search = ""` in WHATWG removes the query (and its `?`)
    // entirely, which is `set_query(None)` here — not an empty-string query.
    parsed.set_query(None);
  }
  // allow hash-based routes: keep the fragment only when it is a route
  // (`#/...` or `#!/...`); the original checks `urlO.hash`, which includes
  // the `#`, so `hash.length <= 2` maps to a fragment of at most one char.
  let fragment = parsed.fragment().unwrap_or_default();
  let keep_fragment =
    fragment.chars().count() > 1 && (fragment.starts_with('/') || fragment.starts_with("!/"));
  if !keep_fragment {
    parsed.set_fragment(None);
  }
  Ok(parsed.to_string())
}

/// Generates the spelling permutations of a URL: `www.` and bare host,
/// `http`/`https`, and `index.html`/`index.php`/trailing-slash/bare paths.
/// Ported exactly from `generateURLPermutations` in `crawl-redis.ts`,
/// including the contract documented there:
///
/// 1. Returns a non-zero number of permutations for all valid URLs.
/// 2. The permutations of any returned permutation are the same (content,
///    length, order) as the permutations of the original URL.
/// 3. Permutations of significantly different URLs do not overlap.
pub fn generate_url_permutations(url: &Url) -> Vec<Url> {
  // Construct two versions, one with www., one without
  let host = url.host_str().unwrap_or_default().to_string();
  let mut with_www = url.clone();
  let mut without_www = url.clone();
  if let Some(stripped) = host.strip_prefix("www.") {
    set_hostname(&mut without_www, stripped);
  } else {
    set_hostname(&mut with_www, &format!("www.{host}"));
  }

  let permutations = vec![with_www, without_www];

  // Construct more versions for http/https
  let mut scheme_permutations = Vec::new();
  for url in &permutations {
    if url.scheme() == "http" || url.scheme() == "https" {
      let mut with_http = url.clone();
      let _ = with_http.set_scheme("http");
      let mut with_https = url.clone();
      let _ = with_https.set_scheme("https");
      scheme_permutations.push(with_http);
      scheme_permutations.push(with_https);
    } else {
      scheme_permutations.push(url.clone());
    }
  }

  // Construct more versions for index.html/index.php
  let mut index_permutations = Vec::new();
  for url in &scheme_permutations {
    let path = url.path().to_string();
    let (html, php, slash, bare) = if path.ends_with('/') {
      // urlWithBare strips the slash (unless the path is just "/"),
      // urlWithHTML/urlWithPHP append an index file, urlWithSlash keeps
      // the path unchanged.
      let bare = if path.len() == 1 {
        path.clone()
      } else {
        path.strip_suffix('/').unwrap_or_default().to_string()
      };
      (
        format!("{path}index.html"),
        format!("{path}index.php"),
        path.clone(),
        bare,
      )
    } else if path.ends_with("/index.html") {
      // urlWithPHP swaps the extension, urlWithSlash drops the file name
      // but keeps the segment's slash, urlWithBare drops the whole file
      // segment, urlWithHTML stays.
      (
        path.clone(),
        format!(
          "{}index.php",
          path.strip_suffix("index.html").unwrap_or_default()
        ),
        path
          .strip_suffix("index.html")
          .unwrap_or_default()
          .to_string(),
        path
          .strip_suffix("/index.html")
          .unwrap_or_default()
          .to_string(),
      )
    } else if path.ends_with("/index.php") {
      (
        format!(
          "{}index.html",
          path.strip_suffix("index.php").unwrap_or_default()
        ),
        path.clone(),
        path
          .strip_suffix("index.php")
          .unwrap_or_default()
          .to_string(),
        path
          .strip_suffix("/index.php")
          .unwrap_or_default()
          .to_string(),
      )
    } else {
      (
        format!("{path}/index.html"),
        format!("{path}/index.php"),
        format!("{path}/"),
        path.clone(),
      )
    };

    for path in [html, php, slash, bare] {
      let mut variant = url.clone();
      variant.set_path(&path);
      index_permutations.push(variant);
    }
  }

  // Deduplicate by href, preserving order (the original relies on `Set`
  // insertion order over `x.href`).
  let mut seen: Vec<String> = Vec::new();
  let mut out = Vec::new();
  for url in index_permutations {
    let href = url.to_string();
    if !seen.contains(&href) {
      seen.push(href);
      out.push(url);
    }
  }
  out
}

/// Sets a URL's hostname like the WHATWG `url.hostname =` assignment:
/// the port survives the change.
fn set_hostname(url: &mut Url, host: &str) {
  let port = url.port();
  if url.set_host(Some(host)).is_ok()
    && url.port().is_none()
    && let Some(port) = port
  {
    let _ = url.set_port(Some(port));
  }
}

/// The hostname of a URL with the protocol and a leading `www.` stripped,
/// for comparing hosts across spelling variants. Ported exactly from
/// `normalizeUrlOnlyHostname` in `apps/api/src/lib/canonical-url.ts`,
/// including the string-chopping fallback for unparsable inputs.
pub fn normalize_url_only_hostname(url: &str) -> String {
  if let Ok(parsed) = Url::parse(url) {
    // Like the WHATWG `hostname` property, hostless schemes (mailto:, data:)
    // yield an empty string rather than the fallback parse.
    let host = parsed.host_str().unwrap_or_default();
    return host.strip_prefix("www.").unwrap_or(host).to_string();
  }
  let stripped = url
    .strip_prefix("http://")
    .or_else(|| url.strip_prefix("https://"))
    .unwrap_or(url);
  let stripped = stripped.strip_prefix("www.").unwrap_or(stripped);
  stripped.split('/').next().unwrap_or_default().to_string()
}

/// The crawls the worker's completion sweep still has to finish.
const ACTIVE_CRAWLS_KEY: &str = "crawls:active";

/// Opens a reconnecting Redis connection. The crate's default 500ms reply
/// timeout fails requests whenever the host is briefly busy, so it is raised.
pub async fn connect_redis(url: &str) -> redis::RedisResult<ConnectionManager> {
  let config = redis::aio::ConnectionManagerConfig::new()
    .set_response_timeout(Some(std::time::Duration::from_secs(10)))
    .set_connection_timeout(Some(std::time::Duration::from_secs(5)));
  redis::Client::open(url)?
    .get_connection_manager_with_config(config)
    .await
}

/// Redis-backed crawl state. The connection manager is cheaply cloneable,
/// reconnects on its own, and multiplexes every command over one socket.
#[derive(Clone)]
pub struct CrawlStore {
  conn: ConnectionManager,
}

impl std::fmt::Debug for CrawlStore {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("CrawlStore").finish()
  }
}

impl CrawlStore {
  /// Connects against `config.redis_url`. Ported from `crawlStateStore` in
  /// `apps/api/src/lib/crawl-state-store.ts`: the original selects between a
  /// primary and a fallback crawl-state store; the self-host port has a
  /// single Redis, so every crawl lives on the `REDIS_URL` store.
  pub async fn connect(config: &Config) -> Result<Self, QueueError> {
    let url = config
      .redis_url
      .clone()
      .unwrap_or_else(|| DEFAULT_REDIS_URL.to_string());
    let conn = connect_redis(&url).await?;
    Ok(Self { conn })
  }

  /// Round-trip to the Redis instance that serves crawl and queue state.
  pub async fn ping(&self) -> Result<(), QueueError> {
    self.exec(&mut redis::cmd("PING")).await
  }

  /// Verify write access to the same Redis used for queue and crawl state.
  /// The shared probe key expires without a follow-up command.
  pub async fn check_writable(&self) -> Result<(), QueueError> {
    self
      .exec(
        redis::cmd("SET")
          .arg("bull:firecrawl:readiness")
          .arg("1")
          .arg("EX")
          .arg(5),
      )
      .await
  }

  /// Runs a command once, propagating failures (the original's
  /// non-retried pipelines report the first error and throw).
  async fn exec<T: redis::FromRedisValue>(&self, cmd: &mut redis::Cmd) -> Result<T, QueueError> {
    let mut conn = self.conn.clone();
    Ok(cmd.query_async(&mut conn).await?)
  }

  /// Runs a pipeline, retrying the whole batch on failure. The commands are
  /// idempotent (SADD/EXPIRE/EVAL/ZADD), which is exactly why the original
  /// retries them — a partially landed attempt must not lose a job. Delays
  /// follow `await sleep(50 * 2 ** attempt)`.
  async fn exec_with_retries<T: redis::FromRedisValue>(
    &self,
    operation: &'static str,
    pipe: &redis::Pipeline,
  ) -> Result<T, QueueError> {
    let mut attempt = 0u8;
    loop {
      attempt = attempt.saturating_add(1);
      let mut conn = self.conn.clone();
      match pipe.query_async::<T>(&mut conn).await {
        Ok(value) => return Ok(value),
        Err(error) => {
          tracing::warn!(%error, attempt, operation, "Redis pipeline command failed");
          if attempt >= RETRY_ATTEMPTS {
            return Err(QueueError::PipelineFailed {
              operation,
              source: error,
            });
          }
          let delay = RETRY_BASE_DELAY_MS
            .checked_shl(u32::from(attempt))
            .unwrap_or(RETRY_BASE_DELAY_MS);
          tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
      }
    }
  }

  /// Persists the crawl document under `crawl:{id}` with a 24-hour TTL.
  /// Ported from `saveCrawl` in `crawl-redis.ts`.
  pub async fn save_crawl(&self, id: &str, crawl: &StoredCrawl) -> Result<(), QueueError> {
    let json = serde_json::to_string(crawl)?;
    tracing::debug!(crawl_id = id, team_id = %crawl.team_id, "Saving crawl to Redis");
    let mut cmd = redis::cmd("SET");
    cmd
      .arg(crawl_key(id))
      .arg(json)
      .arg("EX")
      .arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut cmd).await?;
    Ok(())
  }

  /// Persists an updated crawl document. The original has no dedicated
  /// update function — mutations are read-modify-`saveCrawl` (e.g.
  /// `crawl-cancel.ts` writes `{ ...sc, cancelled: true }`) — so this is the
  /// same write under the name callers expect.
  pub async fn update_crawl(&self, id: &str, crawl: &StoredCrawl) -> Result<(), QueueError> {
    self.save_crawl(id, crawl).await
  }

  /// Loads the crawl document, refreshing its TTL and returning `None` for
  /// missing, unparsable or team-less records. Ported from `getCrawl`
  /// (which validates through `storedCrawlSchema`: `team_id` must be a
  /// string) in `crawl-redis.ts`.
  pub async fn get_crawl(&self, id: &str) -> Result<Option<StoredCrawl>, QueueError> {
    let raw: Option<String> = {
      let mut cmd = redis::cmd("GET");
      cmd.arg(crawl_key(id));
      self.exec(&mut cmd).await?
    };
    let Some(raw) = raw else {
      return Ok(None);
    };
    let mut expire = redis::cmd("EXPIRE");
    expire.arg(crawl_key(id)).arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut expire).await?;
    match serde_json::from_str::<StoredCrawl>(&raw) {
      Ok(crawl) if !crawl.team_id.is_empty() => Ok(Some(crawl)),
      _ => Ok(None),
    }
  }

  /// When the crawl document expires, ported from `getCrawlExpiry`
  /// (`new Date()` shifted by the key's PTTL, milliseconds truncated).
  pub async fn get_crawl_expiry(&self, id: &str) -> Result<DateTime<Utc>, QueueError> {
    let ttl: i64 = {
      let mut cmd = redis::cmd("PTTL");
      cmd.arg(crawl_key(id));
      self.exec(&mut cmd).await?
    };
    let total = now_ms().saturating_add(ttl);
    let truncated = total.saturating_sub(total.rem_euclid(1000));
    Ok(DateTime::from_timestamp_millis(truncated).unwrap_or_else(Utc::now))
  }

  /// Records URLs robots.txt disallows, under
  /// `crawl:{id}:robots_blocked`. Ported from `recordRobotsBlocked`
  /// (chunked SADD + 24-hour EXPIRE).
  pub async fn record_robots_blocked(
    &self,
    crawl_id: &str,
    urls: &[String],
  ) -> Result<(), QueueError> {
    if urls.is_empty() {
      return Ok(());
    }
    let mut pipe = redis::pipe();
    for chunk in urls.chunks(REDIS_COMMAND_ARG_CHUNK_SIZE) {
      pipe
        .cmd("SADD")
        .arg(key(crawl_id, "robots_blocked"))
        .arg(chunk);
    }
    pipe
      .cmd("EXPIRE")
      .arg(key(crawl_id, "robots_blocked"))
      .arg(CRAWL_TTL_SECONDS);
    let _: Vec<i64> = self
      .exec_with_retries("crawl-redis.recordRobotsBlocked", &pipe)
      .await?;
    Ok(())
  }

  /// The URLs robots.txt disallows, ported from `getCrawlRobotsBlocked`.
  pub async fn get_crawl_robots_blocked(&self, crawl_id: &str) -> Result<Vec<String>, QueueError> {
    let mut cmd = redis::cmd("SMEMBERS");
    cmd.arg(key(crawl_id, "robots_blocked"));
    self.exec(&mut cmd).await
  }

  /// How many URLs robots.txt disallows, ported from
  /// `getCrawlRobotsBlockedCount`.
  pub async fn get_crawl_robots_blocked_count(&self, crawl_id: &str) -> Result<i64, QueueError> {
    let mut cmd = redis::cmd("SCARD");
    cmd.arg(key(crawl_id, "robots_blocked"));
    self.exec(&mut cmd).await
  }

  /// Records a URL silently skipped by threat protection; returns `true`
  /// only on the first record of the URL within the crawl (HSETNX), so a
  /// blocked link many pages point at bills once per crawl. Ported from
  /// `recordThreatBlocked` in `crawl-redis.ts`.
  pub async fn record_threat_blocked(
    &self,
    crawl_id: &str,
    url: &str,
    decision: &serde_json::Value,
  ) -> Result<bool, QueueError> {
    let mut pipe = redis::pipe();
    pipe
      .cmd("HSETNX")
      .arg(key(crawl_id, "threat_blocked"))
      .arg(url)
      .arg(decision.to_string());
    pipe
      .cmd("EXPIRE")
      .arg(key(crawl_id, "threat_blocked"))
      .arg(CRAWL_TTL_SECONDS);
    let results: Vec<i64> = self
      .exec_with_retries("crawl-redis.recordThreatBlocked", &pipe)
      .await?;
    Ok(results.first() == Some(&1))
  }

  /// Tracks a job id under both `crawl:{id}:jobs` and
  /// `crawl:{id}:jobs_qualified`. Ported from `addCrawlJob` in
  /// `crawl-redis.ts`.
  pub async fn add_crawl_job_id(&self, id: &str, job_id: &str) -> Result<(), QueueError> {
    let mut pipe = redis::pipe();
    for suffix in ["jobs", "jobs_qualified"] {
      pipe.cmd("SADD").arg(key(id, suffix)).arg(job_id);
      pipe
        .cmd("EXPIRE")
        .arg(key(id, suffix))
        .arg(CRAWL_TTL_SECONDS);
    }
    tracing::debug!(crawl_id = id, job_id, "Adding crawl job to Redis");
    let _: Vec<i64> = self
      .exec_with_retries("crawl-redis.addCrawlJob", &pipe)
      .await?;
    Ok(())
  }

  /// Tracks many job ids at once. Ported from `addCrawlJobs` (empty batches
  /// succeed without touching Redis; SADDs are chunked).
  pub async fn add_crawl_job_ids(&self, id: &str, job_ids: &[String]) -> Result<(), QueueError> {
    if job_ids.is_empty() {
      return Ok(());
    }
    let mut pipe = redis::pipe();
    for suffix in ["jobs", "jobs_qualified"] {
      for chunk in job_ids.chunks(REDIS_COMMAND_ARG_CHUNK_SIZE) {
        pipe.cmd("SADD").arg(key(id, suffix)).arg(chunk);
      }
      pipe
        .cmd("EXPIRE")
        .arg(key(id, suffix))
        .arg(CRAWL_TTL_SECONDS);
    }
    tracing::debug!(
      crawl_id = id,
      job_count = job_ids.len(),
      "Adding crawl jobs to Redis"
    );
    let _: Vec<i64> = self
      .exec_with_retries("crawl-redis.addCrawlJobs", &pipe)
      .await?;
    Ok(())
  }

  /// Tracks a sitemap-parse job under `crawl:{id}:sitemap_jobs`. Ported from
  /// the sitemap kickoff in `services/worker/scrape-worker.ts`.
  pub async fn add_sitemap_job_id(&self, id: &str, job_id: &str) -> Result<(), QueueError> {
    let mut pipe = redis::pipe();
    pipe.cmd("SADD").arg(key(id, "sitemap_jobs")).arg(job_id);
    pipe
      .cmd("EXPIRE")
      .arg(key(id, "sitemap_jobs"))
      .arg(CRAWL_TTL_SECONDS);
    let _: Vec<i64> = self
      .exec_with_retries("crawl-redis.addSitemapJob", &pipe)
      .await?;
    Ok(())
  }

  /// Marks a sitemap-parse job done under `crawl:{id}:sitemap_jobs_done`.
  /// Ported from `services/worker/scrape-worker.ts`.
  pub async fn add_sitemap_job_done(&self, id: &str, job_id: &str) -> Result<(), QueueError> {
    let mut pipe = redis::pipe();
    pipe
      .cmd("SADD")
      .arg(key(id, "sitemap_jobs_done"))
      .arg(job_id);
    pipe
      .cmd("EXPIRE")
      .arg(key(id, "sitemap_jobs_done"))
      .arg(CRAWL_TTL_SECONDS);
    let _: Vec<i64> = self
      .exec_with_retries("crawl-redis.addSitemapJobDone", &pipe)
      .await?;
    Ok(())
  }

  /// Marks a job done: adds it to `crawl:{id}:jobs_done`, advances the
  /// crawl's `last_job_done_at` high-water mark (via the set-if-greater
  /// script) and, on success, adds it to the
  /// `crawl:{id}:jobs_donez_ordered` finish-order index (removed on
  /// failure). The whole idempotent pipeline is retried — callers invoke
  /// this on both the success and failure paths of a scrape job, so a throw
  /// from the success path would cascade into the failure path and misreport
  /// a finished scrape. Ported from `addCrawlJobDone` in `crawl-redis.ts`.
  pub async fn add_crawl_job_done(
    &self,
    id: &str,
    job_id: &str,
    success: bool,
  ) -> Result<(), QueueError> {
    let now = now_ms();
    let mut pipe = redis::pipe();
    // Completion membership and ordering must become visible together. A
    // worker dying between separate commands can otherwise hide a document
    // from completed crawl results forever.
    pipe.atomic();
    pipe.cmd("SADD").arg(key(id, "jobs_done")).arg(job_id);
    pipe
      .cmd("EXPIRE")
      .arg(key(id, "jobs_done"))
      .arg(CRAWL_TTL_SECONDS);
    pipe
      .cmd("EVAL")
      .arg(SET_IF_GREATER_SCRIPT)
      .arg(1)
      .arg(key(id, "last_job_done_at"))
      .arg(now)
      .arg(CRAWL_TTL_SECONDS);
    if success {
      pipe
        .cmd("ZADD")
        .arg(key(id, "jobs_donez_ordered"))
        .arg("NX")
        .arg(now)
        .arg(job_id);
    } else {
      // in case it's already been pushed, make sure it's removed
      pipe
        .cmd("ZREM")
        .arg(key(id, "jobs_donez_ordered"))
        .arg(job_id);
    }
    pipe
      .cmd("EXPIRE")
      .arg(key(id, "jobs_donez_ordered"))
      .arg(CRAWL_TTL_SECONDS);
    tracing::debug!(
      crawl_id = id,
      job_id,
      success,
      "Adding done crawl job to Redis"
    );
    let _: Vec<i64> = self
      .exec_with_retries("crawl-redis.addCrawlJobDone", &pipe)
      .await?;
    Ok(())
  }

  /// All tracked job ids (`SMEMBERS crawl:{id}:jobs`), ported from
  /// `getCrawlJobs`.
  pub async fn get_crawl_job_ids(&self, id: &str) -> Result<Vec<String>, QueueError> {
    let mut cmd = redis::cmd("SMEMBERS");
    cmd.arg(key(id, "jobs"));
    self.exec(&mut cmd).await
  }

  /// Alias of [`CrawlStore::get_crawl_job_ids`], matching the
  /// `getCrawlJobs` name of the original and the port contract.
  pub async fn get_crawl_jobs(&self, id: &str) -> Result<Vec<String>, QueueError> {
    self.get_crawl_job_ids(id).await
  }

  /// How many job ids are tracked (`SCARD crawl:{id}:jobs`).
  pub async fn get_crawl_job_count(&self, id: &str) -> Result<i64, QueueError> {
    let mut cmd = redis::cmd("SCARD");
    cmd.arg(key(id, "jobs"));
    self.exec(&mut cmd).await
  }

  /// How many qualified job ids are tracked
  /// (`SCARD crawl:{id}:jobs_qualified`), ported from
  /// `getCrawlQualifiedJobCount`.
  pub async fn get_crawl_qualified_job_count(&self, id: &str) -> Result<i64, QueueError> {
    let mut cmd = redis::cmd("SCARD");
    cmd.arg(key(id, "jobs_qualified"));
    self.exec(&mut cmd).await
  }

  /// How many jobs reported done, of any outcome
  /// (`SCARD crawl:{id}:jobs_done`).
  pub async fn get_crawl_done_count(&self, id: &str) -> Result<i64, QueueError> {
    let mut cmd = redis::cmd("SCARD");
    cmd.arg(key(id, "jobs_done"));
    self.exec(&mut cmd).await
  }

  /// The successfully finished job ids in finish order, ported from
  /// `getDoneJobsOrdered` (`ZRANGE crawl:{id}:jobs_donez_ordered`, TTL
  /// refreshed first).
  pub async fn get_crawl_done_ids(&self, id: &str) -> Result<Vec<String>, QueueError> {
    self.get_done_jobs_ordered(id, 0, -1).await
  }

  /// Successfully finished job ids in finish order, paged, ported from
  /// `getDoneJobsOrdered(id, start, end)`.
  pub async fn get_done_jobs_ordered(
    &self,
    id: &str,
    start: isize,
    end: isize,
  ) -> Result<Vec<String>, QueueError> {
    let mut expire = redis::cmd("EXPIRE");
    expire
      .arg(key(id, "jobs_donez_ordered"))
      .arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut expire).await?;
    let mut cmd = redis::cmd("ZRANGE");
    cmd.arg(key(id, "jobs_donez_ordered")).arg(start).arg(end);
    self.exec(&mut cmd).await
  }

  /// Successfully finished job ids up to a finish timestamp, paged, ported
  /// from `getDoneJobsOrderedUntil` (`ZRANGEBYSCORE … LIMIT start count`).
  pub async fn get_done_jobs_ordered_until(
    &self,
    id: &str,
    until: i64,
    start: isize,
    count: isize,
  ) -> Result<Vec<String>, QueueError> {
    let mut expire = redis::cmd("EXPIRE");
    expire
      .arg(key(id, "jobs_donez_ordered"))
      .arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut expire).await?;
    let mut cmd = redis::cmd("ZRANGEBYSCORE");
    cmd
      .arg(key(id, "jobs_donez_ordered"))
      .arg("-inf")
      .arg(until)
      .arg("LIMIT")
      .arg(start)
      .arg(count);
    self.exec(&mut cmd).await
  }

  /// How many jobs finished successfully up to a timestamp, ported from
  /// `getDoneJobsOrderedLength` (`ZCOUNT`, default bound +∞).
  pub async fn get_done_jobs_ordered_length(
    &self,
    id: &str,
    until: i64,
  ) -> Result<i64, QueueError> {
    let mut expire = redis::cmd("EXPIRE");
    expire
      .arg(key(id, "jobs_donez_ordered"))
      .arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut expire).await?;
    let mut cmd = redis::cmd("ZCOUNT");
    cmd
      .arg(key(id, "jobs_donez_ordered"))
      .arg("-inf")
      .arg(until);
    self.exec(&mut cmd).await
  }

  /// Finish time of the latest done job, failed jobs included. Crawls that
  /// started before `last_job_done_at` existed only have the
  /// successful-job timestamps, so this takes the later of the two. Ported
  /// from `getLastDoneJobTimestamp`.
  pub async fn get_last_done_job_timestamp(&self, id: &str) -> Result<Option<i64>, QueueError> {
    let mut expire_pipe = redis::pipe();
    expire_pipe
      .cmd("EXPIRE")
      .arg(key(id, "jobs_donez_ordered"))
      .arg(CRAWL_TTL_SECONDS);
    expire_pipe
      .cmd("EXPIRE")
      .arg(key(id, "last_job_done_at"))
      .arg(CRAWL_TTL_SECONDS);
    let _: Vec<i64> = self
      .exec_with_retries("crawl-redis.getLastDoneJobTimestamp", &expire_pipe)
      .await?;

    let last_any: Option<String> = {
      let mut cmd = redis::cmd("GET");
      cmd.arg(key(id, "last_job_done_at"));
      self.exec(&mut cmd).await?
    };
    let last_success: Vec<String> = {
      let mut cmd = redis::cmd("ZRANGE");
      cmd
        .arg(key(id, "jobs_donez_ordered"))
        .arg(-1)
        .arg(-1)
        .arg("WITHSCORES");
      self.exec(&mut cmd).await?
    };

    // The ZRANGE reply is a flat [member, score] array like ioredis returns;
    // the score is the second element.
    let candidates = [
      last_any.and_then(|value| value.parse::<i64>().ok()),
      last_success
        .get(1)
        .and_then(|value| value.parse::<i64>().ok()),
    ];
    Ok(candidates.into_iter().flatten().max())
  }

  /// Marks the crawl's kickoff phase finished
  /// (`SET crawl:{id}:kickoff:finish "yes" EX`), ported from
  /// `finishCrawlKickoff`.
  pub async fn finish_crawl_kickoff(&self, id: &str) -> Result<(), QueueError> {
    let mut cmd = redis::cmd("SET");
    cmd
      .arg(key(id, "kickoff:finish"))
      .arg("yes")
      .arg("EX")
      .arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut cmd).await?;
    Ok(())
  }

  /// Whether the kickoff phase finished and every sitemap job reported done,
  /// ported from `isCrawlKickoffFinished` (`GET crawl:{id}:kickoff:finish`
  /// plus the sitemap job-set comparison).
  pub async fn is_crawl_kickoff_finished(&self, id: &str) -> Result<bool, QueueError> {
    let mut expire = redis::cmd("EXPIRE");
    expire.arg(key(id, "kickoff:finish")).arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut expire).await?;
    let finished: Option<String> = {
      let mut cmd = redis::cmd("GET");
      cmd.arg(key(id, "kickoff:finish"));
      self.exec(&mut cmd).await?
    };
    if finished.is_none() {
      return Ok(false);
    }
    let done: i64 = {
      let mut cmd = redis::cmd("SCARD");
      cmd.arg(key(id, "sitemap_jobs_done"));
      self.exec(&mut cmd).await?
    };
    let total: i64 = {
      let mut cmd = redis::cmd("SCARD");
      cmd.arg(key(id, "sitemap_jobs"));
      self.exec(&mut cmd).await?
    };
    Ok(done == total)
  }

  /// Records a kickoff-phase error (`crawl:{id}:error`), ported from
  /// `setCrawlError` — the crawl status endpoint surfaces it when a crawl
  /// failed during setup.
  pub async fn set_crawl_error(&self, id: &str, error: &str) -> Result<(), QueueError> {
    let mut cmd = redis::cmd("SET");
    cmd
      .arg(key(id, "error"))
      .arg(error)
      .arg("EX")
      .arg(CRAWL_TTL_SECONDS);
    let _: () = self.exec(&mut cmd).await?;
    Ok(())
  }

  /// The recorded kickoff-phase error, ported from `getCrawlError`.
  pub async fn get_crawl_error(&self, id: &str) -> Result<Option<String>, QueueError> {
    let mut cmd = redis::cmd("GET");
    cmd.arg(key(id, "error"));
    self.exec(&mut cmd).await
  }

  /// Marks the crawl finished (`crawl:{id}:finish`) and clears the visited
  /// sets and threat bookkeeping to save memory. Returns whether this caller
  /// is the one that finished it, so the completion webhook fires once even
  /// with several workers. Ported from `finishCrawl` in `crawl-redis.ts`.
  pub async fn finish_crawl(&self, id: &str) -> Result<bool, QueueError> {
    let mut claim = redis::cmd("SET");
    claim
      .arg(key(id, "finish"))
      .arg("yes")
      .arg("NX")
      .arg("EX")
      .arg(CRAWL_TTL_SECONDS);
    let claimed: Option<String> = self.exec(&mut claim).await?;
    if claimed.is_none() {
      return Ok(false);
    }
    let mut pipe = redis::pipe();
    for suffix in ["visited", "visited_unique", "threat_blocked"] {
      pipe.cmd("DEL").arg(key(id, suffix));
    }
    tracing::debug!(crawl_id = id, "Marking crawl as finished.");
    // The crawl is finished either way; leftovers expire on their own.
    if let Err(error) = self
      .exec_with_retries::<Vec<i64>>("crawl-redis.finishCrawl", &pipe)
      .await
    {
      tracing::warn!(%error, crawl_id = id, "Failed to clear finished crawl state");
    }
    Ok(true)
  }

  /// Clears the finish marker when URLs are appended to a finished batch, so
  /// its status and completion event cover the new pages.
  pub async fn reopen_crawl(&self, id: &str) -> Result<(), QueueError> {
    let mut cmd = redis::cmd("DEL");
    cmd.arg(key(id, "finish"));
    let _: i64 = self.exec(&mut cmd).await?;
    Ok(())
  }

  /// Remembers when the team's last scrape succeeded, for a day. Read by
  /// `GET /v2/team/queue-status`; a failure is only logged.
  pub fn record_most_recent_success<'a>(
    &'a self,
    team_id: &'a str,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
      let mut cmd = redis::cmd("SET");
      cmd
        .arg(format!("most-recent-success:{team_id}"))
        .arg(Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .arg("EX")
        .arg(CRAWL_TTL_SECONDS);
      if let Err(error) = self.exec::<()>(&mut cmd).await {
        tracing::warn!(%error, "Failed to set most recent success");
      }
    })
  }

  /// Returns a canonical UTC timestamp, including timestamps from older
  /// deployments that stored milliseconds since the Unix epoch.
  pub async fn most_recent_success(&self, team_id: &str) -> Result<Option<String>, QueueError> {
    let mut cmd = redis::cmd("GET");
    cmd.arg(format!("most-recent-success:{team_id}"));
    let raw: Option<String> = self.exec(&mut cmd).await?;
    Ok(raw.and_then(|value| {
      let time = if let Ok(ms) = value.parse::<i64>() {
        chrono::DateTime::from_timestamp_millis(ms)?
      } else {
        chrono::DateTime::parse_from_rfc3339(&value)
          .ok()?
          .with_timezone(&Utc)
      };
      Some(time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    }))
  }

  /// Lists the crawl for the worker's completion sweep.
  pub async fn track_active_crawl(&self, id: &str) -> Result<(), QueueError> {
    let mut cmd = redis::cmd("SADD");
    cmd.arg(ACTIVE_CRAWLS_KEY).arg(id);
    let _: i64 = self.exec(&mut cmd).await?;
    Ok(())
  }

  /// Takes a finished or expired crawl off the completion sweep.
  pub async fn untrack_active_crawl(&self, id: &str) -> Result<(), QueueError> {
    let mut cmd = redis::cmd("SREM");
    cmd.arg(ACTIVE_CRAWLS_KEY).arg(id);
    let _: i64 = self.exec(&mut cmd).await?;
    Ok(())
  }

  /// Every crawl and batch that has not finished yet.
  pub async fn active_crawls(&self) -> Result<Vec<String>, QueueError> {
    let mut cmd = redis::cmd("SMEMBERS");
    cmd.arg(ACTIVE_CRAWLS_KEY);
    self.exec(&mut cmd).await
  }

  /// Tracked page jobs that have not reported done.
  pub async fn unfinished_job_ids(&self, id: &str) -> Result<Vec<String>, QueueError> {
    let mut cmd = redis::cmd("SDIFF");
    cmd.arg(key(id, "jobs")).arg(key(id, "jobs_done"));
    self.exec(&mut cmd).await
  }

  /// Tracked sitemap jobs that have not reported done.
  pub async fn unfinished_sitemap_job_ids(&self, id: &str) -> Result<Vec<String>, QueueError> {
    let mut cmd = redis::cmd("SDIFF");
    cmd
      .arg(key(id, "sitemap_jobs"))
      .arg(key(id, "sitemap_jobs_done"));
    self.exec(&mut cmd).await
  }

  /// Whether the crawl's finish marker exists, ported from
  /// `isCrawlFinishMarked`.
  pub async fn is_crawl_finish_marked(&self, id: &str) -> Result<bool, QueueError> {
    let exists: i64 = {
      let mut cmd = redis::cmd("EXISTS");
      cmd.arg(key(id, "finish"));
      self.exec(&mut cmd).await?
    };
    Ok(exists == 1)
  }

  /// Whether the kickoff phase ended and every tracked job reported done.
  /// Compares the sets, not their sizes: a done id that was never tracked
  /// must not stand in for one that is still running.
  pub async fn is_crawl_complete(&self, id: &str) -> Result<bool, QueueError> {
    if !self.is_crawl_kickoff_finished(id).await? {
      return Ok(false);
    }
    // The cheap counts rule out most polls of a large running crawl.
    if self.get_crawl_done_count(id).await? < self.get_crawl_job_count(id).await? {
      return Ok(false);
    }
    Ok(self.unfinished_job_ids(id).await?.is_empty())
  }

  /// Locks a URL into the crawl's visited set: returns `true` when this
  /// caller was the first to discover the URL (and should queue it), and
  /// `false` when it was already visited or the crawl's page limit was
  /// reached. With `deduplicateSimilarURLs` the lock targets the first
  /// spelling permutation, collapsing `www.`/`http(s)`/`index.html`
  /// variants into one entry. Ported from `lockURL` in `crawl-redis.ts`,
  /// including the three-attempt pipeline retries and the visited_unique
  /// rollback on failure.
  pub async fn lock_url(&self, id: &str, sc: &StoredCrawl, url: &str) -> Result<bool, QueueError> {
    let normalized = normalize_url(url, sc)?;

    let limit = sc
      .crawler_options
      .as_ref()
      .and_then(|options| options.limit);
    if let Some(limit) = limit {
      let visited_unique = self.visited_unique_count(id).await?;
      if visited_unique >= i64::from(limit) {
        return Ok(false);
      }
    }

    let lock_target = if sc
      .crawler_options
      .as_ref()
      .and_then(|o| o.deduplicate_similar_urls)
      == Some(true)
    {
      let parsed = Url::parse(&normalized)
        .map_err(|error| QueueError::InvalidUrl(format!("{normalized}: {error}")))?;
      generate_url_permutations(&parsed)
        .first()
        .map(|url| url.to_string())
        .unwrap_or(normalized.clone())
    } else {
      normalized.clone()
    };

    // The commands are idempotent, so retry the pipeline on failure: the
    // SADD may land before a failing command and giving up would leave the
    // URL marked visited without being queued.
    let mut pipe = redis::pipe();
    pipe.cmd("SADD").arg(key(id, "visited")).arg(&lock_target);
    pipe
      .cmd("EXPIRE")
      .arg(key(id, "visited"))
      .arg(CRAWL_TTL_SECONDS);
    let results: Vec<i64> = self.exec_with_retries("crawl-redis.lockURL", &pipe).await?;
    let saw_new_lock = results.first() == Some(&1);

    if saw_new_lock {
      // The visited SADD has already landed, so a caller retry would skip
      // this URL as already-visited and it would be lost from the crawl.
      // The visited_unique bookkeeping is idempotent — retry it before
      // exposing the failure.
      let mut unique_pipe = redis::pipe();
      unique_pipe
        .cmd("SADD")
        .arg(key(id, "visited_unique"))
        .arg(&normalized);
      unique_pipe
        .cmd("EXPIRE")
        .arg(key(id, "visited_unique"))
        .arg(CRAWL_TTL_SECONDS);
      unique_pipe.cmd("SCARD").arg(key(id, "visited_unique"));
      let counted = self
        .exec_with_retries::<Vec<i64>>("crawl-redis.lockURL.unique", &unique_pipe)
        .await;
      // Pages and sitemaps claim URLs at the same time, so the check above
      // can pass for several of them at once. Whoever went over steps back.
      let over_limit = counted.as_ref().is_ok_and(|replies| {
        let unique = replies.last().copied().unwrap_or(0);
        limit.is_some_and(|limit| unique > i64::from(limit))
      });
      if counted.is_err() || over_limit {
        // Roll back the locks we just acquired so a caller retry can re-lock
        // and queue this URL instead of skipping it as already-visited.
        let mut rollback = redis::pipe();
        rollback
          .cmd("SREM")
          .arg(key(id, "visited"))
          .arg(&lock_target);
        rollback
          .cmd("SREM")
          .arg(key(id, "visited_unique"))
          .arg(&normalized);
        if let Err(rollback_error) = self
          .exec_with_retries::<Vec<i64>>("crawl-redis.lockURL.rollback", &rollback)
          .await
        {
          tracing::error!(%rollback_error, "Failed to roll back URL lock");
        }
        return counted.map(|_| false);
      }
    }

    Ok(saw_new_lock)
  }

  /// Locks many URLs at once without a per-URL limit check (only use when
  /// the limit was checked beforehand, e.g. with sitemap jobs). Returns
  /// whether every URL was newly locked — under-counts are possible after a
  /// partially-landed retry, like the original's note. Ported from
  /// `lockURLs` in `crawl-redis.ts`.
  pub async fn lock_urls(
    &self,
    id: &str,
    sc: &StoredCrawl,
    urls: &[String],
  ) -> Result<bool, QueueError> {
    if urls.is_empty() {
      return Ok(true);
    }
    let normalized: Vec<String> = urls
      .iter()
      .map(|url| normalize_url(url, sc))
      .collect::<Result<Vec<_>, _>>()?;
    tracing::debug!(url_count = normalized.len(), "Locking URLs");

    let visited_targets: Vec<String> = if sc
      .crawler_options
      .as_ref()
      .and_then(|o| o.deduplicate_similar_urls)
      == Some(true)
    {
      tracing::debug!("Adding URL permutations");
      normalized
        .iter()
        .map(|url| {
          let parsed =
            Url::parse(url).map_err(|error| QueueError::InvalidUrl(format!("{url}: {error}")))?;
          Ok::<String, QueueError>(
            generate_url_permutations(&parsed)
              .first()
              .map(|url| url.to_string())
              .unwrap_or_else(|| url.clone()),
          )
        })
        .collect::<Result<Vec<_>, _>>()?
    } else {
      normalized.clone()
    };

    let mut pipe = redis::pipe();
    for chunk in normalized.chunks(REDIS_COMMAND_ARG_CHUNK_SIZE) {
      pipe.cmd("SADD").arg(key(id, "visited_unique")).arg(chunk);
    }
    pipe
      .cmd("EXPIRE")
      .arg(key(id, "visited_unique"))
      .arg(CRAWL_TTL_SECONDS);
    // Remember where the visited SADDs start so their results can be summed
    // like the original's `visitedChunkStartIndexes`.
    let mut visited_sadd_indexes: Vec<usize> = Vec::new();
    for chunk in visited_targets.chunks(REDIS_COMMAND_ARG_CHUNK_SIZE) {
      visited_sadd_indexes.push(pipe.len());
      pipe.cmd("SADD").arg(key(id, "visited")).arg(chunk);
    }
    pipe
      .cmd("EXPIRE")
      .arg(key(id, "visited"))
      .arg(CRAWL_TTL_SECONDS);

    let results: Vec<i64> = self
      .exec_with_retries("crawl-redis.lockURLs", &pipe)
      .await?;
    let sadd_total = visited_sadd_indexes
      .iter()
      .filter_map(|index| results.get(*index))
      .fold(0i64, |total, count| total.saturating_add(*count));
    let res = sadd_total == i64::try_from(normalized.len()).unwrap_or(i64::MAX);
    tracing::debug!(res, "lockURLs final result");
    Ok(res)
  }

  /// Locks jobs' URLs one at a time, honoring the crawl's page limit and
  /// returning only the jobs whose URLs were newly locked. Ported from
  /// `lockURLsIndividually` in `crawl-redis.ts` (the zero-data-retention
  /// logger-suppression parameter is not ported — self-host logs no URLs).
  pub async fn lock_urls_individually(
    &self,
    id: &str,
    sc: &StoredCrawl,
    jobs: &[CrawlJobRef],
  ) -> Result<Vec<CrawlJobRef>, QueueError> {
    let mut out = Vec::new();
    if jobs.is_empty() {
      return Ok(out);
    }

    let limit = sc
      .crawler_options
      .as_ref()
      .and_then(|options| options.limit);
    let mut remaining: i64 = match limit {
      Some(limit) => i64::from(limit).saturating_sub(self.visited_unique_count(id).await?),
      None => i64::MAX,
    };
    if remaining <= 0 {
      return Ok(out);
    }

    for job in jobs {
      if remaining <= 0 && limit.is_some() {
        remaining = match limit {
          Some(limit) => i64::from(limit).saturating_sub(self.visited_unique_count(id).await?),
          None => i64::MAX,
        };
        if remaining <= 0 {
          break;
        }
      }
      if self.lock_url(id, sc, &job.url).await? {
        out.push(job.clone());
        remaining = remaining.saturating_sub(1);
      }
    }

    Ok(out)
  }

  /// `SCARD crawl:{id}:visited_unique` — the crawl's page-budget counter.
  async fn visited_unique_count(&self, id: &str) -> Result<i64, QueueError> {
    let mut cmd = redis::cmd("SCARD");
    cmd.arg(key(id, "visited_unique"));
    self.exec(&mut cmd).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn parse(url: &str) -> Url {
    Url::parse(url).expect("test url parses")
  }

  fn hrefs(urls: &[Url]) -> Vec<String> {
    urls.iter().map(|url| url.to_string()).collect()
  }

  #[test]
  fn normalize_url_only_hostname_matches_the_original() {
    // Ported from lib/canonical-url.test.ts.
    assert_eq!(
      normalize_url_only_hostname("https://www.example.com"),
      "example.com"
    );
    assert_eq!(
      normalize_url_only_hostname("https://example.com"),
      "example.com"
    );
    assert_eq!(
      normalize_url_only_hostname("www.example.com"),
      "example.com"
    );
    assert_eq!(normalize_url_only_hostname("example.com"), "example.com");
    assert_eq!(
      normalize_url_only_hostname("https://www.example.com/path/to/resource"),
      "example.com"
    );
    assert_eq!(
      normalize_url_only_hostname("not a valid url"),
      "not a valid url"
    );
    assert_eq!(
      normalize_url_only_hostname("https://blog.example.com"),
      "blog.example.com"
    );
    assert_eq!(
      normalize_url_only_hostname("https://dev.blog.example.com"),
      "dev.blog.example.com"
    );
  }

  #[test]
  fn generates_permutations_correctly() {
    // Ported from lib/crawl-redis.test.ts: every spelling of the bare
    // domain produces the same twelve permutations.
    let expected = [
      "https://firecrawl.dev/",
      "https://firecrawl.dev/index.html",
      "https://firecrawl.dev/index.php",
      "https://www.firecrawl.dev/",
      "https://www.firecrawl.dev/index.html",
      "https://www.firecrawl.dev/index.php",
      "http://firecrawl.dev/",
      "http://firecrawl.dev/index.html",
      "http://firecrawl.dev/index.php",
      "http://www.firecrawl.dev/",
      "http://www.firecrawl.dev/index.html",
      "http://www.firecrawl.dev/index.php",
    ];
    for base in [
      "https://firecrawl.dev",
      "http://firecrawl.dev",
      "https://www.firecrawl.dev",
      "http://www.firecrawl.dev",
    ] {
      let produced = hrefs(&generate_url_permutations(&parse(base)));
      assert_eq!(produced.len(), 12, "expected 12 permutations for {base}");
      for href in expected {
        assert!(
          produced.contains(&href.to_string()),
          "missing {href} for {base}"
        );
      }
    }
  }

  #[test]
  fn any_permutation_of_a_url_produces_the_same_permutations() {
    // Ported from lib/permu-refactor.test.ts (a representative cut of its
    // URL corpus): content, length and order must be stable.
    let urls = [
      "http://www.example.com/index.html",
      "https://subdomain.test.co.uk/path/to/resource?id=123&name=test",
      "https://api.github.com/users/john-doe/repos?sort=created&direction=desc",
      "https://en.wikipedia.org/wiki/URL#History",
      "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLx123&index=5",
      "https://subdomain1.subdomain2.example.com/path/index.html?param1=value1&param2=value2",
      "https://www.example.com/index.php?id=123&action=view&session=abc123def456",
      "http://localhost/api/v1/users",
      "http://example.com/path/../another/path/file.html",
      "http://example.net/~user/public_html/index.html",
      "https://www.reddit.com/r/programming/comments/abc123/title_of_post/?sort=top",
      "http://example.org/path/to/deeply/nested/resource/index.html",
    ];
    for url in urls {
      let permutations = generate_url_permutations(&parse(url));
      assert!(!permutations.is_empty(), "no permutations for {url}");
      for base in &permutations {
        let regenerated = generate_url_permutations(base);
        assert_eq!(
          regenerated.len(),
          permutations.len(),
          "permutation count drift for {url} / {base}"
        );
        for (left, right) in regenerated.iter().zip(permutations.iter()) {
          assert_eq!(left.to_string(), right.to_string(), "order drift for {url}");
        }
      }
    }
  }

  #[test]
  fn permutations_of_significantly_different_urls_do_not_overlap() {
    let left = hrefs(&generate_url_permutations(&parse("https://firecrawl.dev")));
    let right = hrefs(&generate_url_permutations(&parse(
      "https://example.com/docs",
    )));
    for href in left {
      assert!(!right.contains(&href), "unexpected overlap: {href}");
    }
  }

  #[test]
  fn normalize_url_strips_fragments_unless_hash_routes() {
    let sc = StoredCrawl::default();
    assert_eq!(
      normalize_url("https://firecrawl.dev/#/docs", &sc).expect("normalize"),
      "https://firecrawl.dev/#/docs"
    );
    assert_eq!(
      normalize_url("https://firecrawl.dev/#!/docs", &sc).expect("normalize"),
      "https://firecrawl.dev/#!/docs"
    );
    assert_eq!(
      normalize_url("https://firecrawl.dev/page#section", &sc).expect("normalize"),
      "https://firecrawl.dev/page"
    );
    assert_eq!(
      normalize_url("https://firecrawl.dev/page#", &sc).expect("normalize"),
      "https://firecrawl.dev/page"
    );
    assert_eq!(
      normalize_url("https://firecrawl.dev/page#x", &sc).expect("normalize"),
      "https://firecrawl.dev/page"
    );
  }

  #[test]
  fn normalize_url_strips_query_parameters_when_asked() {
    let mut sc = StoredCrawl {
      crawler_options: Some(JobCrawlerOptions {
        ignore_query_parameters: Some(true),
        ..JobCrawlerOptions::default()
      }),
      ..Default::default()
    };
    assert_eq!(
      normalize_url("https://firecrawl.dev/page?utm=1", &sc).expect("normalize"),
      "https://firecrawl.dev/page"
    );
    sc.crawler_options = Some(JobCrawlerOptions::default());
    assert_eq!(
      normalize_url("https://firecrawl.dev/page?utm=1", &sc).expect("normalize"),
      "https://firecrawl.dev/page?utm=1"
    );
  }

  #[test]
  fn normalize_url_rejects_invalid_urls() {
    let sc = StoredCrawl::default();
    assert!(normalize_url("not a url", &sc).is_err());
  }

  #[test]
  fn stored_crawl_round_trips_the_original_document_shape() {
    let raw = r#"{
      "originUrl": "https://firecrawl.dev",
      "crawlerOptions": {
        "includes": ["/blog"],
        "excludes": [],
        "maxDepth": 9999,
        "limit": 50,
        "allowBackwardCrawling": false,
        "allowExternalContentLinks": false,
        "allowSubdomains": false,
        "ignoreRobotsTxt": false,
        "ignoreSitemap": false,
        "sitemapOnly": false,
        "deduplicateSimilarURLs": true,
        "ignoreQueryParameters": false,
        "regexOnFullURL": false,
        "currentDiscoveryDepth": 0,
        "delay": 2
      },
      "scrapeOptions": { "formats": ["markdown", "html"] },
      "internalOptions": { "teamId": "team-1", "disableSmartWaitCache": true },
      "team_id": "team-1",
      "createdAt": 1712345678901,
      "v1": true,
      "webhook": "https://example.com/hook",
      "origin": "api"
    }"#;
    let crawl: StoredCrawl = serde_json::from_str(raw).expect("parse stored crawl");
    assert_eq!(crawl.origin_url.as_deref(), Some("https://firecrawl.dev"));
    assert_eq!(crawl.team_id, "team-1");
    assert_eq!(crawl.created_at, Some(1_712_345_678_901));
    assert_eq!(crawl.v1, Some(true));
    let options = crawl.crawler_options.as_ref().expect("crawler options");
    assert_eq!(options.max_depth, Some(9999));
    assert_eq!(options.limit, Some(50));
    assert!(options.deduplicate_similar_urls.unwrap_or(false));
    assert_eq!(options.delay_seconds(), Some(2.0));
    assert_eq!(crawl.internal_options.team_id, "team-1");
    assert!(crawl.internal_options.disable_smart_wait_cache);
    assert_eq!(
      crawl.webhook.as_ref().map(|w| w.url.as_str()),
      Some("https://example.com/hook")
    );

    let serialized = serde_json::to_value(&crawl).expect("serialize stored crawl");
    let object = serialized.as_object().expect("object");
    assert!(object.contains_key("originUrl"));
    assert!(object.contains_key("crawlerOptions"));
    assert!(object.contains_key("internalOptions"));
    assert!(object.contains_key("team_id"));
    assert!(object.contains_key("createdAt"));
  }

  #[test]
  fn stored_crawl_tolerates_legacy_nulls() {
    let raw = r#"{
      "team_id": "team-1",
      "crawlerOptions": null,
      "scrapeOptions": null,
      "internalOptions": null,
      "createdAt": null
    }"#;
    let crawl: StoredCrawl = serde_json::from_str(raw).expect("parse legacy crawl");
    assert!(crawl.crawler_options.is_none());
    assert_eq!(crawl.scrape_options, ScrapeOptions::default());
    assert_eq!(crawl.internal_options, ScrapeJobInternal::default());
    assert_eq!(crawl.created_at, None);
  }

  #[test]
  fn crawl_job_ref_round_trips() {
    let job = CrawlJobRef {
      id: "job-1".to_string(),
      url: "https://firecrawl.dev".to_string(),
    };
    let json = serde_json::to_string(&job).expect("serialize ref");
    let back: CrawlJobRef = serde_json::from_str(&json).expect("parse ref");
    assert_eq!(back, job);
  }

  #[test]
  fn retry_constants_match_the_original() {
    assert_eq!(CRAWL_TTL_SECONDS, 24 * 60 * 60);
    assert_eq!(RETRY_ATTEMPTS, 3);
    assert_eq!(RETRY_BASE_DELAY_MS, 50);
    assert_eq!(REDIS_COMMAND_ARG_CHUNK_SIZE, 16_000);
    // The backoff is `50 * 2 ** attempt` for attempts 1 and 2.
    assert_eq!(50u64.checked_shl(1), Some(100));
    assert_eq!(50u64.checked_shl(2), Some(200));
  }
}

#[cfg(all(test, feature = "integration"))]
mod integration_tests {
  use super::*;
  use crate::job::{JobMode, ScrapeJobData};

  fn config() -> Config {
    let mut config = Config::from_env();
    if config.redis_url.is_none() {
      config.redis_url = Some("redis://127.0.0.1:6379".to_string());
    }
    config
  }

  fn stored_crawl(limit: Option<u32>, dedupe: bool) -> StoredCrawl {
    StoredCrawl {
      origin_url: Some("https://firecrawl.dev".to_string()),
      crawler_options: Some(JobCrawlerOptions {
        limit,
        deduplicate_similar_urls: Some(dedupe),
        ..JobCrawlerOptions::default()
      }),
      team_id: "team-integration".to_string(),
      created_at: Some(now_ms()),
      ..StoredCrawl::default()
    }
  }

  fn unique_id() -> String {
    uuid::Uuid::new_v4().to_string()
  }

  #[tokio::test]
  async fn integration_last_success_is_per_team_and_canonical() -> Result<(), QueueError> {
    let store = CrawlStore::connect(&config()).await?;
    let left = unique_id();
    let right = unique_id();
    assert_eq!(store.most_recent_success(&left).await?, None);
    for (raw, expected) in [
      ("1735689600000", Some("2025-01-01T00:00:00.000Z")),
      (
        "2024-12-31T19:00:00-05:00",
        Some("2025-01-01T00:00:00.000Z"),
      ),
      ("corrupt", None),
    ] {
      let mut cmd = redis::cmd("SET");
      cmd
        .arg(format!("most-recent-success:{left}"))
        .arg(raw)
        .arg("EX")
        .arg(60);
      store.exec::<()>(&mut cmd).await?;
      assert_eq!(store.most_recent_success(&left).await?.as_deref(), expected);
      assert_eq!(store.most_recent_success(&right).await?, None);
    }
    store.record_most_recent_success(&left).await;
    let value = store.most_recent_success(&left).await?;
    assert!(value.as_deref().is_some_and(|date| date.ends_with('Z')));
    assert_eq!(store.most_recent_success(&right).await?, None);
    Ok(())
  }

  #[tokio::test]
  async fn crawl_document_round_trips() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    let sc = stored_crawl(Some(10), true);
    store.save_crawl(&id, &sc).await.expect("save");
    let loaded = store.get_crawl(&id).await.expect("get");
    assert_eq!(loaded, Some(sc));
    assert!(store.get_crawl(&unique_id()).await.expect("get").is_none());

    // update_crawl persists mutations like the original's read-modify-save.
    let mut updated = stored_crawl(Some(10), true);
    updated.cancelled = Some(true);
    store.update_crawl(&id, &updated).await.expect("update");
    let reloaded = store.get_crawl(&id).await.expect("get");
    assert_eq!(reloaded.map(|c| c.cancelled), Some(Some(true)));
  }

  #[tokio::test]
  async fn lock_url_deduplicates_similar_urls() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    let sc = stored_crawl(Some(10), true);
    assert!(
      store
        .lock_url(&id, &sc, "https://firecrawl.dev")
        .await
        .expect("lock")
    );
    // The original's lockTarget is generateURLPermutations(url)[0].href, and
    // the permutation order is [www-first, http-first, index.html-first]
    // (crawl-redis.ts), so EVERY spelling below collapses into the same
    // lock target: http://www.firecrawl.dev/index.html. The scheme-flipped
    // spelling is therefore also a duplicate - matching the original is the
    // point of the permutation scheme.
    assert!(
      !store
        .lock_url(&id, &sc, "https://www.firecrawl.dev")
        .await
        .expect("lock")
    );
    assert!(
      !store
        .lock_url(&id, &sc, "https://firecrawl.dev/index.html")
        .await
        .expect("lock")
    );
    assert!(
      !store
        .lock_url(&id, &sc, "http://firecrawl.dev")
        .await
        .expect("lock")
    );
    // A different path is a distinct lock target.
    assert!(
      store
        .lock_url(&id, &sc, "https://firecrawl.dev/blog")
        .await
        .expect("lock")
    );
  }

  #[test]
  fn lock_target_permutation_order_matches_the_original() {
    // load-bearing invariant: lockURL uses permutations[0], so the order
    // generated by the original (www, then http, then index.html first)
    // must hold or the dedupe target drifts.
    let first =
      generate_url_permutations(&url::Url::parse("https://firecrawl.dev").expect("parse"))
        .first()
        .map(|u| u.to_string());
    assert_eq!(
      first.as_deref(),
      Some("http://www.firecrawl.dev/index.html")
    );
  }

  #[tokio::test]
  async fn lock_url_honors_the_crawl_limit() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    let sc = stored_crawl(Some(1), false);
    assert!(
      store
        .lock_url(&id, &sc, "https://firecrawl.dev")
        .await
        .expect("lock")
    );
    assert!(
      !store
        .lock_url(&id, &sc, "https://firecrawl.dev/blog")
        .await
        .expect("lock")
    );
  }

  #[tokio::test]
  async fn job_bookkeeping_completes_a_crawl() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    assert!(
      !store
        .is_crawl_kickoff_finished(&id)
        .await
        .expect("kickoff check")
    );

    store
      .add_crawl_job_ids(&id, &["job-1".to_string(), "job-2".to_string()])
      .await
      .expect("add jobs");
    assert_eq!(store.get_crawl_job_count(&id).await.expect("count"), 2);
    assert_eq!(
      store
        .get_crawl_qualified_job_count(&id)
        .await
        .expect("count"),
      2
    );
    assert_eq!(store.get_crawl_job_ids(&id).await.expect("ids").len(), 2);

    // Not finished while the kickoff is still running.
    assert!(!store.is_crawl_complete(&id).await.expect("complete"));

    store
      .finish_crawl_kickoff(&id)
      .await
      .expect("finish kickoff");
    assert!(
      store
        .is_crawl_kickoff_finished(&id)
        .await
        .expect("kickoff check")
    );

    assert!(!store.is_crawl_complete(&id).await.expect("complete"));
    store
      .add_crawl_job_done(&id, "job-1", true)
      .await
      .expect("done");
    store
      .add_crawl_job_done(&id, "job-2", false)
      .await
      .expect("done");
    assert_eq!(
      store.get_crawl_done_count(&id).await.expect("done count"),
      2
    );
    // Only the successful job is in the ordered index.
    assert_eq!(
      store.get_crawl_done_ids(&id).await.expect("done ids"),
      vec!["job-1".to_string()]
    );
    assert!(
      store
        .get_last_done_job_timestamp(&id)
        .await
        .expect("ts")
        .is_some()
    );
    assert!(store.is_crawl_complete(&id).await.expect("complete"));

    // Only the first caller finishes the crawl, until it is reopened.
    assert!(store.finish_crawl(&id).await.expect("finish"));
    assert!(
      store
        .is_crawl_finish_marked(&id)
        .await
        .expect("finish marked")
    );
    assert!(!store.finish_crawl(&id).await.expect("finish"));
    store.reopen_crawl(&id).await.expect("reopen");
    assert!(
      !store
        .is_crawl_finish_marked(&id)
        .await
        .expect("finish marked")
    );
  }

  #[tokio::test]
  async fn an_untracked_done_job_does_not_complete_a_crawl() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    store
      .finish_crawl_kickoff(&id)
      .await
      .expect("finish kickoff");
    store
      .add_crawl_job_id(&id, "parent")
      .await
      .expect("add job");
    store
      .add_crawl_job_done(&id, "child", true)
      .await
      .expect("done");
    assert!(!store.is_crawl_complete(&id).await.expect("complete"));
    assert_eq!(
      store.unfinished_job_ids(&id).await.expect("ids"),
      vec!["parent".to_string()]
    );
  }

  #[tokio::test]
  async fn sitemap_job_bookkeeping_gates_kickoff_completion() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    store
      .finish_crawl_kickoff(&id)
      .await
      .expect("finish kickoff");
    // One sitemap job pending: kickoff is not finished.
    store
      .add_sitemap_job_id(&id, "sitemap-1")
      .await
      .expect("add sitemap");
    assert!(!store.is_crawl_kickoff_finished(&id).await.expect("check"));
    store
      .add_sitemap_job_done(&id, "sitemap-1")
      .await
      .expect("sitemap done");
    assert!(store.is_crawl_kickoff_finished(&id).await.expect("check"));
  }

  #[tokio::test]
  async fn lock_urls_individually_returns_only_newly_locked_jobs() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    let sc = stored_crawl(Some(10), false);
    let jobs = [
      CrawlJobRef {
        id: "job-1".to_string(),
        url: "https://firecrawl.dev".to_string(),
      },
      CrawlJobRef {
        id: "job-2".to_string(),
        url: "https://firecrawl.dev/blog".to_string(),
      },
    ];
    let locked = store
      .lock_urls_individually(&id, &sc, &jobs)
      .await
      .expect("lock individually");
    assert_eq!(locked.len(), 2);
    // Re-locking returns nothing.
    let relocked = store
      .lock_urls_individually(&id, &sc, &jobs)
      .await
      .expect("lock individually");
    assert!(relocked.is_empty());
  }

  #[tokio::test]
  async fn errors_and_robots_blocked_round_trip() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    store
      .set_crawl_error(&id, "queue full")
      .await
      .expect("set error");
    assert_eq!(
      store.get_crawl_error(&id).await.expect("get error"),
      Some("queue full".to_string())
    );
    store
      .record_robots_blocked(&id, &["https://firecrawl.dev/admin".to_string()])
      .await
      .expect("record robots");
    assert_eq!(
      store.get_crawl_robots_blocked(&id).await.expect("robots"),
      vec!["https://firecrawl.dev/admin".to_string()]
    );
    assert_eq!(
      store
        .get_crawl_robots_blocked_count(&id)
        .await
        .expect("count"),
      1
    );
  }

  #[tokio::test]
  async fn threat_blocked_records_once_per_crawl() {
    let store = CrawlStore::connect(&config()).await.expect("connect");
    let id = unique_id();
    let decision = serde_json::json!({"verdict": "blocked"});
    assert!(
      store
        .record_threat_blocked(&id, "https://firecrawl.dev/bad", &decision)
        .await
        .expect("record threat")
    );
    assert!(
      !store
        .record_threat_blocked(&id, "https://firecrawl.dev/bad", &decision)
        .await
        .expect("record threat")
    );
  }

  #[tokio::test]
  async fn scrape_job_data_serializes_for_the_queue() {
    // Sanity check tying the store's document to the payload the queue
    // produces — the worker reads both.
    let data = ScrapeJobData {
      mode: JobMode::Kickoff,
      url: "https://firecrawl.dev".to_string(),
      team_id: "team-integration".to_string(),
      crawl_id: Some(unique_id()),
      ..ScrapeJobData::default()
    };
    let json = serde_json::to_string(&data).expect("serialize job");
    assert!(json.contains("\"crawl_kickoff\"") || json.contains("\"mode\":\"kickoff\""));
    let back: ScrapeJobData = serde_json::from_str(&json).expect("parse job");
    assert_eq!(back, data);
  }
}
