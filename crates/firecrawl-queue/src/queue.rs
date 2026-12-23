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
//! The optional FoundationDB NuQ backend (`NUQ_BACKEND=fdb` or a non-empty
//! `FDB_CLUSTER_FILE`) uses the same service surface. Its transport is
//! supplied by a [`FdbQueueClient`] implementation (the native Linux adapter
//! lives in the worker crate) so this crate stays free of the FDB client
//! library and continues to compile on every platform.
//!
//! Job ids are uuid v7, like the original's `uuidv7()` in
//! `services/queue-jobs.ts`.

use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bullmq::options::{QueueOptions, RedisConnectionOptions};
use bullmq::queue::BulkJob;
use bullmq::types::{BackoffStrategy, JobCounts, JobState, KeepJobs, RemoveOnFinish};
use bullmq::{JobOptions, Queue};
use firecrawl_types::Config;
use serde_json::Value;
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

/// The FoundationDB NuQ scrape queue name (`scrapeQueueFdb` in
/// `services/worker/nuq-fdb/index.ts`).
pub const FDB_SCRAPE_QUEUE_NAME: &str = "scrape";

/// The FoundationDB crawl-finished queue name (`crawlFinishedQueueFdb`).
pub const FDB_CRAWL_FINISHED_QUEUE_NAME: &str = "crawl_finished";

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

/// Which queue transport a process selected from its environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueBackendKind {
  /// BullMQ on Redis (the default RustCrawl backend).
  Redis,
  /// NuQ on FoundationDB (`NUQ_BACKEND=fdb` or `FDB_CLUSTER_FILE`).
  Fdb,
}

impl QueueBackendKind {
  /// Reads `NUQ_BACKEND` and `FDB_CLUSTER_FILE`, matching
  /// `isFdbConfigured()` in `services/worker/nuq-fdb/client.ts` and the
  /// worker's `NUQ_BACKEND` switch.
  pub fn from_env() -> Self {
    Self::from_values(
      std::env::var("NUQ_BACKEND").ok().as_deref(),
      std::env::var("FDB_CLUSTER_FILE").ok().as_deref(),
    )
  }

  /// Pure selector used by startup and tests: an explicit `fdb` backend or a
  /// non-empty cluster file selects FoundationDB; everything else keeps the
  /// Redis BullMQ backend.
  pub fn from_values(backend: Option<&str>, cluster_file: Option<&str>) -> Self {
    let requests_fdb = backend.is_some_and(|value| value.trim().eq_ignore_ascii_case("fdb"));
    let has_cluster = cluster_file.is_some_and(|value| !value.trim().is_empty());
    if requests_fdb || has_cluster {
      Self::Fdb
    } else {
      Self::Redis
    }
  }
}

/// Queue-wide FoundationDB settings shared by producers, workers and the
/// reconciler. Defaults match `config.ts`: 2048 ready shards, 16 time buckets
/// and the 90 second lease from `ops.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdbQueueOptions {
  pub ready_shards: NonZeroU32,
  pub time_buckets: NonZeroU32,
  pub lease_ttl: Duration,
  pub operation_timeout: Duration,
}

impl Default for FdbQueueOptions {
  fn default() -> Self {
    Self {
      ready_shards: NonZeroU32::new(2048).unwrap_or(NonZeroU32::MIN),
      time_buckets: NonZeroU32::new(16).unwrap_or(NonZeroU32::MIN),
      lease_ttl: Duration::from_millis(90_000),
      operation_timeout: Duration::from_millis(2_000),
    }
  }
}

/// Job lifecycle states of a NuQ FoundationDB record (`NuqFdbJobStatus` in
/// `services/worker/nuq-fdb/keyspace.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdbJobStatus {
  Pending,
  Queued,
  Active,
  Completed,
  Failed,
  Cancelled,
}

impl FdbJobStatus {
  /// BullMQ-compatible state used by callers that predate the FDB backend.
  pub const fn as_job_state(self) -> JobState {
    match self {
      Self::Pending => JobState::Delayed,
      Self::Queued => JobState::Waiting,
      Self::Active => JobState::Active,
      Self::Completed => JobState::Completed,
      Self::Failed => JobState::Failed,
      Self::Cancelled => JobState::Unknown,
    }
  }
}

/// A stored job as the queue surface exposes it to status controllers and the
/// worker's completion repair. For FDB jobs `payload`, `returnvalue` and
/// `failed_reason` are `None` until the native client exposes those reads.
#[derive(Debug, Clone, Default)]
pub struct FdbJobSnapshot {
  pub status: FdbJobStatus,
  pub created_at_ms: i64,
  pub priority: i64,
  pub finished_at_ms: Option<i64>,
  pub payload_chunks: u32,
  pub payload: Option<Value>,
  pub returnvalue: Option<Value>,
  pub failed_reason: Option<String>,
}

impl Default for FdbJobStatus {
  fn default() -> Self {
    Self::Pending
  }
}

/// One job published to a FoundationDB queue.
#[derive(Debug, Clone)]
pub struct FdbEnqueueJob {
  pub id: String,
  pub owner: Option<String>,
  pub priority: i64,
  pub zero_data_retention: bool,
  pub payload: Value,
}

/// A job claimed with a caller-owned lease token.
#[derive(Debug, Clone)]
pub struct FdbClaimedJob {
  pub id: String,
  pub lease_expires_at_ms: i64,
  pub payload: Value,
  /// Group/crawl id when the queue entry carries one (crawl members and
  /// crawl-finished jobs).
  pub group_id: Option<String>,
}

/// Terminal result for an FDB job.
#[derive(Debug, Clone, PartialEq)]
pub enum FdbJobOutcome {
  Completed(Option<Value>),
  Failed(String),
}

/// Aggregate queue gauges used by metrics and concurrency checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FdbQueueCounts {
  pub queued: u64,
  pub active: u64,
  pub completed: u64,
  pub failed: u64,
  pub backlog: u64,
}

impl FdbQueueCounts {
  /// `getWorkerLoadCount()`: admitted jobs in ready shards plus active leases.
  pub const fn pending_jobs(self) -> u64 {
    self.queued.saturating_add(self.active)
  }

  /// Projects the FDB gauges onto BullMQ's `JobCounts` shape.
  pub const fn as_job_counts(self) -> JobCounts {
    JobCounts {
      waiting: self.queued,
      active: self.active,
      delayed: self.backlog,
      prioritized: 0,
      completed: self.completed,
      failed: self.failed,
      waiting_children: 0,
      paused: 0,
    }
  }
}

/// Result of one sweeper pass over a queue's expired leases.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FdbSweepSummary {
  pub scanned: u64,
  pub requeued: u64,
  pub failed: u64,
  pub skipped: u64,
}

impl FdbSweepSummary {
  pub const fn merge(self, other: Self) -> Self {
    Self {
      scanned: self.scanned.saturating_add(other.scanned),
      requeued: self.requeued.saturating_add(other.requeued),
      failed: self.failed.saturating_add(other.failed),
      skipped: self.skipped.saturating_add(other.skipped),
    }
  }
}

/// Boxed future returned by [`FdbQueueClient`] methods. The trait stays
/// object-safe so the queue service, worker and reconciler share one
/// transport handle without depending on the native FDB crate.
pub type FdbFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// FoundationDB queue operations the runtime needs. The native Linux
/// implementation wraps `firecrawl_nuq_fdb::Client`; tests and non-native
/// builds use an in-memory double.
pub trait FdbQueueClient: fmt::Debug + Send + Sync {
  /// Read the cluster's read version for readiness checks.
  fn health(&self) -> FdbFuture<'_, i64>;

