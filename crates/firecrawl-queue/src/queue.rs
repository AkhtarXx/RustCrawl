//! BullMQ queue producers, ported from
//! `apps/api/src/services/queue-service.ts` (the queue registry and its
//! BullMQ connections) and `apps/api/src/services/queue-jobs.ts`
//! (`addScrapeJob`, `addScrapeJobs`, `_addScrapeJobToBullMQ` and the
//! crawl-kickoff enqueue paths of the controllers).
//!
//! Queue names follow the port's pinned contract: the original pre-nuq
//! BullMQ names `ScrapeQueue`, `CrawlQueue` and `CrawlStatusQueue`, plus the
//! `"{precrawlQueue}"` registry entry that still exists in the checked-out
//! `queue-service.ts`. Page scrapes go to the scrape queue, crawl-workflow
//! jobs (kickoff, sitemap) to the crawl queue, and the worker spawns one
//! BullMQ worker per queue with `NUM_WORKERS_PER_QUEUE` concurrency.
//!
//! Job ids are uuid v7, like the original's `uuidv7()` in
//! `services/queue-jobs.ts`.

use std::fmt;
use std::sync::Arc;

use bullmq::options::{QueueOptions, RedisConnectionOptions};
use bullmq::queue::BulkJob;
use bullmq::types::{BackoffStrategy, KeepJobs, RemoveOnFinish};
use bullmq::{JobOptions, Queue};
use firecrawl_types::Config;
use uuid::Uuid;

use crate::error::QueueError;
use crate::job::{JobMode, ScrapeJobData};
use crate::priority::DEFAULT_JOB_PRIORITY;

/// The scrape queue: every `single_urls` job — standalone scrapes, crawl
/// pages and batch scrape members. The original's BullMQ name.
pub const SCRAPE_QUEUE_NAME: &str = "ScrapeQueue";

/// The crawl queue: crawl-workflow jobs (kickoff, sitemap). The original's
/// BullMQ name.
pub const CRAWL_QUEUE_NAME: &str = "CrawlQueue";

/// The crawl status queue, kept registered like the original's
/// `CrawlStatusQueue` for status bookkeeping and Bull Board visibility.
pub const CRAWL_STATUS_QUEUE_NAME: &str = "CrawlStatusQueue";

/// The precrawl queue, ported verbatim from the current
/// `services/queue-service.ts` (`precrawlQueueName = "{precrawlQueue}"`).
pub const PRECRAWL_QUEUE_NAME: &str = "{precrawlQueue}";

/// Retention for finished jobs on the scrape/crawl/status queues. Crawl and
/// batch status reads page documents from these jobs, so they live as long as
/// the crawl's own state: 24 hours.
const JOB_RETENTION_SECONDS: u64 = 24 * 60 * 60;

/// Retention for the precrawl queue: one day (`queue-service.ts`).
const PRECRAWL_RETENTION_SECONDS: u64 = 24 * 60 * 60;

/// BullMQ key prefix, matching Node BullMQ's default so a mixed deployment
/// sees the same keys.
const QUEUE_PREFIX: &str = "bull";

/// Fallback Redis URL when `REDIS_URL` is unset, mirroring the original's
/// `new IORedis(options)` (localhost:6379) branch in `getRedisConnection`.
const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// A uuid v7 job id, like the original's `v7 as uuidv7` import.
pub fn new_job_id() -> String {
  Uuid::now_v7().to_string()
}

/// One batch entry for [`QueueService::add_scrape_jobs`] /
/// [`QueueService::add_crawl_jobs`], mirroring the `{ jobId, data, priority }`
/// items the original's `addScrapeJobs` receives.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrapeJob {
  /// Caller-provided job id.
  pub job_id: String,
  /// The job payload.
  pub data: ScrapeJobData,
  /// Queue priority; falls back to `data.priority`, then to
  /// [`DEFAULT_JOB_PRIORITY`].
  pub priority: Option<i32>,
}

/// The BullMQ queues used to enqueue scrape and crawl jobs. Ported from the
/// lazy singletons of `services/queue-service.ts`; connect once at startup
/// and share the service (it is cheaply cloneable).
#[derive(Clone)]
pub struct QueueService {
  pub registry: Arc<crate::registry::QueueRegistry<Queue>>,
  scrape: Arc<Queue>,
  crawl: Arc<Queue>,
  crawl_status: Arc<Queue>,
  precrawl: Arc<Queue>,
}