  /// Publish one job. Returns `false` when the job id already exists.
  fn enqueue(&self, queue: &str, job: FdbEnqueueJob) -> FdbFuture<'_, bool>;

  /// Publish a batch of jobs as one unit. Returns one insertion flag per job;
  /// `false` means a job id already existed (including duplicates within the
  /// batch) and nothing in the batch was published. The default keeps simple
  /// test doubles working by delegating to [`FdbQueueClient::enqueue`]; the
  /// native adapter and transactional doubles override it with an atomic
  /// batch. The native adapter commits batches that fit one transaction chunk
  /// in a single transaction; oversized batches preflight every chunk before
  /// writing and hard-delete/retry-rollback earlier chunks if a later chunk
  /// fails, surfacing any job a worker already finalized (or a rollback whose
  /// retry budget was exhausted) as an error rather than a partial success.
  fn enqueue_batch(&self, queue: &str, jobs: Vec<FdbEnqueueJob>) -> FdbFuture<'_, Vec<bool>> {
    let queue = queue.to_string();
    Box::pin(async move {
      let mut inserted = Vec::with_capacity(jobs.len());
      for job in jobs {
        inserted.push(self.enqueue(&queue, job).await?);
      }
      Ok(inserted)
    })
  }

  /// Read one job snapshot (and payload/result when the client supports it).
  fn read_job(&self, queue: &str, id: &str) -> FdbFuture<'_, Option<FdbJobSnapshot>>;

  /// Claim the next ready job from any shard using `token` as the lease
  /// owner (upstream `getJobToProcess`: random probes plus a sparse-shard
  /// occupancy scan).
  fn claim_any(
    &self,
    queue: &str,
    token: &str,
    ttl: Duration,
  ) -> FdbFuture<'_, Option<FdbClaimedJob>>;

  /// Claim one ready job from `shard` using `token` as the lease owner.
  fn claim(
    &self,
    queue: &str,
    shard: u32,
    token: &str,
    ttl: Duration,
  ) -> FdbFuture<'_, Option<FdbClaimedJob>>;

  /// Ensure a crawl/group metadata record exists before grouped jobs are
  /// published. Existing groups keep their persisted configuration.
  fn create_group(&self, queue: &str, id: &str, owner: &str) -> FdbFuture<'_, bool>;

  /// Extend the lease when `token` still owns the active job.
  fn renew(&self, queue: &str, id: &str, token: &str, ttl: Duration) -> FdbFuture<'_, bool>;

  /// Store the terminal outcome. The first finalization wins.
  fn finish(
    &self,
    queue: &str,
    id: &str,
    token: &str,
    outcome: FdbJobOutcome,
  ) -> FdbFuture<'_, bool>;

  /// Requeue a known expired standalone lease below the stall limit.
  fn requeue_expired(&self, queue: &str, id: &str, expiry_ms: i64) -> FdbFuture<'_, bool>;

  /// Queue gauges for metrics and `get_job_counts`.
  fn counts(&self, queue: &str) -> FdbFuture<'_, FdbQueueCounts>;

  /// Sweep expired leases once for `queue`.
  fn sweep_expired(&self, queue: &str) -> FdbFuture<'_, FdbSweepSummary>;

  /// Shards with queued work, when the client can cheaply list occupancy.
  /// `Ok(None)` tells the worker to fall back to rotating probes.
  fn ready_shards(&self, queue: &str) -> FdbFuture<'_, Option<Vec<u32>>>;
}

/// Formats the Prometheus text of one FDB queue, matching `getMetrics()` in
/// `services/worker/nuq-fdb/queue.ts`.
pub fn format_fdb_queue_metrics(queue: &str, counts: &FdbQueueCounts) -> String {
  let sanitized: String = queue
    .chars()
    .map(|ch| {
      if ch.is_ascii_alphanumeric() || ch == '_' {
        ch
      } else {
        '_'
      }
    })
    .collect();
  let metric = format!("nuq_fdb_queue_{sanitized}_job_count");
  let mut text =
    format!("# HELP {metric} Number of FDB jobs in each status\n# TYPE {metric} gauge\n");
  for (status, value) in [
    ("queued", counts.queued),
    ("active", counts.active),
    ("completed", counts.completed),
    ("failed", counts.failed),
    ("backlog", counts.backlog),
  ] {
    text.push_str(&format!("{metric}{{status=\"{status}\"}} {value}\n"));
  }
  text
}

/// Formats the pending-jobs gauge appended by `nuqFdbGetMetrics()`.
pub fn format_fdb_pending_metric(pending: u64) -> String {
  format!(
    "# HELP firecrawl_nuq_fdb_pending_jobs Number of FDB scrape jobs currently admitted to workers or waiting in ready shards\n# TYPE firecrawl_nuq_fdb_pending_jobs gauge\nfirecrawl_nuq_fdb_pending_jobs {pending}\n"
  )
}

/// A queue job in the shape status controllers and the worker's repair logic
/// read. Mirrors the accessors of `bullmq::Job` used by this workspace.
#[derive(Debug, Clone)]
pub struct QueueJob {
  id: String,
  name: String,
  data: Value,
  returnvalue: String,
  failed_reason: String,
  finished_on: Option<u64>,
  timestamp: Option<u64>,
}

impl QueueJob {
  pub fn id(&self) -> &str {
    &self.id
  }

  pub fn name(&self) -> &str {
    &self.name
  }

  pub fn data(&self) -> &Value {
    &self.data
  }

  pub fn returnvalue(&self) -> &str {
    &self.returnvalue
  }

  pub fn failed_reason(&self) -> &str {
    &self.failed_reason
  }

  pub fn finished_on(&self) -> Option<u64> {
    self.finished_on
  }

  pub fn timestamp(&self) -> Option<u64> {
    self.timestamp
  }

  fn from_bullmq(job: &bullmq::Job) -> Self {
    Self {
      id: job.id().to_string(),
      name: job.name().to_string(),
      data: job.data().clone(),
      returnvalue: job.returnvalue().to_string(),
      failed_reason: job.failed_reason().to_string(),
      finished_on: job.finished_on(),
      timestamp: Some(job.timestamp()),
    }
  }

  fn from_fdb(id: &str, snapshot: FdbJobSnapshot) -> Self {
    let data = snapshot.payload.unwrap_or(Value::Null);
    let name = serde_json::from_value::<ScrapeJobData>(data.clone())
      .map(|data| data.job_name().as_str().to_string())
      .unwrap_or_else(|_| match data.get("mode").and_then(Value::as_str) {
        Some("kickoff") => "crawl_kickoff".to_string(),
        Some("kickoff_sitemap") => "sitemap".to_string(),
        Some("single_urls") => "single_urls".to_string(),
        _ => "scrape".to_string(),
      });
    let returnvalue = match snapshot.returnvalue {
      Some(Value::String(text)) => text,
      Some(value) => value.to_string(),
      None => String::new(),
    };
    Self {
      id: id.to_string(),
      name,
      data,
      returnvalue,
      failed_reason: snapshot.failed_reason.unwrap_or_default(),
      finished_on: snapshot
        .finished_at_ms
        .and_then(|value| u64::try_from(value).ok()),
      timestamp: u64::try_from(snapshot.created_at_ms).ok(),
    }
  }
}

#[derive(Clone)]
enum ScrapeQueueBackend {
  Redis(Arc<Queue>),
  Fdb {
    client: Arc<dyn FdbQueueClient>,
    queue: String,
  },
}

/// Backend-agnostic scrape queue handle returned by
/// [`QueueService::scrape_queue`].
#[derive(Clone)]
pub struct ScrapeQueueHandle {
  backend: ScrapeQueueBackend,
}

impl fmt::Debug for ScrapeQueueHandle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.backend {
      ScrapeQueueBackend::Redis(queue) => f
        .debug_struct("ScrapeQueueHandle")
        .field("backend", &"redis")
        .field("name", &queue.name())
        .finish(),
      ScrapeQueueBackend::Fdb { queue, .. } => f
        .debug_struct("ScrapeQueueHandle")
        .field("backend", &"fdb")
        .field("name", queue)
        .finish(),
    }
  }
}

impl ScrapeQueueHandle {
  fn redis(queue: Arc<Queue>) -> Self {
    Self {
      backend: ScrapeQueueBackend::Redis(queue),
    }
  }

  fn fdb(client: Arc<dyn FdbQueueClient>, queue: impl Into<String>) -> Self {
    Self {
      backend: ScrapeQueueBackend::Fdb {
        client,
        queue: queue.into(),
      },
    }
  }

  /// Whether this handle talks to FoundationDB.
  pub fn is_fdb(&self) -> bool {
    matches!(self.backend, ScrapeQueueBackend::Fdb { .. })
  }

  /// Reads one job from the scrape queue.
  pub async fn get_job(&self, job_id: &str) -> Result<Option<QueueJob>, QueueError> {
    match &self.backend {
      ScrapeQueueBackend::Redis(queue) => {
        let job = queue.get_job(job_id).await?;
        Ok(job.as_ref().map(QueueJob::from_bullmq))
      }
      ScrapeQueueBackend::Fdb { client, queue } => {
        let snapshot = client
          .read_job(queue, job_id)
          .await
          .map_err(QueueError::FoundationDb)?;
        Ok(snapshot.map(|snapshot| QueueJob::from_fdb(job_id, snapshot)))
      }
    }
  }

  /// Reads the raw BullMQ job (Redis backend only); used by worker tests
  /// that drive the BullMQ processor directly.
  pub async fn get_bullmq_job(&self, job_id: &str) -> Result<Option<bullmq::Job>, QueueError> {
    match &self.backend {
      ScrapeQueueBackend::Redis(queue) => Ok(queue.get_job(job_id).await?),
      ScrapeQueueBackend::Fdb { .. } => Ok(None),
    }
  }

  /// Reads a job's state, returning `Unknown` for a missing FDB record.
  pub async fn get_job_state(&self, job_id: &str) -> Result<JobState, QueueError> {
    match &self.backend {
      ScrapeQueueBackend::Redis(queue) => Ok(queue.get_job_state(job_id).await?),
      ScrapeQueueBackend::Fdb { client, queue } => {
        let snapshot = client
          .read_job(queue, job_id)
          .await
          .map_err(QueueError::FoundationDb)?;
        Ok(
          snapshot
            .map(|snapshot| snapshot.status.as_job_state())
            .unwrap_or(JobState::Unknown),
        )
      }
    }
  }

  /// Job counts used by the queue status, concurrency-check and metrics
  /// controllers.
  pub async fn get_job_counts(&self) -> Result<JobCounts, QueueError> {
    match &self.backend {
      ScrapeQueueBackend::Redis(queue) => Ok(queue.get_job_counts().await?),
      ScrapeQueueBackend::Fdb { client, queue } => {
        let counts = client
          .counts(queue)
          .await
          .map_err(QueueError::FoundationDb)?;
        Ok(counts.as_job_counts())
      }
    }
  }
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

#[derive(Clone)]
struct FdbQueueHandle {
  client: Arc<dyn FdbQueueClient>,
  options: FdbQueueOptions,
}

/// The queues used to enqueue scrape and crawl jobs. Ported from the lazy
/// singletons of `services/queue-service.ts`; connect once at startup and
/// share the service (it is cheaply cloneable). Redis uses the original
/// BullMQ queues; the FDB backend routes every job through the `scrape` NuQ
/// queue and keeps the same public methods.
#[derive(Clone)]
pub struct QueueService {
  pub registry: Arc<crate::registry::QueueRegistry<Queue>>,
  scrape: ScrapeQueueHandle,
  crawl: Option<Arc<Queue>>,
  crawl_status: Option<Arc<Queue>>,
  precrawl: Option<Arc<Queue>>,
  fdb: Option<FdbQueueHandle>,
}

impl fmt::Debug for QueueService {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.fdb {
      None => f
        .debug_struct("QueueService")
        .field("backend", &"redis")
        .field("scrape", &SCRAPE_QUEUE_NAME)
        .field("crawl", &CRAWL_QUEUE_NAME)
        .field("crawl_status", &CRAWL_STATUS_QUEUE_NAME)
        .field("precrawl", &PRECRAWL_QUEUE_NAME)
        .finish(),
      Some(_) => f
        .debug_struct("QueueService")
        .field("backend", &"fdb")
        .field("scrape", &FDB_SCRAPE_QUEUE_NAME)
        .finish(),
    }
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
  if QueueBackendKind::from_values(backend, cluster_file) == QueueBackendKind::Fdb {
    return Err(QueueError::FoundationDbUnavailable);
  }
  Ok(())
}

impl QueueService {
  /// Connects the four BullMQ queues against `config.redis_url`. Ported
  /// from the lazy getters of `services/queue-service.ts`, which share one
  /// Redis connection with `maxRetriesPerRequest: null`.
  ///
  /// A FoundationDB configuration is rejected here: startup paths that
  /// support the FDB backend select it before calling this function and use
  /// [`QueueService::connect_fdb`] instead, so an upstream FDB deployment
  /// never silently starts on Redis.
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

    let scrape = Arc::new(scrape);
    let crawl = Arc::new(crawl);
    let crawl_status = Arc::new(crawl_status);
    let precrawl = Arc::new(precrawl);
    let queues = Self {
      registry: Arc::default(),
      scrape: ScrapeQueueHandle::redis(scrape.clone()),
      crawl: Some(crawl.clone()),
      crawl_status: Some(crawl_status.clone()),
      precrawl: Some(precrawl.clone()),
      fdb: None,
    };
    for queue in [&scrape, &crawl, &crawl_status, &precrawl] {
      queues.registry.register(Arc::clone(queue));
    }
    Ok(queues)
  }

  /// Builds a queue service backed by an already-open FoundationDB client.
  /// Crawl state stays on Redis, like the upstream NuQ FDB deployment.
  pub fn connect_fdb(client: Arc<dyn FdbQueueClient>, options: FdbQueueOptions) -> Self {
    Self {
      registry: Arc::default(),
      scrape: ScrapeQueueHandle::fdb(Arc::clone(&client), FDB_SCRAPE_QUEUE_NAME),
      crawl: None,
      crawl_status: None,
      precrawl: None,
      fdb: Some(FdbQueueHandle { client, options }),
    }
  }

  /// The selected backend.
  pub fn backend_kind(&self) -> QueueBackendKind {
    if self.fdb.is_some() {
      QueueBackendKind::Fdb
    } else {
      QueueBackendKind::Redis
    }
  }

  /// The FoundationDB client when this service uses the FDB backend.
  pub fn fdb_client(&self) -> Option<Arc<dyn FdbQueueClient>> {
    self.fdb.as_ref().map(|fdb| Arc::clone(&fdb.client))
  }

  /// The FoundationDB queue options when this service uses the FDB backend.
  pub fn fdb_options(&self) -> Option<FdbQueueOptions> {
    self.fdb.as_ref().map(|fdb| fdb.options)
  }