impl fmt::Debug for QueueService {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("QueueService")
      .field("scrape", &SCRAPE_QUEUE_NAME)
      .field("crawl", &CRAWL_QUEUE_NAME)
      .field("crawl_status", &CRAWL_STATUS_QUEUE_NAME)
      .field("precrawl", &PRECRAWL_QUEUE_NAME)
      .finish()
  }
}

/// Resolves the effective BullMQ priority for a job: the explicit argument
/// wins, then the payload's own priority, then the default of 0 — the
/// original's `addScrapeJob(data, jobId, priority = 0)` fallback. Negative
/// priorities clamp to 0 (BullMQ priorities are unsigned, lower is first).
async fn resolved_priority(explicit: Option<i32>, data: &ScrapeJobData) -> u32 {
  let base = explicit.or(data.priority).unwrap_or(DEFAULT_JOB_PRIORITY);
  let context = crate::priority::JobPriorityContext::new(data.team_id.clone())
    .with_zero_data_retention(data.zero_data_retention.unwrap_or(false))
    .with_crawl_id(data.crawl_id.clone())
    .with_origin(data.origin.clone());
  let resolved = crate::priority::resolve_job_priority(&context, base).await;
  u32::try_from(resolved).unwrap_or(0)
}

/// Queue-level defaults ported from the BullMQ-era `queue-service.ts`:
/// finished/failed jobs are swept after their retention age. The original
/// performs no queue-level retries (the scrape waterfall retries inside the
/// job), so the default stays at one attempt.
fn default_job_options(retention_seconds: u64) -> JobOptions {
  let keep = KeepJobs {
    age: Some(retention_seconds),
    count: None,
    limit: None,
  };
  JobOptions {
    attempts: Some(1),
    remove_on_complete: Some(RemoveOnFinish::Options(keep.clone())),
    remove_on_fail: Some(RemoveOnFinish::Options(keep)),
    ..JobOptions::default()
  }
}

fn is_crawl_member(data: &ScrapeJobData) -> bool {
  data.mode == JobMode::SingleUrls && data.crawl_id.is_some()
}

// Preserve terminal scrape failures while giving transient worker errors
// time to recover after a Redis promotion or connection interruption.
const CRAWL_MEMBER_ATTEMPTS: u32 = 3;
const CRAWL_MEMBER_BACKOFF_MS: u64 = 2_000;

/// Builds the Redis connection options every queue (and the worker's
/// BullMQ workers) share, from the process configuration.
pub fn redis_connection_options(config: &Config) -> RedisConnectionOptions {
  let url = config
    .redis_url
    .clone()
    .unwrap_or_else(|| DEFAULT_REDIS_URL.to_string());
  RedisConnectionOptions::new().url(url)
}

fn check_foundationdb_config(
  backend: Option<&str>,
  cluster_file: Option<&str>,
) -> Result<(), QueueError> {
  let requests_fdb = backend.is_some_and(|value| value.trim().eq_ignore_ascii_case("fdb"));
  let has_cluster = cluster_file.is_some_and(|value| !value.trim().is_empty());
  if requests_fdb || has_cluster {
    return Err(QueueError::FoundationDbUnavailable);
  }
  Ok(())
}

impl QueueService {
  /// Connects the four BullMQ queues against `config.redis_url`. Ported
  /// from the lazy getters of `services/queue-service.ts`, which share one
  /// Redis connection with `maxRetriesPerRequest: null`.
  pub async fn connect(config: &Config) -> Result<Self, QueueError> {
    check_foundationdb_config(
      std::env::var("NUQ_BACKEND").ok().as_deref(),
      std::env::var("FDB_CLUSTER_FILE").ok().as_deref(),
    )?;
    let connection = redis_connection_options(config);
    let make_options = |retention: u64| {
      QueueOptions::new()
        .connection(connection.clone())
        .prefix(QUEUE_PREFIX)
        .default_job_options(default_job_options(retention))
    };

    let scrape =
      Queue::with_options(SCRAPE_QUEUE_NAME, make_options(JOB_RETENTION_SECONDS)).await?;
    let crawl = Queue::with_options(CRAWL_QUEUE_NAME, make_options(JOB_RETENTION_SECONDS)).await?;
    let crawl_status =
      Queue::with_options(CRAWL_STATUS_QUEUE_NAME, make_options(JOB_RETENTION_SECONDS)).await?;
    let precrawl = Queue::with_options(
      PRECRAWL_QUEUE_NAME,
      make_options(PRECRAWL_RETENTION_SECONDS),
    )
    .await?;

    let queues = Self {
      registry: Arc::default(),
      scrape: Arc::new(scrape),
      crawl: Arc::new(crawl),
      crawl_status: Arc::new(crawl_status),
      precrawl: Arc::new(precrawl),
    };
    for queue in [
      &queues.scrape,
      &queues.crawl,
      &queues.crawl_status,
      &queues.precrawl,
    ] {
      queues.registry.register(queue.clone());
    }
    Ok(queues)
  }

  /// The scrape queue handle, for worker construction and metrics.
  pub fn scrape_queue(&self) -> &Queue {
    self.scrape.as_ref()
  }

  /// The crawl queue handle.
  pub fn crawl_queue(&self) -> &Queue {
    self.crawl.as_ref()
  }

  /// The crawl status queue handle.
  pub fn crawl_status_queue(&self) -> &Queue {
    self.crawl_status.as_ref()
  }

  /// The precrawl queue handle.
  pub fn precrawl_queue(&self) -> &Queue {
    self.precrawl.as_ref()
  }

  /// Adds one job to a queue with a fresh uuid v7 id and the job kind as
  /// the BullMQ job name. Ported from `_addScrapeJobToBullMQ` in
  /// `services/queue-jobs.ts` (`scrapeQueue.add(jobId, data, { priority,
  /// jobId })`).
  async fn enqueue(
    queue: &Queue,
    data: &ScrapeJobData,
    job_id: String,
    priority: Option<i32>,
  ) -> Result<String, QueueError> {
    let builder = queue
      .add(data.job_name().as_str(), data)
      .job_id(job_id)
      .priority(resolved_priority(priority, data).await);
    let builder = if is_crawl_member(data) {
      builder
        .attempts(CRAWL_MEMBER_ATTEMPTS)
        .backoff(BackoffStrategy::Exponential(CRAWL_MEMBER_BACKOFF_MS))
    } else {
      builder
    };
    let job = builder.await?;
    Ok(job.id().to_string())
  }

  /// Adds a single scrape job to the scrape queue, like the original's
  /// `addScrapeJob` (controllers resolve the priority first with
  /// [`crate::resolve_job_priority`]). Returns the job id.
  pub async fn add_scrape_job(
    &self,
    data: ScrapeJobData,
    priority: Option<i32>,
  ) -> Result<String, QueueError> {
    let job_id = new_job_id();
    Self::enqueue(self.scrape.as_ref(), &data, job_id, priority).await
  }

  /// Adds scrape jobs in one bulk call, like the original's `addScrapeJobs`
  /// (empty batches are a no-op returning success). Returns the job ids in
  /// input order.
  pub async fn add_scrape_jobs(&self, jobs: Vec<ScrapeJob>) -> Result<Vec<String>, QueueError> {
    self.add_bulk(self.scrape.as_ref(), jobs).await
  }

  /// Adds a single crawl-workflow job (kickoff or sitemap) to the crawl
  /// queue, mirroring the crawl/batch kickoff enqueue paths of
  /// `controllers/v2/crawl.ts` (`_addScrapeJobToBullMQ` with
  /// `mode: "kickoff"`) and the sitemap kickoff the worker enqueues.
  /// Returns the job id.
  pub async fn add_crawl_job(
    &self,
    data: ScrapeJobData,
    priority: Option<i32>,
  ) -> Result<String, QueueError> {
    let job_id = new_job_id();
    Self::enqueue(self.crawl.as_ref(), &data, job_id, priority).await
  }

  /// Adds crawl-workflow jobs in one bulk call, the crawl-side counterpart of
  /// [`QueueService::add_scrape_jobs`].
  pub async fn add_crawl_jobs(&self, jobs: Vec<ScrapeJob>) -> Result<Vec<String>, QueueError> {
    self.add_bulk(self.crawl.as_ref(), jobs).await
  }