  /// Readiness probe for the queue backend. Redis readiness remains the
  /// crawl store's writable check; FDB readiness reads the cluster's read
  /// version within one second.
  pub async fn readiness(&self) -> Result<(), QueueError> {
    let Some(fdb) = &self.fdb else {
      return Ok(());
    };
    match tokio::time::timeout(Duration::from_secs(1), fdb.client.health()).await {
      Ok(Ok(_)) => Ok(()),
      Ok(Err(error)) => Err(QueueError::FoundationDb(error)),
      Err(_) => Err(QueueError::FoundationDb(
        "FoundationDB readiness check timed out".to_string(),
      )),
    }
  }

  /// Prometheus metrics for the queue backend. For FDB this is
  /// `nuqFdbGetMetrics()`: scrape queue counts plus the pending-jobs gauge.
  pub async fn backend_metrics(&self) -> Result<String, QueueError> {
    let Some(fdb) = &self.fdb else {
      return Err(QueueError::FoundationDb(
        "backend metrics are only collected for FoundationDB".to_string(),
      ));
    };
    let counts = fdb
      .client
      .counts(FDB_SCRAPE_QUEUE_NAME)
      .await
      .map_err(QueueError::FoundationDb)?;
    Ok(format!(
      "{}{}",
      format_fdb_queue_metrics(FDB_SCRAPE_QUEUE_NAME, &counts),
      format_fdb_pending_metric(counts.pending_jobs())
    ))
  }

  /// The scrape queue handle, for worker construction and metrics.
  pub fn scrape_queue(&self) -> ScrapeQueueHandle {
    self.scrape.clone()
  }

  /// The crawl queue handle (Redis backend only; FDB routes kickoffs through
  /// the scrape queue).
  pub fn crawl_queue(&self) -> Option<&Queue> {
    self.crawl.as_deref()
  }

  /// The crawl status queue handle (Redis backend only).
  pub fn crawl_status_queue(&self) -> Option<&Queue> {
    self.crawl_status.as_deref()
  }