  async fn add_bulk(&self, queue: &Queue, jobs: Vec<ScrapeJob>) -> Result<Vec<String>, QueueError> {
    if jobs.is_empty() {
      return Ok(Vec::new());
    }
    let mut bulk: Vec<BulkJob> = Vec::with_capacity(jobs.len());
    for job in &jobs {
      let builder = BulkJob::new(job.data.job_name().as_str(), &job.data)
        .job_id(job.job_id.clone())
        .priority(resolved_priority(job.priority, &job.data).await);
      let builder = if is_crawl_member(&job.data) {
        builder
          .attempts(CRAWL_MEMBER_ATTEMPTS)
          .backoff(BackoffStrategy::Exponential(CRAWL_MEMBER_BACKOFF_MS))
      } else {
        builder
      };
      bulk.push(builder);
    }
    let added = queue.add_bulk(bulk).await?;
    Ok(added.into_iter().map(|job| job.id().to_string()).collect())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::job::{JobMode, JobName};
  use crate::priority::LARGE_BATCH_JOB_PRIORITY;

  #[test]
  fn queue_names_are_the_originals() {
    assert_eq!(SCRAPE_QUEUE_NAME, "ScrapeQueue");
    assert_eq!(CRAWL_QUEUE_NAME, "CrawlQueue");
    assert_eq!(CRAWL_STATUS_QUEUE_NAME, "CrawlStatusQueue");
    assert_eq!(PRECRAWL_QUEUE_NAME, "{precrawlQueue}");
  }

  #[test]
  fn job_ids_are_uuid_v7() {
    let id = new_job_id();
    let parsed = Uuid::parse_str(&id).expect("job id is a uuid");
    assert_eq!(parsed.get_version_num(), 7);
  }

  #[tokio::test]
  async fn priority_falls_back_to_payload_then_default() {
    let mut data = ScrapeJobData::default();
    assert_eq!(resolved_priority(None, &data).await, 0);

    data.priority = Some(15);
    assert_eq!(resolved_priority(None, &data).await, 15);
    assert_eq!(resolved_priority(Some(10), &data).await, 10);

    data.priority = Some(-5);
    assert_eq!(resolved_priority(None, &data).await, 0);
    assert_eq!(resolved_priority(Some(-1), &data).await, 0);
  }

  #[tokio::test]
  async fn queue_priority_resolution_passes_job_context_async() {
    let resolver: crate::priority::AsyncResolver =
      std::sync::Arc::new(|ctx, base| -> crate::priority::PriorityFuture {
        Box::pin(async move {
          match ctx.team_id.as_str() {
            "priority-owner-a" => Ok(3),
            "priority-owner-b" => Ok(40),
            "priority-failing-owner" => Err("limits backend offline".to_string()),
            _ => Ok(base),
          }
        })
      });
    let _ = crate::priority::install_priority_resolver(resolver);

    let mut owner_a = ScrapeJobData::default();
    owner_a.team_id = "priority-owner-a".to_string();
    owner_a.zero_data_retention = Some(true);
    let mut owner_b = ScrapeJobData::default();
    owner_b.team_id = "priority-owner-b".to_string();
    let mut failing = ScrapeJobData::default();
    failing.team_id = "priority-failing-owner".to_string();

    assert_eq!(resolved_priority(Some(10), &owner_a).await, 3);
    assert_eq!(resolved_priority(Some(10), &owner_b).await, 40);
    assert_eq!(resolved_priority(Some(10), &failing).await, 10);
  }

  #[test]
  fn page_jobs_outlive_their_crawl_state() {
    assert_eq!(JOB_RETENTION_SECONDS, 24 * 60 * 60);
    assert_eq!(PRECRAWL_RETENTION_SECONDS, 24 * 60 * 60);
    let options = default_job_options(JOB_RETENTION_SECONDS);
    assert_eq!(options.attempts, Some(1));
    assert!(options.remove_on_complete.is_some());
    assert!(options.remove_on_fail.is_some());
  }

  #[test]
  fn rejects_foundationdb_settings_before_opening_redis() {
    assert!(check_foundationdb_config(None, None).is_ok());
    assert!(check_foundationdb_config(Some("postgres"), Some("")).is_ok());
    for (backend, path) in [(Some("fdb"), None), (None, Some("/run/fdb.cluster"))] {
      assert!(matches!(
        check_foundationdb_config(backend, path),
        Err(QueueError::FoundationDbUnavailable)
      ));
    }
  }

  #[test]
  fn connection_options_fall_back_to_local_redis() {
    let mut config = Config::from_env();
    config.redis_url = None;
    let options = redis_connection_options(&config);
    assert_eq!(options.url, DEFAULT_REDIS_URL);

    config.redis_url = Some("redis://redis:6379".to_string());
    let options = redis_connection_options(&config);
    assert_eq!(options.url, "redis://redis:6379");
  }

  #[tokio::test]
  async fn scrape_job_carries_the_original_fields() {
    let job = ScrapeJob {
      job_id: new_job_id(),
      data: ScrapeJobData {
        mode: JobMode::SingleUrls,
        url: "https://firecrawl.dev".to_string(),
        team_id: "team-1".to_string(),
        priority: Some(LARGE_BATCH_JOB_PRIORITY),
        ..ScrapeJobData::default()
      },
      priority: None,
    };
    assert_eq!(job.data.job_name(), JobName::Scrape);
    assert_eq!(resolved_priority(job.priority, &job.data).await, 21);
  }
}