  /// The precrawl queue handle (Redis backend only).
  pub fn precrawl_queue(&self) -> Option<&Queue> {
    self.precrawl.as_deref()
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

  /// Ensures a FoundationDB crawl/batch group metadata record exists before
  /// grouped jobs are published. Existing groups keep their persisted
  /// configuration; Redis has no group records, so this is a no-op returning
  /// `Ok(false)` there. Returns `Ok(true)` when the FDB client was called.
  pub async fn ensure_fdb_group(&self, group_id: &str, owner: &str) -> Result<bool, QueueError> {
    let Some(fdb) = &self.fdb else {
      return Ok(false);
    };
    fdb
      .client
      .create_group(FDB_SCRAPE_QUEUE_NAME, group_id, owner)
      .await
      .map_err(QueueError::FoundationDb)?;
    Ok(true)
  }

  /// Builds the FDB queue entry for one job plus the crawl/batch group id its
  /// payload carries (when any).
  async fn prepare_fdb_job(
    data: &ScrapeJobData,
    job_id: String,
    priority: Option<i32>,
  ) -> Result<(FdbEnqueueJob, Option<String>), QueueError> {
    let resolved = i64::from(resolved_priority(priority, data).await);
    let mut payload = serde_json::to_value(data)?;
    if data.mode == JobMode::KickoffSitemap
      && let (Some(fields), Some(sitemap_url)) =
        (payload.as_object_mut(), data.sitemap_url.as_deref())
    {
      // The upstream FDB decoder requires the camelCase key; BullMQ's
      // `ScrapeJobData` serializes it snake_case, so publish both.
      fields
        .entry("sitemapUrl".to_string())
        .or_insert_with(|| Value::String(sitemap_url.to_string()));
    }
    let zero_data_retention = data.zero_data_retention.unwrap_or(false)
      || data.internal.zero_data_retention.unwrap_or(false);
    let owner = (!data.team_id.trim().is_empty()).then(|| data.team_id.clone());
    let group_id = data
      .crawl_id
      .as_deref()
      .map(str::trim)
      .filter(|id| !id.is_empty())
      .map(str::to_string);
    Ok((
      FdbEnqueueJob {
        id: job_id,
        owner,
        priority: resolved,
        zero_data_retention,
        payload,
      },
      group_id,
    ))
  }

  /// Registers every distinct crawl/batch group referenced by the batch
  /// before any job is published. The upstream crawl and batch controllers
  /// create the group before saving the crawl and publishing jobs; doing it
  /// here as well covers crawl/batch page jobs enqueued outside those
  /// controllers. `create_group` is idempotent for an existing group.
  async fn ensure_fdb_groups(
    fdb: &FdbQueueHandle,
    jobs: &[(FdbEnqueueJob, Option<String>)],
  ) -> Result<(), QueueError> {
    let mut ensured = std::collections::HashSet::new();
    for (job, group_id) in jobs {
      let Some(group_id) = group_id.as_deref() else {
        continue;
      };
      if !ensured.insert(group_id) {
        continue;
      }
      let owner = job.owner.as_deref().unwrap_or("");
      fdb
        .client
        .create_group(FDB_SCRAPE_QUEUE_NAME, group_id, owner)
        .await
        .map_err(QueueError::FoundationDb)?;
    }
    Ok(())
  }

  /// Publishes a batch of jobs through FoundationDB. All jobs for one owner
  /// are published in one atomic client batch; a duplicate id or failure
  /// publishes none of that owner's jobs (oversized batches use the native
  /// client's preflight + compensating rollback described on
  /// [`FdbQueueClient::enqueue_batch`]). Mixed-owner batches are grouped per
  /// owner like upstream `addScrapeJobs` (the FDB core requires one owner per
  /// transaction), so atomicity is per owner: a failure in a later owner group
  /// does not roll back an earlier owner's committed group. Every Firecrawl
  /// job (scrape, kickoff and sitemap) uses the single `scrape` NuQ queue; the
  /// payload's `mode` selects the processor, like the upstream FDB worker.
  async fn enqueue_fdb_batch(&self, jobs: Vec<ScrapeJob>) -> Result<Vec<String>, QueueError> {
    if jobs.is_empty() {
      return Ok(Vec::new());
    }
    let fdb = self.fdb.as_ref().ok_or_else(|| {
      QueueError::FoundationDb("queue service is not configured for FoundationDB".to_string())
    })?;
    let mut prepared = Vec::with_capacity(jobs.len());
    for job in &jobs {
      prepared.push(Self::prepare_fdb_job(&job.data, job.job_id.clone(), job.priority).await?);
    }
    Self::ensure_fdb_groups(fdb, &prepared).await?;

    let mut by_owner: Vec<(Option<String>, Vec<usize>)> = Vec::new();
    for (index, (job, _)) in prepared.iter().enumerate() {
      let owner = job.owner.clone();
      if let Some((_, indices)) = by_owner.iter_mut().find(|(existing, _)| *existing == owner) {
        indices.push(index);
      } else {
        by_owner.push((owner, vec![index]));
      }
    }

    let mut ids: Vec<Option<String>> = vec![None; prepared.len()];
    for (_, indices) in by_owner {
      let batch: Vec<FdbEnqueueJob> = indices
        .iter()
        .filter_map(|index| prepared.get(*index).map(|(job, _)| job.clone()))
        .collect();
      let inserted = fdb
        .client
        .enqueue_batch(FDB_SCRAPE_QUEUE_NAME, batch)
        .await
        .map_err(QueueError::FoundationDb)?;
      if inserted.len() != indices.len() || inserted.iter().any(|inserted| !inserted) {
        return Err(QueueError::FoundationDb(
          "job id already exists in the FoundationDB queue".to_string(),
        ));
      }
      for index in indices {
        if let (Some(slot), Some((job, _))) = (ids.get_mut(index), prepared.get(index)) {
          *slot = Some(job.id.clone());
        }
      }
    }
    Ok(ids.into_iter().flatten().collect())
  }

  /// Publishes one job through the FoundationDB backend. Every Firecrawl job
  /// (scrape, kickoff, sitemap and crawl/batch page jobs) uses the single
  /// `scrape` NuQ queue; the payload's `mode` selects the processor, like the
  /// upstream FDB worker.
  async fn enqueue_fdb(
    &self,
    data: &ScrapeJobData,
    job_id: String,
    priority: Option<i32>,
  ) -> Result<String, QueueError> {
    let fdb = self.fdb.as_ref().ok_or_else(|| {
      QueueError::FoundationDb("queue service is not configured for FoundationDB".to_string())
    })?;
    let prepared = Self::prepare_fdb_job(data, job_id, priority).await?;
    Self::ensure_fdb_groups(fdb, std::slice::from_ref(&prepared)).await?;
    let (job, _) = prepared;
    let inserted = fdb
      .client
      .enqueue(FDB_SCRAPE_QUEUE_NAME, job.clone())
      .await
      .map_err(QueueError::FoundationDb)?;
    if !inserted {
      return Err(QueueError::FoundationDb(
        "job id already exists in the FoundationDB queue".to_string(),
      ));
    }
    Ok(job.id)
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
    if self.fdb.is_some() {
      return self.enqueue_fdb(&data, job_id, priority).await;
    }
    let queue = match &self.scrape.backend {
      ScrapeQueueBackend::Redis(queue) => queue.as_ref(),
      ScrapeQueueBackend::Fdb { .. } => return Err(QueueError::FoundationDbUnavailable),
    };
    Self::enqueue(queue, &data, job_id, priority).await
  }

  /// Adds scrape jobs in one bulk call, like the original's `addScrapeJobs`
  /// (empty batches are a no-op returning success). Returns the job ids in
  /// input order.
  pub async fn add_scrape_jobs(&self, jobs: Vec<ScrapeJob>) -> Result<Vec<String>, QueueError> {
    if self.fdb.is_some() {
      return self.enqueue_fdb_batch(jobs).await;
    }
    let queue = match &self.scrape.backend {
      ScrapeQueueBackend::Redis(queue) => queue.as_ref(),
      ScrapeQueueBackend::Fdb { .. } => return Err(QueueError::FoundationDbUnavailable),
    };
    self.add_bulk(queue, jobs).await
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
    if self.fdb.is_some() {
      return self.enqueue_fdb(&data, job_id, priority).await;
    }
    let queue = self
      .crawl
      .as_deref()
      .ok_or(QueueError::FoundationDbUnavailable)?;
    Self::enqueue(queue, &data, job_id, priority).await
  }

  /// Adds crawl-workflow jobs in one bulk call, the crawl-side counterpart of
  /// [`QueueService::add_scrape_jobs`].
  pub async fn add_crawl_jobs(&self, jobs: Vec<ScrapeJob>) -> Result<Vec<String>, QueueError> {
    if self.fdb.is_some() {
      return self.enqueue_fdb_batch(jobs).await;
    }
    let queue = self
      .crawl
      .as_deref()
      .ok_or(QueueError::FoundationDbUnavailable)?;
    self.add_bulk(queue, jobs).await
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
  use std::collections::HashMap;
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicBool, Ordering};

  #[test]
  fn queue_names_are_the_originals() {
    assert_eq!(SCRAPE_QUEUE_NAME, "ScrapeQueue");
    assert_eq!(CRAWL_QUEUE_NAME, "CrawlQueue");
    assert_eq!(CRAWL_STATUS_QUEUE_NAME, "CrawlStatusQueue");
    assert_eq!(PRECRAWL_QUEUE_NAME, "{precrawlQueue}");
    assert_eq!(FDB_SCRAPE_QUEUE_NAME, "scrape");
    assert_eq!(FDB_CRAWL_FINISHED_QUEUE_NAME, "crawl_finished");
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
  fn backend_selection_recognizes_fdb_switches() {
    assert_eq!(
      QueueBackendKind::from_values(None, None),
      QueueBackendKind::Redis
    );
    assert_eq!(
      QueueBackendKind::from_values(Some("postgres"), Some("  ")),
      QueueBackendKind::Redis
    );
    assert_eq!(
      QueueBackendKind::from_values(Some(" FDB "), None),
      QueueBackendKind::Fdb
    );
    assert_eq!(
      QueueBackendKind::from_values(None, Some("/etc/foundationdb/fdb.cluster")),
      QueueBackendKind::Fdb
    );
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

  #[derive(Debug, Default)]
  struct FakeFdbState {
    jobs: HashMap<(String, String), FakeJob>,
    groups: HashMap<(String, String), FakeGroup>,
  }

  #[derive(Debug, Clone)]
  struct FakeJob {
    status: FdbJobStatus,
    payload: Value,
    priority: i64,
    owner: Option<String>,
    group_id: Option<String>,
    returnvalue: Option<Value>,
    failed_reason: Option<String>,
  }

  #[derive(Debug, Clone)]
  struct FakeGroup {
    owner: String,
    status: &'static str,
    remaining: i64,
    queued: i64,
    active: i64,
    completed: i64,
    failed: i64,
  }

  fn payload_group_id(payload: &Value) -> Option<String> {
    ["crawl_id", "crawlId", "group_id", "groupId"]
      .iter()
      .find_map(|key| payload.get(*key).and_then(Value::as_str))
      .filter(|value| !value.is_empty())
      .map(str::to_string)
  }

  #[derive(Debug)]
  struct FakeFdbClient {
    state: Mutex<FakeFdbState>,
    fail_health: AtomicBool,
    fail_next_batch: AtomicBool,
    fail_next_enqueue: AtomicBool,
  }

  impl FakeFdbClient {
    fn new() -> Self {
      Self {
        state: Mutex::new(FakeFdbState {
          jobs: HashMap::new(),
          groups: HashMap::new(),
        }),
        fail_health: AtomicBool::new(false),
        fail_next_batch: AtomicBool::new(false),
        fail_next_enqueue: AtomicBool::new(false),
      }
    }

    fn insert_completed(&self, queue: &str, id: &str, payload: Value, value: Value) {
      let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
      state.jobs.insert(
        (queue.to_string(), id.to_string()),
        FakeJob {
          status: FdbJobStatus::Completed,
          payload,
          priority: 0,
          owner: None,
          group_id: None,
          returnvalue: Some(value),
          failed_reason: None,
        },
      );
    }

    fn group(&self, queue: &str, id: &str) -> Option<FakeGroup> {
      let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
      state
        .groups
        .get(&(queue.to_string(), id.to_string()))
        .cloned()
    }

    fn job_count(&self) -> usize {
      let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
      state.jobs.len()
    }
  }

  impl FdbQueueClient for FakeFdbClient {
    fn health(&self) -> FdbFuture<'_, i64> {
      Box::pin(async move {
        if self.fail_health.load(Ordering::SeqCst) {
          Err("unavailable".to_string())
        } else {
          Ok(42)
        }
      })
    }

    fn enqueue(&self, queue: &str, job: FdbEnqueueJob) -> FdbFuture<'_, bool> {
      let queue = queue.to_string();
      Box::pin(async move {
        if self.fail_next_enqueue.swap(false, Ordering::SeqCst) {
          return Err("simulated FoundationDB enqueue failure".to_string());
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (queue.clone(), job.id);
        if state.jobs.contains_key(&key) {
          return Ok(false);
        }
        let group_id = payload_group_id(&job.payload);
        state.jobs.insert(
          key,
          FakeJob {
            status: FdbJobStatus::Queued,
            payload: job.payload,
            priority: job.priority,
            owner: job.owner,
            group_id: group_id.clone(),
            returnvalue: None,
            failed_reason: None,
          },
        );
        if let Some(gid) = group_id
          && let Some(group) = state.groups.get_mut(&(queue, gid))
          && group.status == "active"
        {
          group.remaining = group.remaining.saturating_add(1);
          group.queued = group.queued.saturating_add(1);
        }
        Ok(true)
      })
    }

    fn enqueue_batch(&self, queue: &str, jobs: Vec<FdbEnqueueJob>) -> FdbFuture<'_, Vec<bool>> {
      let queue = queue.to_string();
      Box::pin(async move {
        let count = jobs.len();
        if self.fail_next_batch.swap(false, Ordering::SeqCst) {
          return Err("simulated FoundationDB batch failure".to_string());
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = std::collections::HashSet::new();
        let duplicate = jobs.iter().any(|job| {
          !seen.insert(job.id.as_str()) || state.jobs.contains_key(&(queue.clone(), job.id.clone()))
        });
        if duplicate {
          return Ok(vec![false; count]);
        }
        for job in jobs {
          let key = (queue.clone(), job.id);
          let group_id = payload_group_id(&job.payload);
          state.jobs.insert(
            key,
            FakeJob {
              status: FdbJobStatus::Queued,
              payload: job.payload,
              priority: job.priority,
              owner: job.owner,
              group_id: group_id.clone(),
              returnvalue: None,
              failed_reason: None,
            },
          );
          if let Some(gid) = group_id
            && let Some(group) = state.groups.get_mut(&(queue.clone(), gid))
            && group.status == "active"
          {
            group.remaining = group.remaining.saturating_add(1);
            group.queued = group.queued.saturating_add(1);
          }
        }
        Ok(vec![true; count])
      })
    }

    fn read_job(&self, queue: &str, id: &str) -> FdbFuture<'_, Option<FdbJobSnapshot>> {
      let key = (queue.to_string(), id.to_string());
      Box::pin(async move {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(state.jobs.get(&key).map(|job| FdbJobSnapshot {
          status: job.status,
          created_at_ms: 100,
          priority: job.priority,
          finished_at_ms: (job.status == FdbJobStatus::Completed).then_some(200),
          payload_chunks: 1,
          payload: Some(job.payload.clone()),
          returnvalue: job.returnvalue.clone(),
          failed_reason: job.failed_reason.clone(),
        }))
      })
    }

    fn claim_any(
      &self,
      queue: &str,
      _token: &str,
      _ttl: Duration,
    ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
      let queue = queue.to_string();
      Box::pin(async move {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let candidate = state
          .jobs
          .iter()
          .filter(|((job_queue, _), job)| *job_queue == queue && job.status == FdbJobStatus::Queued)
          .min_by(|((_, left_id), left), ((_, right_id), right)| {
            (left.priority, left_id.as_str()).cmp(&(right.priority, right_id.as_str()))
          })
          .map(|(key, _)| key.clone());
        let Some(key) = candidate else {
          return Ok(None);
        };
        let (id, payload, group_id) = {
          let job = state.jobs.get_mut(&key).ok_or("job vanished")?;
          job.status = FdbJobStatus::Active;
          (key.1.clone(), job.payload.clone(), job.group_id.clone())
        };
        if let Some(gid) = group_id.as_deref()
          && let Some(group) = state.groups.get_mut(&(queue, gid.to_string()))
        {
          group.queued = group.queued.saturating_sub(1);
          group.active = group.active.saturating_add(1);
        }
        Ok(Some(FdbClaimedJob {
          id,
          lease_expires_at_ms: 0,
          payload,
          group_id,
        }))
      })
    }

    fn claim(
      &self,
      _queue: &str,
      _shard: u32,
      _token: &str,
      _ttl: Duration,
    ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
      Box::pin(async { Ok(None) })
    }

    fn create_group(&self, queue: &str, id: &str, owner: &str) -> FdbFuture<'_, bool> {
      let queue = queue.to_string();
      let id = id.to_string();
      let owner = owner.to_string();
      Box::pin(async move {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
          .groups
          .entry((queue, id))
          .or_insert_with(|| FakeGroup {
            owner,
            status: "active",
            remaining: 0,
            queued: 0,
            active: 0,
            completed: 0,
            failed: 0,
          });
        Ok(true)
      })
    }

    fn renew(&self, _queue: &str, _id: &str, _token: &str, _ttl: Duration) -> FdbFuture<'_, bool> {
      Box::pin(async { Ok(false) })
    }

    fn finish(
      &self,
      queue: &str,
      id: &str,
      _token: &str,
      outcome: FdbJobOutcome,
    ) -> FdbFuture<'_, bool> {
      let queue = queue.to_string();
      let id = id.to_string();
      Box::pin(async move {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (queue.clone(), id);
        let Some(job) = state.jobs.get_mut(&key) else {
          return Ok(false);
        };
        if job.status != FdbJobStatus::Active {
          return Ok(false);
        }
        let group_id = job.group_id.clone();
        let target = match outcome {
          FdbJobOutcome::Completed(value) => {
            job.status = FdbJobStatus::Completed;
            job.returnvalue = value;
            job.failed_reason = None;
            FdbJobStatus::Completed
          }
          FdbJobOutcome::Failed(reason) => {
            job.status = FdbJobStatus::Failed;
            job.returnvalue = None;
            job.failed_reason = Some(reason);
            FdbJobStatus::Failed
          }
        };
        if let Some(gid) = group_id
          && let Some(group) = state.groups.get_mut(&(queue, gid))
        {
          group.active = group.active.saturating_sub(1);
          match target {
            FdbJobStatus::Completed => {
              group.completed = group.completed.saturating_add(1);
            }
            FdbJobStatus::Failed => {
              group.failed = group.failed.saturating_add(1);
            }
            _ => {}
          }
          group.remaining = group.remaining.saturating_sub(1);
          if group.remaining == 0 && group.status == "active" {
            group.status = "completed";
          }
        }
        Ok(true)
      })
    }

    fn requeue_expired(&self, _queue: &str, _id: &str, _expiry_ms: i64) -> FdbFuture<'_, bool> {
      Box::pin(async { Ok(false) })
    }

    fn counts(&self, queue: &str) -> FdbFuture<'_, FdbQueueCounts> {
      let queue = queue.to_string();
      Box::pin(async move {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut counts = FdbQueueCounts::default();
        for ((job_queue, _), job) in &state.jobs {
          if *job_queue != queue {
            continue;
          }
          match job.status {
            FdbJobStatus::Pending => counts.backlog = counts.backlog.saturating_add(1),
            FdbJobStatus::Queued => counts.queued = counts.queued.saturating_add(1),
            FdbJobStatus::Active => counts.active = counts.active.saturating_add(1),
            FdbJobStatus::Completed => counts.completed = counts.completed.saturating_add(1),
            FdbJobStatus::Failed => counts.failed = counts.failed.saturating_add(1),
            FdbJobStatus::Cancelled => {}
          }
        }
        Ok(counts)
      })
    }

    fn sweep_expired(&self, _queue: &str) -> FdbFuture<'_, FdbSweepSummary> {
      Box::pin(async { Ok(FdbSweepSummary::default()) })
    }

    fn ready_shards(&self, _queue: &str) -> FdbFuture<'_, Option<Vec<u32>>> {
      Box::pin(async { Ok(Some(Vec::new())) })
    }
  }

  #[tokio::test]
  async fn fdb_queue_service_enqueues_reads_and_reports_readiness() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    assert_eq!(queue.backend_kind(), QueueBackendKind::Fdb);
    assert!(queue.scrape_queue().is_fdb());
    assert!(queue.readiness().await.is_ok());

    let data = ScrapeJobData {
      mode: JobMode::SingleUrls,
      url: "https://example.com/fdb".to_string(),
      team_id: "team-fdb".to_string(),
      priority: Some(12),
      ..ScrapeJobData::default()
    };
    let id = queue
      .add_scrape_job(data.clone(), None)
      .await
      .expect("enqueue fdb job");
    {
      let state = client.state.lock().unwrap_or_else(|e| e.into_inner());
      let job = state
        .jobs
        .get(&(FDB_SCRAPE_QUEUE_NAME.to_string(), id.clone()))
        .expect("stored fdb job");
      assert_eq!(job.status, FdbJobStatus::Queued);
      assert_eq!(job.priority, 12);
      assert_eq!(job.owner.as_deref(), Some("team-fdb"));
      assert_eq!(
        job.payload.get("url"),
        Some(&Value::String("https://example.com/fdb".into()))
      );
      assert_eq!(
        job.payload.get("mode"),
        Some(&Value::String("single_urls".into()))
      );
    }
    assert_eq!(
      queue
        .scrape_queue()
        .get_job_state(&id)
        .await
        .expect("state"),
      JobState::Waiting
    );
    let counts = queue.scrape_queue().get_job_counts().await.expect("counts");
    assert_eq!(counts.waiting, 1);
    assert_eq!(counts.active, 0);

    client.insert_completed(
      FDB_SCRAPE_QUEUE_NAME,
      "done-1",
      serde_json::to_value(&data).unwrap_or(Value::Null),
      serde_json::json!({"markdown": "hello"}),
    );
    let job = queue
      .scrape_queue()
      .get_job("done-1")
      .await
      .expect("read job")
      .expect("job exists");
    assert_eq!(job.id(), "done-1");
    assert_eq!(job.returnvalue(), r#"{"markdown":"hello"}"#);
    assert_eq!(
      job.data().get("url"),
      Some(&Value::String("https://example.com/fdb".into()))
    );

    let metrics = queue.backend_metrics().await.expect("metrics");
    assert!(metrics.contains("nuq_fdb_queue_scrape_job_count{status=\"queued\"} 1"));
    assert!(metrics.contains("firecrawl_nuq_fdb_pending_jobs 1"));

    client
      .fail_health
      .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(queue.readiness().await.is_err());
    client
      .fail_health
      .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(queue.readiness().await.is_ok());
  }

  #[tokio::test]
  async fn fdb_crawl_jobs_use_the_scrape_queue_and_sitemap_camel_case_key() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    let data = ScrapeJobData {
      mode: JobMode::KickoffSitemap,
      url: "https://example.com/sitemap.xml".to_string(),
      sitemap_url: Some("https://example.com/sitemap.xml".to_string()),
      team_id: "team-fdb".to_string(),
      ..ScrapeJobData::default()
    };
    let id = queue
      .add_crawl_job(data, Some(15))
      .await
      .expect("enqueue sitemap kickoff");
    let state = client.state.lock().unwrap_or_else(|e| e.into_inner());
    let job = state
      .jobs
      .get(&(FDB_SCRAPE_QUEUE_NAME.to_string(), id))
      .expect("sitemap job stored in scrape queue");
    assert_eq!(job.priority, 15);
    assert_eq!(
      job.payload.get("sitemapUrl"),
      Some(&Value::String("https://example.com/sitemap.xml".into()))
    );
  }

  fn batch_job(id: &str, url: &str, team: &str, crawl_id: Option<&str>) -> ScrapeJob {
    ScrapeJob {
      job_id: id.to_string(),
      data: ScrapeJobData {
        mode: JobMode::SingleUrls,
        url: url.to_string(),
        team_id: team.to_string(),
        crawl_id: crawl_id.map(str::to_string),
        priority: Some(20),
        ..ScrapeJobData::default()
      },
      priority: Some(20),
    }
  }

  #[tokio::test]
  async fn fdb_batch_scrape_group_records_track_counters_and_completion() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    assert!(
      queue
        .ensure_fdb_group("batch-1", "team-fdb")
        .await
        .expect("ensure group")
    );
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-1")
      .expect("group record");
    assert_eq!(group.owner, "team-fdb");
    assert_eq!(group.status, "active");
    assert_eq!(group.remaining, 0);

    let ids = queue
      .add_scrape_jobs(vec![
        batch_job(
          "batch-job-1",
          "https://example.com/1",
          "team-fdb",
          Some("batch-1"),
        ),
        batch_job(
          "batch-job-2",
          "https://example.com/2",
          "team-fdb",
          Some("batch-1"),
        ),
      ])
      .await
      .expect("enqueue batch jobs");
    assert_eq!(
      ids,
      vec!["batch-job-1".to_string(), "batch-job-2".to_string()]
    );

    // Re-ensuring keeps the persisted group and its counters.
    assert!(
      queue
        .ensure_fdb_group("batch-1", "team-fdb")
        .await
        .expect("ensure again")
    );
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-1")
      .expect("group record");
    assert_eq!((group.remaining, group.queued, group.active), (2, 2, 0));

    let first = client
      .claim_any(FDB_SCRAPE_QUEUE_NAME, "worker-1", Duration::from_secs(90))
      .await
      .expect("claim")
      .expect("first batch job");
    assert_eq!(first.group_id.as_deref(), Some("batch-1"));
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-1")
      .expect("group record");
    assert_eq!((group.queued, group.active, group.remaining), (1, 1, 2));
    assert!(
      client
        .finish(
          FDB_SCRAPE_QUEUE_NAME,
          &first.id,
          "worker-1",
          FdbJobOutcome::Completed(Some(serde_json::json!({"ok": 1}))),
        )
        .await
        .expect("finish first")
    );
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-1")
      .expect("group record");
    assert_eq!(
      (
        group.queued,
        group.active,
        group.completed,
        group.remaining,
        group.status
      ),
      (1, 0, 1, 1, "active")
    );

    let second = client
      .claim_any(FDB_SCRAPE_QUEUE_NAME, "worker-2", Duration::from_secs(90))
      .await
      .expect("claim")
      .expect("second batch job");
    assert!(
      client
        .finish(
          FDB_SCRAPE_QUEUE_NAME,
          &second.id,
          "worker-2",
          FdbJobOutcome::Completed(None),
        )
        .await
        .expect("finish second")
    );
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-1")
      .expect("group record");
    assert_eq!(
      (
        group.queued,
        group.active,
        group.completed,
        group.failed,
        group.remaining,
        group.status
      ),
      (0, 0, 2, 0, 0, "completed")
    );
    // Terminal jobs reject a second finish.
    assert!(
      !client
        .finish(
          FDB_SCRAPE_QUEUE_NAME,
          &second.id,
          "worker-2",
          FdbJobOutcome::Completed(None),
        )
        .await
        .expect("second finish")
    );
  }

  #[tokio::test]
  async fn fdb_page_jobs_with_crawl_id_ensure_group_record() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    // Crawl/batch page jobs carry crawl_id; the queue ensures the group even
    // when a caller did not call ensure_fdb_group first.
    let ids = queue
      .add_scrape_jobs(vec![batch_job(
        "page-1",
        "https://example.com/page",
        "team-fdb",
        Some("auto-group"),
      )])
      .await
      .expect("enqueue page job");
    assert_eq!(ids, vec!["page-1".to_string()]);
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "auto-group")
      .expect("auto-created group");
    assert_eq!(group.owner, "team-fdb");
    assert_eq!(group.remaining, 1);
    assert_eq!(group.queued, 1);
  }

  #[tokio::test]
  async fn fdb_batch_enqueue_failure_is_all_or_nothing() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    queue
      .ensure_fdb_group("batch-fail", "team-fdb")
      .await
      .expect("ensure group");

    client.fail_next_batch.store(true, Ordering::SeqCst);
    let result = queue
      .add_scrape_jobs(vec![
        batch_job(
          "fail-1",
          "https://example.com/fail-1",
          "team-fdb",
          Some("batch-fail"),
        ),
        batch_job(
          "fail-2",
          "https://example.com/fail-2",
          "team-fdb",
          Some("batch-fail"),
        ),
      ])
      .await;
    assert!(matches!(result, Err(QueueError::FoundationDb(_))));
    assert_eq!(client.job_count(), 0);
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-fail")
      .expect("group record");
    assert_eq!((group.remaining, group.queued, group.active), (0, 0, 0));

    // Retrying the same ids after the transient failure publishes both jobs.
    let ids = queue
      .add_scrape_jobs(vec![
        batch_job(
          "fail-1",
          "https://example.com/fail-1",
          "team-fdb",
          Some("batch-fail"),
        ),
        batch_job(
          "fail-2",
          "https://example.com/fail-2",
          "team-fdb",
          Some("batch-fail"),
        ),
      ])
      .await
      .expect("retry batch");
    assert_eq!(ids, vec!["fail-1".to_string(), "fail-2".to_string()]);
    assert_eq!(client.job_count(), 2);
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-fail")
      .expect("group record");
    assert_eq!((group.remaining, group.queued), (2, 2));
  }

  #[tokio::test]
  async fn fdb_batch_duplicate_ids_are_all_or_nothing() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    queue
      .ensure_fdb_group("batch-dup", "team-fdb")
      .await
      .expect("ensure group");
    let first = queue
      .add_scrape_jobs(vec![batch_job(
        "existing",
        "https://example.com/existing",
        "team-fdb",
        Some("batch-dup"),
      )])
      .await
      .expect("first enqueue");
    assert_eq!(first, vec!["existing".to_string()]);

    let result = queue
      .add_scrape_jobs(vec![
        batch_job(
          "fresh",
          "https://example.com/fresh",
          "team-fdb",
          Some("batch-dup"),
        ),
        batch_job(
          "existing",
          "https://example.com/existing",
          "team-fdb",
          Some("batch-dup"),
        ),
      ])
      .await;
    let error = result.expect_err("duplicate batch must fail");
    assert!(
      matches!(&error, QueueError::FoundationDb(message) if message.contains("already exists")),
      "unexpected error: {error}"
    );
    assert!(
      queue
        .scrape_queue()
        .get_job("fresh")
        .await
        .expect("read fresh")
        .is_none()
    );
    assert_eq!(client.job_count(), 1);
    let group = client
      .group(FDB_SCRAPE_QUEUE_NAME, "batch-dup")
      .expect("group record");
    assert_eq!((group.remaining, group.queued), (1, 1));

    // A duplicate within one batch is rejected before anything is stored.
    let result = queue
      .add_scrape_jobs(vec![
        batch_job(
          "same",
          "https://example.com/a",
          "team-fdb",
          Some("batch-dup"),
        ),
        batch_job(
          "same",
          "https://example.com/b",
          "team-fdb",
          Some("batch-dup"),
        ),
      ])
      .await;
    assert!(result.is_err());
    assert!(
      queue
        .scrape_queue()
        .get_job("same")
        .await
        .expect("read same")
        .is_none()
    );
    assert_eq!(client.job_count(), 1);

    // Single enqueue keeps the duplicate contract.
    let single = FdbEnqueueJob {
      id: "single-dup".to_string(),
      owner: Some("team-fdb".to_string()),
      priority: 0,
      zero_data_retention: false,
      payload: serde_json::json!({"mode": "single_urls"}),
    };
    assert!(
      client
        .enqueue(FDB_SCRAPE_QUEUE_NAME, single.clone())
        .await
        .expect("insert single")
    );
    assert!(
      !client
        .enqueue(FDB_SCRAPE_QUEUE_NAME, single)
        .await
        .expect("duplicate single")
    );
  }

  #[tokio::test]
  async fn fdb_crawl_jobs_batch_creates_groups_and_is_all_or_nothing() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    let kickoff = |id: &str, crawl_id: &str| ScrapeJob {
      job_id: id.to_string(),
      data: ScrapeJobData {
        mode: JobMode::Kickoff,
        url: "https://example.com".to_string(),
        team_id: "team-fdb".to_string(),
        crawl_id: Some(crawl_id.to_string()),
        ..ScrapeJobData::default()
      },
      priority: Some(10),
    };

    client.fail_next_batch.store(true, Ordering::SeqCst);
    let result = queue
      .add_crawl_jobs(vec![
        kickoff("kick-1", "crawl-a"),
        kickoff("kick-2", "crawl-b"),
      ])
      .await;
    assert!(matches!(result, Err(QueueError::FoundationDb(_))));
    assert_eq!(client.job_count(), 0);
    for group_id in ["crawl-a", "crawl-b"] {
      let group = client
        .group(FDB_SCRAPE_QUEUE_NAME, group_id)
        .expect("kickoff group");
      assert_eq!((group.remaining, group.queued), (0, 0));
    }

    let ids = queue
      .add_crawl_jobs(vec![
        kickoff("kick-1", "crawl-a"),
        kickoff("kick-2", "crawl-b"),
      ])
      .await
      .expect("retry crawl batch");
    assert_eq!(ids, vec!["kick-1".to_string(), "kick-2".to_string()]);
    assert_eq!(client.job_count(), 2);
    for group_id in ["crawl-a", "crawl-b"] {
      let group = client
        .group(FDB_SCRAPE_QUEUE_NAME, group_id)
        .expect("kickoff group");
      assert_eq!((group.remaining, group.queued), (1, 1));
    }
  }

  #[tokio::test]
  async fn fdb_single_enqueue_failure_leaves_nothing() {
    let client = Arc::new(FakeFdbClient::new());
    let queue = QueueService::connect_fdb(client.clone(), FdbQueueOptions::default());
    let data = ScrapeJobData {
      mode: JobMode::SingleUrls,
      url: "https://example.com/single".to_string(),
      team_id: "team-fdb".to_string(),
      ..ScrapeJobData::default()
    };
    client.fail_next_enqueue.store(true, Ordering::SeqCst);
    assert!(queue.add_scrape_job(data.clone(), None).await.is_err());
    assert_eq!(client.job_count(), 0);
    let id = queue
      .add_scrape_job(data, None)
      .await
      .expect("single retry");
    assert_eq!(client.job_count(), 1);
    assert!(
      queue
        .scrape_queue()
        .get_job(&id)
        .await
        .expect("job")
        .is_some()
    );
  }
}
