//! FoundationDB NuQ queue instances, health, metrics, sweeper and worker
//! loop, ported from `services/worker/nuq-fdb/index.ts`,
//! `services/worker/nuq-fdb-worker.ts`, `services/worker/nuq-worker-runner.ts`
//! and the readiness check of `services/worker/nuq-fdb/client.ts`.
//!
//! The runtime talks to FoundationDB through [`FdbQueueClient`] so the loop,
//! heartbeat, sweeper, metrics and HTTP endpoints are fully testable with an
//! in-memory lease double. On Linux with the `fdb-native` feature,
//! [`crate::fdb_native`] adapts `firecrawl_nuq_fdb::Client` to the trait.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use firecrawl_queue::CrawlStore;
use firecrawl_queue::queue::{
  FDB_CRAWL_FINISHED_QUEUE_NAME, FDB_SCRAPE_QUEUE_NAME, FdbClaimedJob, FdbJobOutcome,
  FdbQueueClient, FdbQueueCounts, FdbQueueOptions, FdbSweepSummary, QueueService,
  format_fdb_pending_metric, format_fdb_queue_metrics,
};
use firecrawl_types::Config;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::crawl_state::CrawlState;
use crate::scrape_job::JobDelay;
use crate::{TeamConcurrencyLimiter, WorkerError, WorkerState};

/// Upstream defaults from `config.ts` and `ops.ts`.
const DEFAULT_READY_SHARDS: u32 = 2048;
const DEFAULT_TIME_BUCKETS: u32 = 16;
const DEFAULT_LEASE_MS: u64 = 90_000;
const DEFAULT_RENEW_INTERVAL_MS: u64 = 15_000;
const DEFAULT_POLL_INITIAL_MS: u64 = 1_500;
const DEFAULT_POLL_RESET_MS: u64 = 500;
const DEFAULT_POLL_MAX_MS: u64 = 10_000;
const DEFAULT_SWEEP_INTERVAL_MS: u64 = 1_000;
const DEFAULT_HEALTH_TIMEOUT_MS: u64 = 1_000;
const DEFAULT_HEALTH_CACHE_MS: u64 = 5_000;
const MAX_DELAY_MS: u64 = 5 * 60 * 1_000;

fn env_u64(name: &str, default: u64) -> u64 {
  std::env::var(name)
    .ok()
    .and_then(|value| value.trim().parse::<u64>().ok())
    .filter(|value| *value > 0)
    .unwrap_or(default)
}

fn env_nonzero(name: &str, default: u32) -> std::num::NonZeroU32 {
  let value = std::env::var(name)
    .ok()
    .and_then(|raw| raw.trim().parse::<u32>().ok())
    .filter(|value| *value > 0)
    .unwrap_or(default);
  std::num::NonZeroU32::new(value).unwrap_or(std::num::NonZeroU32::MIN)
}

/// Runtime tuning for the FDB worker and sweeper. Defaults mirror upstream;
/// tests construct small intervals directly.
#[derive(Debug, Clone)]
pub struct FdbRuntimeConfig {
  pub queue: FdbQueueOptions,
  pub renew_interval: Duration,
  pub poll_initial: Duration,
  pub poll_reset: Duration,
  pub poll_max: Duration,
  pub sweep_interval: Duration,
  pub health_timeout: Duration,
  pub health_cache: Duration,
  pub cluster_file: Option<String>,
}

impl Default for FdbRuntimeConfig {
  fn default() -> Self {
    Self {
      queue: FdbQueueOptions::default(),
      renew_interval: Duration::from_millis(DEFAULT_RENEW_INTERVAL_MS),
      poll_initial: Duration::from_millis(DEFAULT_POLL_INITIAL_MS),
      poll_reset: Duration::from_millis(DEFAULT_POLL_RESET_MS),
      poll_max: Duration::from_millis(DEFAULT_POLL_MAX_MS),
      sweep_interval: Duration::from_millis(DEFAULT_SWEEP_INTERVAL_MS),
      health_timeout: Duration::from_millis(DEFAULT_HEALTH_TIMEOUT_MS),
      health_cache: Duration::from_millis(DEFAULT_HEALTH_CACHE_MS),
      cluster_file: None,
    }
  }
}

impl FdbRuntimeConfig {
  /// Reads `NUQ_FDB_READY_SHARDS`, `NUQ_FDB_TIME_BUCKETS`,
  /// `NUQ_FDB_TIMEOUT_MS` and `FDB_CLUSTER_FILE`. The diagnostic
  /// `NUQ_FDB_DIAGNOSTIC_TIMEOUT_MS` variable is read only by the
  /// `firecrawl-nuq-fdb` executable.
  pub fn from_env() -> Self {
    let mut config = Self::default();
    config.queue.ready_shards = env_nonzero("NUQ_FDB_READY_SHARDS", DEFAULT_READY_SHARDS);
    config.queue.time_buckets = env_nonzero("NUQ_FDB_TIME_BUCKETS", DEFAULT_TIME_BUCKETS);
    let timeout_ms = env_u64("NUQ_FDB_TIMEOUT_MS", 2_000);
    config.queue.operation_timeout = Duration::from_millis(timeout_ms);
    config.queue.lease_ttl = Duration::from_millis(DEFAULT_LEASE_MS);
    config.cluster_file = std::env::var("FDB_CLUSTER_FILE")
      .ok()
      .map(|value| value.trim().to_string())
      .filter(|value| !value.is_empty());
    config
  }
}

/// Worker and sweeper counters exported on the worker's `/metrics`.
#[derive(Debug, Default)]
pub struct FdbRuntimeCounters {
  pub jobs_claimed: AtomicU64,
  pub jobs_completed: AtomicU64,
  pub jobs_failed: AtomicU64,
  pub finish_failures: AtomicU64,
  pub lease_renewals: AtomicU64,
  pub lease_renew_failures: AtomicU64,
  pub sweeps_total: AtomicU64,
  pub sweep_requeued_total: AtomicU64,
  pub sweep_failed_total: AtomicU64,
  pub sweep_errors_total: AtomicU64,
  pub health_failures_total: AtomicU64,
}

impl FdbRuntimeCounters {
  pub fn render_prometheus(&self) -> String {
    let mut text = String::new();
    for (name, help, value) in [
      (
        "firecrawl_nuq_fdb_worker_jobs_claimed_total",
        "Total NuQ FDB jobs claimed by this worker",
        self.jobs_claimed.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_worker_jobs_completed_total",
        "Total NuQ FDB jobs completed by this worker",
        self.jobs_completed.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_worker_jobs_failed_total",
        "Total NuQ FDB jobs failed by this worker",
        self.jobs_failed.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_worker_finish_failures_total",
        "Total terminal writes rejected because the lease was lost",
        self.finish_failures.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_worker_lease_renewals_total",
        "Total successful NuQ FDB lease renewals",
        self.lease_renewals.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_worker_lease_renew_failures_total",
        "Total failed NuQ FDB lease renewals",
        self.lease_renew_failures.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_sweeper_runs_total",
        "Total completed NuQ FDB sweeper passes",
        self.sweeps_total.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_sweeper_requeued_total",
        "Total expired NuQ FDB jobs requeued by the sweeper",
        self.sweep_requeued_total.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_sweeper_failed_total",
        "Total stalled NuQ FDB jobs failed by the sweeper",
        self.sweep_failed_total.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_sweeper_errors_total",
        "Total NuQ FDB sweeper errors",
        self.sweep_errors_total.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_fdb_health_failures_total",
        "Total failed NuQ FDB readiness checks",
        self.health_failures_total.load(Ordering::Relaxed),
      ),
    ] {
      text.push_str(&format!(
        "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}\n"
      ));
    }
    text
  }
}

/// One queue instance (`scrape` or `crawl_finished`).
#[derive(Debug)]
pub struct FdbQueue {
  name: String,
  client: Arc<dyn FdbQueueClient>,
  options: FdbQueueOptions,
}

impl FdbQueue {
  pub fn name(&self) -> &str {
    &self.name
  }

  pub fn options(&self) -> FdbQueueOptions {
    self.options
  }

  /// Claims the next ready job through the client's queue-wide claim
  /// (`getJobToProcess`: random probes plus a sparse-shard occupancy scan).
  pub async fn claim_next(&self, token: &str) -> Result<Option<FdbClaimedJob>, String> {
    self
      .client
      .claim_any(&self.name, token, self.options.lease_ttl)
      .await
  }

  pub async fn renew(&self, id: &str, token: &str) -> Result<bool, String> {
    self
      .client
      .renew(&self.name, id, token, self.options.lease_ttl)
      .await
  }

  pub async fn finish(
    &self,
    id: &str,
    token: &str,
    outcome: FdbJobOutcome,
  ) -> Result<bool, String> {
    self.client.finish(&self.name, id, token, outcome).await
  }

  pub async fn counts(&self) -> Result<FdbQueueCounts, String> {
    self.client.counts(&self.name).await
  }

  pub async fn metrics(&self) -> Result<String, String> {
    let counts = self.counts().await?;
    Ok(format_fdb_queue_metrics(&self.name, &counts))
  }

  pub async fn sweep_expired(&self) -> Result<FdbSweepSummary, String> {
    self.client.sweep_expired(&self.name).await
  }
}

#[derive(Debug, Clone, Copy)]
struct HealthSample {
  checked_at: Instant,
  ok: bool,
}

/// The queue instances, health cache, metrics and sweeper of the FDB runtime
/// (`services/worker/nuq-fdb/index.ts`).
#[derive(Debug)]
pub struct FdbRuntime {
  pub client: Arc<dyn FdbQueueClient>,
  pub config: FdbRuntimeConfig,
  pub scrape: FdbQueue,
  pub crawl_finished: FdbQueue,
  pub counters: Arc<FdbRuntimeCounters>,
  health_cache: Mutex<Option<HealthSample>>,
}

impl FdbRuntime {
  pub fn new(client: Arc<dyn FdbQueueClient>, config: FdbRuntimeConfig) -> Self {
    let scrape = FdbQueue {
      name: FDB_SCRAPE_QUEUE_NAME.to_string(),
      client: Arc::clone(&client),
      options: config.queue,
    };
    let crawl_finished = FdbQueue {
      name: FDB_CRAWL_FINISHED_QUEUE_NAME.to_string(),
      client: Arc::clone(&client),
      options: config.queue,
    };
    Self {
      client,
      config,
      scrape,
      crawl_finished,
      counters: Arc::new(FdbRuntimeCounters::default()),
      health_cache: Mutex::new(None),
    }
  }

  /// `nuqFdbHealthCheck`: cached for `health_cache` (5 s upstream), bounded
  /// by `health_timeout` (1 s upstream). Any error or timeout is unhealthy.
  pub async fn health(&self) -> bool {
    let now = Instant::now();
    {
      let cache = self
        .health_cache
        .lock()
        .unwrap_or_else(|error| error.into_inner());
      if let Some(sample) = *cache
        && now.duration_since(sample.checked_at) < self.config.health_cache
      {
        return sample.ok;
      }
    }
    let ok = matches!(
      tokio::time::timeout(self.config.health_timeout, self.client.health()).await,
      Ok(Ok(_))
    );
    if !ok {
      self
        .counters
        .health_failures_total
        .fetch_add(1, Ordering::Relaxed);
    }
    let mut cache = self
      .health_cache
      .lock()
      .unwrap_or_else(|error| error.into_inner());
    *cache = Some(HealthSample {
      checked_at: Instant::now(),
      ok,
    });
    ok
  }

  /// `nuqFdbGetMetrics`: scrape queue status counts plus the pending-jobs
  /// gauge. Errors propagate so `/metrics` can answer 500 like upstream.
  pub async fn metrics(&self) -> Result<String, String> {
    let counts = self.scrape.counts().await?;
    Ok(format!(
      "{}{}",
      format_fdb_queue_metrics(self.scrape.name(), &counts),
      format_fdb_pending_metric(counts.pending_jobs())
    ))
  }

  /// Runs one sweeper pass over both queues. Individual queue errors are
  /// counted and logged so the loop keeps running.
  pub async fn sweep_once(&self) -> FdbSweepSummary {
    let mut total = FdbSweepSummary::default();
    for queue in [&self.scrape, &self.crawl_finished] {
      match queue.sweep_expired().await {
        Ok(summary) => {
          total = total.merge(summary);
          self
            .counters
            .sweep_requeued_total
            .fetch_add(summary.requeued, Ordering::Relaxed);
          self
            .counters
            .sweep_failed_total
            .fetch_add(summary.failed, Ordering::Relaxed);
        }
        Err(error) => {
          self
            .counters
            .sweep_errors_total
            .fetch_add(1, Ordering::Relaxed);
          tracing::warn!(%error, queue = queue.name(), "NuQ FDB sweep failed");
        }
      }
    }
    self.counters.sweeps_total.fetch_add(1, Ordering::Relaxed);
    total
  }

  /// Starts the periodic sweeper (`getNuqFdbSweeper().start()`).
  pub fn start_sweeper(self: &Arc<Self>) -> SweeperHandle {
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let runtime = Arc::clone(self);
    let interval = self.config.sweep_interval;
    let task = tokio::spawn(async move {
      let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now()
          .checked_add(interval)
          .unwrap_or_else(tokio::time::Instant::now),
        interval,
      );
      ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
      loop {
        tokio::select! {
          biased;
          changed = stop_rx.changed() => {
            if changed.is_err() || *stop_rx.borrow() {
              break;
            }
          }
          _ = ticker.tick() => {
            let summary = runtime.sweep_once().await;
            tracing::debug!(
              scanned = summary.scanned,
              requeued = summary.requeued,
              failed = summary.failed,
              "NuQ FDB sweeper pass complete"
            );
          }
        }
      }
    });
    SweeperHandle {
      stop: stop_tx,
      task: Some(task),
    }
  }
}

/// Handle to the background sweeper task.
pub struct SweeperHandle {
  stop: watch::Sender<bool>,
  task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SweeperHandle {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("SweeperHandle")
      .field("running", &self.task.is_some())
      .finish()
  }
}

impl SweeperHandle {
  pub fn request_stop(&self) {
    let _ = self.stop.send(true);
  }

  pub async fn stop(mut self) {
    let _ = self.stop.send(true);
    if let Some(task) = self.task.take() {
      let _ = task.await;
    }
  }
}

/// What the job handler reported for one claimed FDB job.
#[derive(Debug, Clone, PartialEq)]
pub enum FdbProcessOutcome {
  Completed(Value),
  Failed(String),
  /// A paced crawl page asked to run later; the worker keeps the lease alive
  /// and re-runs the handler after `until_ms`.
  Delayed {
    until_ms: u64,
  },
}

pub type FdbJobHandler = Arc<
  dyn Fn(FdbClaimedJob) -> Pin<Box<dyn Future<Output = FdbProcessOutcome> + Send>> + Send + Sync,
>;

/// Called after a claimed job's terminal outcome is written. Production uses
/// it to record Redis crawl completion markers.
pub type FdbTerminalObserver =
  Arc<dyn Fn(&FdbClaimedJob, bool) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

fn now_ms() -> u64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
    .unwrap_or(0)
}

/// Keeps the lease heartbeat alive for exactly the lifetime of the claimed
/// job; dropping the guard (including a cancelled worker future) aborts the
/// heartbeat task so a dead worker stops renewing its lease.
struct HeartbeatGuard {
  stop: watch::Sender<bool>,
  task: JoinHandle<()>,
}

#[derive(Clone, Copy)]
enum HeartbeatQueue {
  Scrape,
  CrawlFinished,
}

impl HeartbeatGuard {
  fn spawn(runtime: Arc<FdbRuntime>, job_id: String, token: String, queue: HeartbeatQueue) -> Self {
    let (stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(run_heartbeat(runtime, job_id, token, queue, stop_rx));
    Self { stop, task }
  }

  async fn stop(mut self) {
    let _ = self.stop.send(true);
    let _ = (&mut self.task).await;
  }
}

impl Drop for HeartbeatGuard {
  fn drop(&mut self) {
    self.task.abort();
  }
}

async fn run_heartbeat(
  runtime: Arc<FdbRuntime>,
  job_id: String,
  token: String,
  queue: HeartbeatQueue,
  mut stop: watch::Receiver<bool>,
) {
  let interval = runtime.config.renew_interval;
  let mut ticker = tokio::time::interval_at(
    tokio::time::Instant::now()
      .checked_add(interval)
      .unwrap_or_else(tokio::time::Instant::now),
    interval,
  );
  ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  loop {
    tokio::select! {
      biased;
      changed = stop.changed() => {
        if changed.is_err() || *stop.borrow() {
          break;
        }
      }
      _ = ticker.tick() => {
        let renewed = match queue {
          HeartbeatQueue::Scrape => runtime.scrape.renew(&job_id, &token).await,
          HeartbeatQueue::CrawlFinished => {
            runtime.crawl_finished.renew(&job_id, &token).await
          }
        };
        match renewed {
          Ok(true) => {
            runtime.counters.lease_renewals.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(job_id = %job_id, "Renewed NuQ FDB lease");
          }
          Ok(false) => {
            runtime.counters.lease_renew_failures.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(job_id = %job_id, "Failed to renew NuQ FDB lease");
            break;
          }
          Err(error) => {
            runtime.counters.lease_renew_failures.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(%error, job_id = %job_id, "NuQ FDB lease renewal failed");
          }
        }
      }
    }
  }
}

/// The FDB worker loop (`runNuqWorker` for `scrapeQueueFdb`): claims jobs,
/// renews their lease while processing, writes complete/fail outcomes and
/// drains the in-flight job before exiting on shutdown.
pub struct FdbWorker {
  runtime: Arc<FdbRuntime>,
  token_prefix: String,
}

impl std::fmt::Debug for FdbWorker {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("FdbWorker")
      .field("token_prefix", &self.token_prefix)
      .field("config", &self.runtime.config)
      .finish()
  }
}

impl FdbWorker {
  pub fn new(runtime: Arc<FdbRuntime>, token_prefix: impl Into<String>) -> Self {
    Self {
      runtime,
      token_prefix: token_prefix.into(),
    }
  }

  pub fn runtime(&self) -> &Arc<FdbRuntime> {
    &self.runtime
  }

  pub fn counters(&self) -> &Arc<FdbRuntimeCounters> {
    &self.runtime.counters
  }

  pub fn new_token(&self) -> String {
    format!("{}-{}", self.token_prefix, uuid::Uuid::new_v4())
  }

  /// Runs until `shutdown` resolves. An in-flight job is finished and its
  /// terminal outcome written before the loop exits; no new job is claimed
  /// once shutdown has been observed.
  pub async fn run(
    &self,
    handler: FdbJobHandler,
    observer: Option<FdbTerminalObserver>,
    shutdown: impl Future<Output = ()>,
  ) {
    tokio::pin!(shutdown);
    let mut shutting_down = false;
    let mut poll_delay = self.runtime.config.poll_initial;
    loop {
      if shutting_down {
        break;
      }
      let token = self.new_token();
      let claim = self.runtime.scrape.claim_next(&token).await;
      let job = match claim {
        Ok(Some(job)) => {
          poll_delay = self.runtime.config.poll_reset;
          job
        }
        Ok(None) => {
          let delay = poll_delay;
          poll_delay = poll_delay
            .saturating_mul(2)
            .min(self.runtime.config.poll_max);
          tokio::select! {
            biased;
            _ = &mut shutdown => { shutting_down = true; }
            _ = tokio::time::sleep(delay) => {}
          }
          continue;
        }
        Err(error) => {
          tracing::warn!(%error, "NuQ FDB dequeue failed");
          let delay = poll_delay;
          poll_delay = poll_delay
            .saturating_mul(2)
            .min(self.runtime.config.poll_max);
          tokio::select! {
            biased;
            _ = &mut shutdown => { shutting_down = true; }
            _ = tokio::time::sleep(delay) => {}
          }
          continue;
        }
      };

      self
        .runtime
        .counters
        .jobs_claimed
        .fetch_add(1, Ordering::Relaxed);
      tracing::info!(job_id = %job.id, "Acquired NuQ FDB job");

      let heartbeat = HeartbeatGuard::spawn(
        Arc::clone(&self.runtime),
        job.id.clone(),
        token.clone(),
        HeartbeatQueue::Scrape,
      );

      let mut interrupted_while_delayed = false;
      let outcome: Result<Value, String> = loop {
        match handler(job.clone()).await {
          FdbProcessOutcome::Completed(value) => break Ok(value),
          FdbProcessOutcome::Failed(reason) => break Err(reason),
          FdbProcessOutcome::Delayed { until_ms } => {
            let wait_ms = until_ms.saturating_sub(now_ms()).min(MAX_DELAY_MS);
            tracing::debug!(job_id = %job.id, wait_ms, "NuQ FDB job deferred");
            if wait_ms > 0 {
              tokio::select! {
                biased;
                _ = &mut shutdown => {
                  shutting_down = true;
                  interrupted_while_delayed = true;
                  break Err(String::new());
                }
                _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
              }
            }
          }
        }
      };

      heartbeat.stop().await;
      if interrupted_while_delayed {
        // The deferred job was not finished. Stop renewing its lease and let
        // the sweeper requeue it after expiry so another worker retries it.
        tracing::warn!(
          job_id = %job.id,
          "NuQ FDB worker stopped while a job was deferred; leaving the lease for the sweeper"
        );
        break;
      }

      let (success, finish_result) = match &outcome {
        Ok(value) => (
          true,
          self
            .runtime
            .scrape
            .finish(
              &job.id,
              &token,
              FdbJobOutcome::Completed(Some(value.clone())),
            )
            .await,
        ),
        Err(reason) => (
          false,
          self
            .runtime
            .scrape
            .finish(&job.id, &token, FdbJobOutcome::Failed(reason.clone()))
            .await,
        ),
      };
      let terminal_committed = matches!(finish_result, Ok(true));
      match finish_result {
        Ok(true) => {
          if success {
            self
              .runtime
              .counters
              .jobs_completed
              .fetch_add(1, Ordering::Relaxed);
          } else {
            self
              .runtime
              .counters
              .jobs_failed
              .fetch_add(1, Ordering::Relaxed);
          }
        }
        Ok(false) => {
          self
            .runtime
            .counters
            .finish_failures
            .fetch_add(1, Ordering::Relaxed);
          tracing::warn!(job_id = %job.id, "Could not update NuQ FDB job status");
        }
        Err(error) => {
          self
            .runtime
            .counters
            .finish_failures
            .fetch_add(1, Ordering::Relaxed);
          tracing::warn!(%error, job_id = %job.id, "Could not update NuQ FDB job status");
        }
      }

      if terminal_committed && let Some(observer) = &observer {
        observer(&job, success).await;
      }

      tokio::select! {
        biased;
        _ = &mut shutdown => { shutting_down = true; }
        _ = std::future::ready(()) => {}
      }
    }
    tracing::info!("NuQ FDB worker loop stopped");
  }
}

/// How long rendered `/metrics` text is cached. The FDB queue counts scan is
/// comparatively expensive, so repeated scrapes share one backend read.
const FDB_METRICS_CACHE_TTL: Duration = Duration::from_secs(2);

struct FdbHealthServerState {
  runtime: Arc<FdbRuntime>,
  counters: Arc<FdbRuntimeCounters>,
  token: Option<String>,
  metrics_cache: tokio::sync::Mutex<Option<(Instant, String)>>,
}

fn fdb_metrics_response(text: String) -> Response {
  (
    [(
      header::CONTENT_TYPE,
      "text/plain; version=0.0.4; charset=utf-8",
    )],
    text,
  )
    .into_response()
}

async fn health_handler(
  State(state): State<Arc<FdbHealthServerState>>,
) -> (StatusCode, &'static str) {
  if state.runtime.health().await {
    (StatusCode::OK, "OK")
  } else {
    (StatusCode::SERVICE_UNAVAILABLE, "Not OK")
  }
}

async fn metrics_handler(
  State(state): State<Arc<FdbHealthServerState>>,
  headers: axum::http::HeaderMap,
) -> Response {
  if let Err((status, message)) = crate::health::authorize_ops(&headers, state.token.as_deref()) {
    return (status, message).into_response();
  }
  let mut cache = state.metrics_cache.lock().await;
  if let Some((cached_at, text)) = cache.as_ref()
    && cached_at.elapsed() < FDB_METRICS_CACHE_TTL
  {
    return fdb_metrics_response(text.clone());
  }
  match state.runtime.metrics().await {
    Ok(mut text) => {
      text.push_str(&state.counters.render_prometheus());
      text.push_str(&firecrawl_telemetry::render_prometheus());
      *cache = Some((Instant::now(), text.clone()));
      fdb_metrics_response(text)
    }
    Err(error) => {
      tracing::error!(%error, "Failed to collect NuQ FDB metrics");
      (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to collect metrics",
      )
        .into_response()
    }
  }
}

/// Binds the FDB worker's `/health`, `/liveness` and `/metrics` endpoints.
/// `/health` answers 200 `OK` when the cached read-version check succeeds and
/// 500 `Not OK` otherwise, matching `runNuqWorker`. `/metrics` requires
/// `Authorization: Bearer <token>` when `token` is set and is cached briefly.
pub async fn bind_fdb_health_server_with_token(
  runtime: Arc<FdbRuntime>,
  counters: Arc<FdbRuntimeCounters>,
  host: &str,
  port: u16,
  token: Option<String>,
) -> std::io::Result<(SocketAddr, JoinHandle<()>)> {
  crate::health::warn_if_ops_exposed(host, token.as_deref());
  let state = Arc::new(FdbHealthServerState {
    runtime,
    counters,
    token,
    metrics_cache: tokio::sync::Mutex::new(None),
  });
  let router = Router::new()
    .route("/health", get(health_handler))
    .route("/liveness", get(health_handler))
    .route("/metrics", get(metrics_handler))
    .with_state(state);
  let listener = tokio::net::TcpListener::bind((host, port)).await?;
  let address = listener.local_addr()?;
  let task = tokio::spawn(async move {
    if let Err(error) = axum::serve(listener, router).await {
      tracing::error!(%error, "NuQ FDB worker health endpoint stopped");
    }
  });
  Ok((address, task))
}

/// Binds the FDB worker's ops endpoints without a token.
pub async fn bind_fdb_health_server(
  runtime: Arc<FdbRuntime>,
  counters: Arc<FdbRuntimeCounters>,
  host: &str,
  port: u16,
) -> std::io::Result<(SocketAddr, JoinHandle<()>)> {
  bind_fdb_health_server_with_token(runtime, counters, host, port, None).await
}

/// Opens the native FoundationDB client on Linux with the `fdb-native`
/// feature. Other builds return an explicit unavailable error instead of
/// falling back to Redis.
pub async fn open_native_backend(
  config: &Config,
  runtime: &FdbRuntimeConfig,
) -> Result<Arc<dyn FdbQueueClient>, WorkerError> {
  let _ = (config, runtime);
  #[cfg(all(feature = "fdb-native", target_os = "linux"))]
  {
    crate::fdb_native::open(config, runtime).await
  }
  #[cfg(not(all(feature = "fdb-native", target_os = "linux")))]
  {
    Err(WorkerError::FdbUnavailable(
      "NUQ_BACKEND=fdb requires the native FoundationDB build (feature `fdb-native`, Linux)"
        .to_string(),
    ))
  }
}

#[derive(Debug, Default)]
struct RecordingDelay {
  until_ms: AtomicU64,
}

impl JobDelay for RecordingDelay {
  fn defer(
    &self,
    timestamp_ms: u64,
  ) -> Pin<Box<dyn Future<Output = Result<(), bullmq::Error>> + Send + '_>> {
    self.until_ms.store(timestamp_ms, Ordering::Relaxed);
    Box::pin(async { Ok(()) })
  }
}

enum FdbDispatchError {
  Failed(String),
  Delayed { until_ms: u64 },
}

fn dispatch_fdb_payload(
  state: Arc<WorkerState>,
  job_id: String,
  data: Value,
  delay: Arc<RecordingDelay>,
) -> Pin<Box<dyn Future<Output = Result<Value, FdbDispatchError>> + Send>> {
  Box::pin(async move {
    let mode = data
      .get("mode")
      .and_then(Value::as_str)
      .unwrap_or("single_urls")
      .to_string();
    let started = std::time::Instant::now();
    let result = match mode.as_str() {
      "kickoff" => crate::crawl_logic::process_kickoff_job(Arc::clone(&state), job_id, data).await,
      "kickoff_sitemap" => {
        crate::crawl_logic::process_sitemap_job(Arc::clone(&state), job_id, data).await
      }
      _ => {
        if data.get("sitemapUrl").is_some() || data.get("sitemap_url").is_some() {
          crate::crawl_logic::process_sitemap_job(Arc::clone(&state), job_id, data).await
        } else {
          let scrape_delay: Arc<dyn crate::scrape_job::JobDelay> = delay.clone();
          crate::scrape_job::process_scrape_job(Arc::clone(&state), job_id, data, scrape_delay)
            .await
        }
      }
    };
    match result {
      Ok(value) => {
        firecrawl_telemetry::record_job_duration(&mode, "success", started.elapsed().as_secs_f64());
        Ok(value)
      }
      Err(bullmq::Error::Delayed) => {
        let until_ms = delay.until_ms.load(Ordering::Relaxed);
        if until_ms > 0 {
          Err(FdbDispatchError::Delayed { until_ms })
        } else {
          firecrawl_telemetry::record_job_duration(
            &mode,
            "failed",
            started.elapsed().as_secs_f64(),
          );
          Err(FdbDispatchError::Failed(
            "job delayed without a timestamp".to_string(),
          ))
        }
      }
      Err(error) => {
        firecrawl_telemetry::record_job_duration(&mode, "failed", started.elapsed().as_secs_f64());
        Err(FdbDispatchError::Failed(error.to_string()))
      }
    }
  })
}

fn production_handler(state: Arc<WorkerState>) -> FdbJobHandler {
  Arc::new(move |job: FdbClaimedJob| {
    let state = Arc::clone(&state);
    Box::pin(async move {
      let delay = Arc::new(RecordingDelay::default());
      match dispatch_fdb_payload(
        Arc::clone(&state),
        job.id.clone(),
        job.payload.clone(),
        Arc::clone(&delay),
      )
      .await
      {
        Ok(value) => FdbProcessOutcome::Completed(value),
        Err(FdbDispatchError::Delayed { until_ms }) => FdbProcessOutcome::Delayed { until_ms },
        Err(FdbDispatchError::Failed(reason)) => FdbProcessOutcome::Failed(reason),
      }
    })
  })
}

fn production_observer(state: Arc<WorkerState>) -> FdbTerminalObserver {
  Arc::new(move |job: &FdbClaimedJob, success: bool| {
    let state = Arc::clone(&state);
    let crawl_id = job
      .payload
      .get("crawl_id")
      .or_else(|| job.payload.get("crawlId"))
      .and_then(Value::as_str)
      .map(str::to_string);
    let mode = job
      .payload
      .get("mode")
      .and_then(Value::as_str)
      .unwrap_or("single_urls")
      .to_string();
    let job_id = job.id.clone();
    let job_data = state.modules.record.as_ref().map(|_| job.payload.clone());
    Box::pin(async move {
      if mode != "single_urls" {
        return;
      }
      if let Some(data) = job_data {
        match state.queue.scrape_queue().get_job(&job_id).await {
          Ok(Some(job)) => crate::record_in_job_store(&state, &data, &job, success).await,
          Ok(None) => tracing::warn!(%job_id, "Finished job missing for job store recording"),
          Err(error) => tracing::warn!(%job_id, %error, "Failed to read finished job"),
        }
      }
      let Some(crawl_id) = crawl_id else {
        return;
      };
      if !success && let Err(error) = state.redis.jobs_qualified_remove(&crawl_id, &job_id).await {
        tracing::warn!(%error, crawl_id, job_id, "Failed to remove failed job from qualified set");
      }
      if let Err(error) = crate::mark_crawl_job_done(&state, &crawl_id, &job_id, success).await {
        tracing::warn!(%error, crawl_id, job_id, "Failed to record terminal crawl result");
      }
    })
  })
}

fn crawl_id_from_finished_job(job: &FdbClaimedJob) -> Option<String> {
  job.group_id.clone().or_else(|| {
    ["crawlId", "crawl_id", "groupId", "group_id"]
      .iter()
      .find_map(|key| job.payload.get(*key).and_then(Value::as_str))
      .map(str::to_string)
  })
}

async fn run_crawl_finished_loop(
  state: Arc<WorkerState>,
  runtime: Arc<FdbRuntime>,
  worker: Arc<FdbWorker>,
  mut shutdown: watch::Receiver<bool>,
) {
  let mut poll_delay = runtime.config.poll_initial;
  loop {
    if *shutdown.borrow() {
      break;
    }
    let token = worker.new_token();
    let claim = runtime.crawl_finished.claim_next(&token).await;
    let job = match claim {
      Ok(Some(job)) => {
        poll_delay = runtime.config.poll_reset;
        job
      }
      Ok(None) => {
        let delay = poll_delay;
        poll_delay = poll_delay.saturating_mul(2).min(runtime.config.poll_max);
        tokio::select! {
          biased;
          changed = shutdown.changed() => { if changed.is_err() || *shutdown.borrow() { break; } }
          _ = tokio::time::sleep(delay) => {}
        }
        continue;
      }
      Err(error) => {
        tracing::warn!(%error, "NuQ FDB crawl_finished dequeue failed");
        let delay = poll_delay;
        poll_delay = poll_delay.saturating_mul(2).min(runtime.config.poll_max);
        tokio::select! {
          biased;
          changed = shutdown.changed() => { if changed.is_err() || *shutdown.borrow() { break; } }
          _ = tokio::time::sleep(delay) => {}
        }
        continue;
      }
    };
    tracing::info!(job_id = %job.id, "Acquired NuQ FDB crawl_finished job");
    let heartbeat = HeartbeatGuard::spawn(
      Arc::clone(&runtime),
      job.id.clone(),
      token.clone(),
      HeartbeatQueue::CrawlFinished,
    );
    let outcome = match crawl_id_from_finished_job(&job) {
      Some(crawl_id) => crate::crawl_logic::finish_crawl_by_id(&state, &crawl_id)
        .await
        .map_err(|error| error.to_string()),
      None => Err("crawl_finished job is missing its crawl/group id".to_string()),
    };
    heartbeat.stop().await;
    let finished = match outcome {
      Ok(()) => {
        runtime
          .crawl_finished
          .finish(&job.id, &token, FdbJobOutcome::Completed(Some(Value::Null)))
          .await
      }
      Err(reason) => {
        tracing::error!(job_id = %job.id, %reason, "Crawl finished job failed");
        runtime
          .crawl_finished
          .finish(&job.id, &token, FdbJobOutcome::Failed(reason))
          .await
      }
    };
    match finished {
      Ok(true) => {}
      Ok(false) => {
        tracing::warn!(job_id = %job.id, "Could not update crawl_finished job status");
      }
      Err(error) => {
        tracing::warn!(%error, job_id = %job.id, "Could not update crawl_finished job status");
      }
    }
  }
}

/// Runs the NuQ FoundationDB worker until Ctrl-C/SIGTERM. Crawl state stays
/// on Redis, matching the upstream FDB deployment. The queue service handed
/// to the job processors is FDB-backed, so kickoffs and discovered links
/// enqueue onto the same FDB queue.
pub async fn run_fdb_worker(config: Config) -> Result<(), WorkerError> {
  run_fdb_worker_until(config, crate::shutdown_signal()).await
}

/// Runs the NuQ FoundationDB worker until `shutdown` resolves. An in-flight
/// job is finished and its terminal outcome written before the loop exits.
pub async fn run_fdb_worker_until<F>(config: Config, shutdown: F) -> Result<(), WorkerError>
where
  F: Future<Output = ()> + Send,
{
  run_fdb_worker_with_modules(config, shutdown, crate::WorkerModules::default()).await
}

pub(crate) async fn run_fdb_worker_with_modules<F>(
  config: Config,
  shutdown: F,
  modules: crate::WorkerModules,
) -> Result<(), WorkerError>
where
  F: Future<Output = ()> + Send,
{
  let runtime_config = FdbRuntimeConfig::from_env();
  let client = open_native_backend(&config, &runtime_config).await?;
  let queue = QueueService::connect_fdb(Arc::clone(&client), runtime_config.queue);
  let store = CrawlStore::connect(&config)
    .await
    .map_err(crate::queue_error)?;
  let redis = CrawlState::connect(&config).await?;
  let concurrency = TeamConcurrencyLimiter::new(redis.connection());
  let state = Arc::new(WorkerState {
    modules,
    config: config.clone(),
    queue,
    store,
    redis,
    concurrency,
  });
  let runtime = Arc::new(FdbRuntime::new(client, runtime_config));
  let worker = Arc::new(FdbWorker::new(
    Arc::clone(&runtime),
    format!("nuq-fdb-worker-{}", std::process::id()),
  ));

  let sweeper = runtime.start_sweeper();
  let ops = crate::health::OpsEndpointConfig::from_env();
  let (ops_host, ops_port) = ops.bind_address(config.worker_port);
  let health_task = match bind_fdb_health_server_with_token(
    Arc::clone(&runtime),
    Arc::clone(worker.counters()),
    &ops_host,
    ops_port,
    ops.token.clone(),
  )
  .await
  {
    Ok((address, task)) => {
      tracing::info!(
        host = %address.ip(),
        port = address.port(),
        "NuQ FDB worker health endpoint is running"
      );
      Some(task)
    }
    Err(error) => {
      tracing::error!(%error, host = %ops_host, port = ops_port, "Failed to start NuQ FDB worker health endpoint");
      None
    }
  };
  let crawl_sweeper = tokio::spawn(crate::crawl_logic::run_crawl_sweeper(Arc::clone(&state)));
  let (shutdown_tx, shutdown_rx) = watch::channel(false);
  let crawl_finished_task = tokio::spawn(run_crawl_finished_loop(
    Arc::clone(&state),
    Arc::clone(&runtime),
    Arc::clone(&worker),
    shutdown_rx,
  ));
  let handler = production_handler(Arc::clone(&state));
  let observer = production_observer(Arc::clone(&state));
  worker.run(handler, Some(observer), shutdown).await;

  let _ = shutdown_tx.send(true);
  let _ = crawl_finished_task.await;
  crawl_sweeper.abort();
  sweeper.stop().await;
  if let Some(task) = health_task {
    task.abort();
  }
  firecrawl_scrape::shutdown_browser().await;
  tracing::info!("NuQ FDB worker closed");
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use firecrawl_queue::queue::{FdbEnqueueJob, FdbFuture, FdbJobStatus};
  use std::collections::HashMap;
  use std::sync::atomic::{AtomicBool, AtomicUsize};

  fn mock_time_bucket(id: &str, buckets: u32) -> u32 {
    let mut hash: u32 = 0x811c9dc5;
    for unit in id.encode_utf16() {
      hash = (hash ^ u32::from(unit)).wrapping_mul(0x01000193);
    }
    hash.checked_rem(buckets).unwrap_or_default()
  }

  fn wall_ms() -> i64 {
    std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
      .unwrap_or(0)
  }

  #[derive(Debug, Clone)]
  struct MockJob {
    status: FdbJobStatus,
    payload: Value,
    priority: i64,
    created_ms: i64,
    finished_ms: Option<i64>,
    token: Option<String>,
    lease_expires_ms: Option<i64>,
    stalls: u32,
    returnvalue: Option<Value>,
    failed_reason: Option<String>,
    group_id: Option<String>,
  }

  #[derive(Debug, Default)]
  struct MockState {
    jobs: HashMap<(String, String), MockJob>,
  }

  #[derive(Debug)]
  struct MockFdbClient {
    ready_shards: u32,
    state: Mutex<MockState>,
    health_ok: AtomicBool,
    health_delay_ms: AtomicU64,
    scan_support: AtomicBool,
    renew_calls: AtomicU64,
    finish_calls: AtomicU64,
    claim_calls: AtomicU64,
    sweep_calls: AtomicU64,
    counts_calls: AtomicU64,
  }

  impl MockFdbClient {
    fn new(ready_shards: u32) -> Self {
      Self {
        ready_shards,
        state: Mutex::new(MockState::default()),
        health_ok: AtomicBool::new(true),
        health_delay_ms: AtomicU64::new(0),
        scan_support: AtomicBool::new(true),
        renew_calls: AtomicU64::new(0),
        finish_calls: AtomicU64::new(0),
        claim_calls: AtomicU64::new(0),
        sweep_calls: AtomicU64::new(0),
        counts_calls: AtomicU64::new(0),
      }
    }

    fn seed(&self, queue: &str, id: &str, payload: Value, priority: i64) {
      let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
      state.jobs.insert(
        (queue.to_string(), id.to_string()),
        MockJob {
          status: FdbJobStatus::Queued,
          payload,
          priority,
          created_ms: wall_ms(),
          finished_ms: None,
          token: None,
          lease_expires_ms: None,
          stalls: 0,
          returnvalue: None,
          failed_reason: None,
          group_id: None,
        },
      );
    }

    fn job(&self, queue: &str, id: &str) -> Option<MockJob> {
      self
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .get(&(queue.to_string(), id.to_string()))
        .cloned()
    }

    fn set_status(&self, queue: &str, id: &str, status: FdbJobStatus) {
      let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
      if let Some(job) = state.jobs.get_mut(&(queue.to_string(), id.to_string())) {
        job.status = status;
      }
    }
  }

  impl FdbQueueClient for MockFdbClient {
    fn health(&self) -> FdbFuture<'_, i64> {
      Box::pin(async move {
        let delay = self.health_delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
          tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if self.health_ok.load(Ordering::Relaxed) {
          Ok(7)
        } else {
          Err("cluster unavailable".to_string())
        }
      })
    }

    fn enqueue(&self, queue: &str, job: FdbEnqueueJob) -> FdbFuture<'_, bool> {
      let queue = queue.to_string();
      Box::pin(async move {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (queue, job.id);
        if state.jobs.contains_key(&key) {
          return Ok(false);
        }
        state.jobs.insert(
          key,
          MockJob {
            status: FdbJobStatus::Queued,
            payload: job.payload,
            priority: job.priority,
            created_ms: wall_ms(),
            finished_ms: None,
            token: None,
            lease_expires_ms: None,
            stalls: 0,
            returnvalue: None,
            failed_reason: None,
            group_id: None,
          },
        );
        Ok(true)
      })
    }

    fn read_job(
      &self,
      queue: &str,
      id: &str,
    ) -> FdbFuture<'_, Option<firecrawl_queue::queue::FdbJobSnapshot>> {
      let key = (queue.to_string(), id.to_string());
      Box::pin(async move {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(
          state
            .jobs
            .get(&key)
            .map(|job| firecrawl_queue::queue::FdbJobSnapshot {
              status: job.status,
              created_at_ms: job.created_ms,
              priority: job.priority,
              finished_at_ms: job.finished_ms,
              payload_chunks: 1,
              payload: Some(job.payload.clone()),
              returnvalue: job.returnvalue.clone(),
              failed_reason: job.failed_reason.clone(),
            }),
        )
      })
    }

    fn claim_any(
      &self,
      queue: &str,
      token: &str,
      ttl: Duration,
    ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
      let queue = queue.to_string();
      let token = token.to_string();
      Box::pin(async move {
        let shard = {
          let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
          state
            .jobs
            .iter()
            .filter(|((job_queue, _), job)| {
              *job_queue == queue && job.status == FdbJobStatus::Queued
            })
            .min_by(|((_, left_id), left), ((_, right_id), right)| {
              (left.priority, left.created_ms, left_id.as_str()).cmp(&(
                right.priority,
                right.created_ms,
                right_id.as_str(),
              ))
            })
            .map(|((_, id), _)| mock_time_bucket(id, self.ready_shards))
        };
        match shard {
          Some(shard) => self.claim(&queue, shard, &token, ttl).await,
          None => Ok(None),
        }
      })
    }

    fn claim(
      &self,
      queue: &str,
      shard: u32,
      token: &str,
      ttl: Duration,
    ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
      let queue = queue.to_string();
      let token = token.to_string();
      Box::pin(async move {
        self.claim_calls.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = wall_ms();
        let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        let candidate = state
          .jobs
          .iter()
          .filter(|((job_queue, id), job)| {
            *job_queue == queue
              && job.status == FdbJobStatus::Queued
              && mock_time_bucket(id, self.ready_shards) == shard
          })
          .min_by(|((_, left_id), left), ((_, right_id), right)| {
            (left.priority, left.created_ms, left_id.as_str()).cmp(&(
              right.priority,
              right.created_ms,
              right_id.as_str(),
            ))
          })
          .map(|(key, _)| key.clone());
        let Some(key) = candidate else {
          return Ok(None);
        };
        let job = state.jobs.get_mut(&key).ok_or("job vanished")?;
        job.status = FdbJobStatus::Active;
        job.token = Some(token);
        job.lease_expires_ms = Some(now.saturating_add(ttl_ms));
        Ok(Some(FdbClaimedJob {
          id: job_payload_id(&key),
          lease_expires_at_ms: job.lease_expires_ms.unwrap_or(now),
          payload: job.payload.clone(),
          group_id: job.group_id.clone(),
        }))
      })
    }

    fn create_group(&self, _queue: &str, _id: &str, _owner: &str) -> FdbFuture<'_, bool> {
      Box::pin(async { Ok(true) })
    }

    fn renew(&self, queue: &str, id: &str, token: &str, ttl: Duration) -> FdbFuture<'_, bool> {
      let key = (queue.to_string(), id.to_string());
      let token = token.to_string();
      Box::pin(async move {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = wall_ms();
        let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        let Some(job) = state.jobs.get_mut(&key) else {
          return Ok(false);
        };
        if job.status != FdbJobStatus::Active
          || job.token.as_deref() != Some(token.as_str())
          || job.lease_expires_ms.unwrap_or(0) <= now
        {
          return Ok(false);
        }
        job.lease_expires_ms = Some(now.saturating_add(ttl_ms));
        self.renew_calls.fetch_add(1, Ordering::Relaxed);
        Ok(true)
      })
    }

    fn finish(
      &self,
      queue: &str,
      id: &str,
      token: &str,
      outcome: FdbJobOutcome,
    ) -> FdbFuture<'_, bool> {
      let key = (queue.to_string(), id.to_string());
      let token = token.to_string();
      Box::pin(async move {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = wall_ms();
        let Some(job) = state.jobs.get_mut(&key) else {
          return Ok(false);
        };
        let target = match &outcome {
          FdbJobOutcome::Completed(_) => FdbJobStatus::Completed,
          FdbJobOutcome::Failed(_) => FdbJobStatus::Failed,
        };
        if job.status == target && job.token.as_deref() == Some(token.as_str()) {
          return Ok(true);
        }
        if job.status != FdbJobStatus::Active
          || job.token.as_deref() != Some(token.as_str())
          || job.lease_expires_ms.unwrap_or(0) <= now
        {
          return Ok(false);
        }
        job.status = target;
        job.finished_ms = Some(now);
        job.lease_expires_ms = None;
        match outcome {
          FdbJobOutcome::Completed(value) => {
            job.returnvalue = value;
            job.failed_reason = None;
          }
          FdbJobOutcome::Failed(reason) => {
            job.returnvalue = None;
            job.failed_reason = Some(reason);
          }
        }
        self.finish_calls.fetch_add(1, Ordering::Relaxed);
        Ok(true)
      })
    }

    fn requeue_expired(&self, queue: &str, id: &str, expiry_ms: i64) -> FdbFuture<'_, bool> {
      let key = (queue.to_string(), id.to_string());
      Box::pin(async move {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = wall_ms();
        let Some(job) = state.jobs.get_mut(&key) else {
          return Ok(false);
        };
        if job.status != FdbJobStatus::Active
          || job.lease_expires_ms != Some(expiry_ms)
          || expiry_ms > now
          || job.stalls >= 9
        {
          return Ok(false);
        }
        job.status = FdbJobStatus::Queued;
        job.token = None;
        job.lease_expires_ms = None;
        job.stalls = job.stalls.saturating_add(1);
        Ok(true)
      })
    }

    fn counts(&self, queue: &str) -> FdbFuture<'_, FdbQueueCounts> {
      let queue = queue.to_string();
      Box::pin(async move {
        self.counts_calls.fetch_add(1, Ordering::Relaxed);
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

    fn sweep_expired(&self, queue: &str) -> FdbFuture<'_, FdbSweepSummary> {
      let queue = queue.to_string();
      Box::pin(async move {
        self.sweep_calls.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = wall_ms();
        let mut summary = FdbSweepSummary::default();
        let mut keys: Vec<(String, String)> = state
          .jobs
          .iter()
          .filter(|((job_queue, _), job)| {
            *job_queue == queue
              && job.status == FdbJobStatus::Active
              && job.lease_expires_ms.unwrap_or(i64::MAX) <= now
          })
          .map(|(key, _)| key.clone())
          .collect();
        keys.sort();
        for key in keys {
          let Some(job) = state.jobs.get_mut(&key) else {
            continue;
          };
          summary.scanned = summary.scanned.saturating_add(1);
          if job.stalls >= 9 {
            job.status = FdbJobStatus::Failed;
            job.failed_reason = Some("Job stalled too many times".to_string());
            job.finished_ms = Some(now);
            job.lease_expires_ms = None;
            summary.failed = summary.failed.saturating_add(1);
          } else {
            job.status = FdbJobStatus::Queued;
            job.token = None;
            job.lease_expires_ms = None;
            job.stalls = job.stalls.saturating_add(1);
            summary.requeued = summary.requeued.saturating_add(1);
          }
        }
        Ok(summary)
      })
    }

    fn ready_shards(&self, queue: &str) -> FdbFuture<'_, Option<Vec<u32>>> {
      let queue = queue.to_string();
      Box::pin(async move {
        if !self.scan_support.load(Ordering::Relaxed) {
          return Ok(None);
        }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut shards: Vec<u32> = state
          .jobs
          .iter()
          .filter(|((job_queue, _), job)| *job_queue == queue && job.status == FdbJobStatus::Queued)
          .map(|((_, id), _)| mock_time_bucket(id, self.ready_shards))
          .collect();
        shards.sort_unstable();
        shards.dedup();
        Ok(Some(shards))
      })
    }
  }

  fn job_payload_id(key: &(String, String)) -> String {
    key.1.clone()
  }

  fn test_config() -> FdbRuntimeConfig {
    FdbRuntimeConfig {
      queue: FdbQueueOptions {
        ready_shards: std::num::NonZeroU32::new(8).unwrap_or(std::num::NonZeroU32::MIN),
        time_buckets: std::num::NonZeroU32::new(2).unwrap_or(std::num::NonZeroU32::MIN),
        lease_ttl: Duration::from_millis(120),
        operation_timeout: Duration::from_millis(200),
      },
      renew_interval: Duration::from_millis(15),
      poll_initial: Duration::from_millis(5),
      poll_reset: Duration::from_millis(2),
      poll_max: Duration::from_millis(20),
      sweep_interval: Duration::from_millis(10),
      health_timeout: Duration::from_millis(40),
      health_cache: Duration::from_millis(20),
      cluster_file: None,
    }
  }

  async fn wait_until(mut condition: impl FnMut() -> bool) {
    for _ in 0..1000 {
      if condition() {
        return;
      }
      tokio::time::sleep(Duration::from_millis(2)).await;
    }
  }

  fn scrape_payload(url: &str) -> Value {
    serde_json::json!({
      "mode": "single_urls",
      "url": url,
      "team_id": "team-1",
      "scrapeOptions": {},
      "internalOptions": {}
    })
  }

  #[tokio::test]
  async fn fdb_worker_claims_completes_and_observes_terminal_outcome() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-1",
      scrape_payload("https://a.test"),
      0,
    );
    let runtime = Arc::new(FdbRuntime::new(client.clone(), test_config()));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let calls = Arc::new(AtomicUsize::new(0));
    let handler: FdbJobHandler = {
      let calls = Arc::clone(&calls);
      Arc::new(move |job: FdbClaimedJob| {
        let calls = Arc::clone(&calls);
        Box::pin(async move {
          calls.fetch_add(1, Ordering::Relaxed);
          assert_eq!(job.id, "job-1");
          FdbProcessOutcome::Completed(serde_json::json!({"markdown": "ok"}))
        })
      })
    };
    let observed: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let observer: FdbTerminalObserver = {
      let observed = Arc::clone(&observed);
      Arc::new(move |job: &FdbClaimedJob, success: bool| {
        let observed = Arc::clone(&observed);
        let id = job.id.clone();
        Box::pin(async move {
          observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, success));
        })
      })
    };
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn({
      let worker = worker;
      async move {
        worker
          .run(handler, Some(observer), async move {
            let mut rx = rx;
            let _ = rx.wait_for(|stop| *stop).await;
          })
          .await;
      }
    });
    wait_until(|| {
      client
        .job(FDB_SCRAPE_QUEUE_NAME, "job-1")
        .is_some_and(|job| job.status == FdbJobStatus::Completed)
    })
    .await;
    let _ = tx.send(true);
    task.await.expect("worker exits");
    let job = client
      .job(FDB_SCRAPE_QUEUE_NAME, "job-1")
      .expect("job exists");
    assert_eq!(job.returnvalue, Some(serde_json::json!({"markdown": "ok"})));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
      *observed.lock().unwrap_or_else(|e| e.into_inner()),
      vec![("job-1".to_string(), true)]
    );
    assert_eq!(runtime.counters.jobs_claimed.load(Ordering::Relaxed), 1);
    assert_eq!(runtime.counters.jobs_completed.load(Ordering::Relaxed), 1);
  }

  #[tokio::test]
  async fn fdb_worker_fails_job_with_reason_and_continues() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-a",
      scrape_payload("https://a.test"),
      0,
    );
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-b",
      scrape_payload("https://b.test"),
      1,
    );
    let runtime = Arc::new(FdbRuntime::new(client.clone(), test_config()));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let handler: FdbJobHandler = Arc::new(|job: FdbClaimedJob| {
      Box::pin(async move {
        if job.id == "job-a" {
          FdbProcessOutcome::Failed("boom".to_string())
        } else {
          FdbProcessOutcome::Completed(serde_json::json!({"ok": true}))
        }
      })
    });
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
      worker
        .run(handler, None, async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    wait_until(|| {
      client
        .job(FDB_SCRAPE_QUEUE_NAME, "job-a")
        .is_some_and(|job| job.status == FdbJobStatus::Failed)
        && client
          .job(FDB_SCRAPE_QUEUE_NAME, "job-b")
          .is_some_and(|job| job.status == FdbJobStatus::Completed)
    })
    .await;
    let _ = tx.send(true);
    task.await.expect("worker exits");
    let failed = client.job(FDB_SCRAPE_QUEUE_NAME, "job-a").expect("job-a");
    assert_eq!(failed.failed_reason.as_deref(), Some("boom"));
    let completed = client.job(FDB_SCRAPE_QUEUE_NAME, "job-b").expect("job-b");
    assert_eq!(completed.returnvalue, Some(serde_json::json!({"ok": true})));
    assert_eq!(runtime.counters.jobs_failed.load(Ordering::Relaxed), 1);
    assert_eq!(runtime.counters.jobs_completed.load(Ordering::Relaxed), 1);
  }

  #[tokio::test]
  async fn fdb_worker_heartbeat_renews_lease_while_processing() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-h",
      scrape_payload("https://h.test"),
      0,
    );
    let mut config = test_config();
    config.queue.lease_ttl = Duration::from_millis(70);
    config.renew_interval = Duration::from_millis(12);
    let runtime = Arc::new(FdbRuntime::new(client.clone(), config));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let handler: FdbJobHandler = Arc::new(|_job: FdbClaimedJob| {
      Box::pin(async move {
        tokio::time::sleep(Duration::from_millis(130)).await;
        FdbProcessOutcome::Completed(serde_json::json!({"slow": true}))
      })
    });
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
      worker
        .run(handler, None, async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    wait_until(|| {
      client
        .job(FDB_SCRAPE_QUEUE_NAME, "job-h")
        .is_some_and(|job| job.status == FdbJobStatus::Completed)
    })
    .await;
    let _ = tx.send(true);
    task.await.expect("worker exits");
    let job = client.job(FDB_SCRAPE_QUEUE_NAME, "job-h").expect("job");
    assert_eq!(job.returnvalue, Some(serde_json::json!({"slow": true})));
    assert!(
      client.renew_calls.load(Ordering::Relaxed) >= 3,
      "heartbeat renewed the lease: {}",
      client.renew_calls.load(Ordering::Relaxed)
    );
    assert!(runtime.counters.lease_renewals.load(Ordering::Relaxed) >= 3);
  }

  #[tokio::test]
  async fn two_workers_killed_lease_holder_recovers_single_terminal_outcome() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-r",
      scrape_payload("https://r.test"),
      0,
    );
    let mut config = test_config();
    config.queue.lease_ttl = Duration::from_millis(60);
    let runtime = Arc::new(FdbRuntime::new(client.clone(), config));
    // Worker A claims the job and blocks in its handler. It renews its lease
    // while alive, so termination must abort the heartbeat with the worker.
    let started = Arc::new(tokio::sync::Notify::new());
    let worker_a = FdbWorker::new(Arc::clone(&runtime), "worker-a");
    let handler_a: FdbJobHandler = {
      let started = Arc::clone(&started);
      Arc::new(move |_job: FdbClaimedJob| {
        let started = Arc::clone(&started);
        Box::pin(async move {
          started.notify_one();
          tokio::time::sleep(Duration::from_secs(10)).await;
          FdbProcessOutcome::Completed(serde_json::json!({"winner": "a"}))
        })
      })
    };
    let (shutdown_a, rx_a) = watch::channel(false);
    let task_a = tokio::spawn(async move {
      worker_a
        .run(handler_a, None, async move {
          let mut rx = rx_a;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    started.notified().await;
    let held = client.job(FDB_SCRAPE_QUEUE_NAME, "job-r").expect("job");
    assert_eq!(held.status, FdbJobStatus::Active);
    assert!(
      held
        .token
        .as_deref()
        .is_some_and(|token| token.starts_with("worker-a-"))
    );
    // Terminate the lease holder: abort the worker task and its heartbeat.
    task_a.abort();
    let _ = task_a.await;
    let _ = shutdown_a.send(true);

    // Its lease expires and the sweeper recovers the job once.
    tokio::time::sleep(Duration::from_millis(90)).await;
    let sweep = runtime.sweep_once().await;
    assert_eq!(sweep.requeued, 1);
    let requeued = client.job(FDB_SCRAPE_QUEUE_NAME, "job-r").expect("job");
    assert_eq!(requeued.status, FdbJobStatus::Queued);
    assert_eq!(requeued.stalls, 1);
    // A second sweep does not requeue it again.
    assert_eq!(runtime.sweep_once().await.requeued, 0);

    // Worker B claims the recovered job and completes it.
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-b");
    let handler: FdbJobHandler = Arc::new(|_job: FdbClaimedJob| {
      Box::pin(async move { FdbProcessOutcome::Completed(serde_json::json!({"winner": "b"})) })
    });
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
      worker
        .run(handler, None, async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    wait_until(|| {
      client
        .job(FDB_SCRAPE_QUEUE_NAME, "job-r")
        .is_some_and(|job| job.status == FdbJobStatus::Completed)
    })
    .await;
    let _ = tx.send(true);
    task.await.expect("worker B exits");

    // Worker A's late finalization is rejected; the terminal outcome is B's.
    let late = runtime
      .scrape
      .finish(
        "job-r",
        "worker-a-stale",
        FdbJobOutcome::Completed(Some(serde_json::json!({"winner": "a"}))),
      )
      .await
      .expect("late finish");
    assert!(!late);
    let job = client.job(FDB_SCRAPE_QUEUE_NAME, "job-r").expect("job");
    assert_eq!(job.status, FdbJobStatus::Completed);
    assert_eq!(job.returnvalue, Some(serde_json::json!({"winner": "b"})));
    assert_eq!(runtime.counters.jobs_completed.load(Ordering::Relaxed), 1);
  }

  #[tokio::test]
  async fn fdb_runtime_start_sweeper_requeues_expired_lease() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-s",
      scrape_payload("https://s.test"),
      0,
    );
    let mut config = test_config();
    config.queue.lease_ttl = Duration::from_millis(50);
    config.sweep_interval = Duration::from_millis(10);
    let runtime = Arc::new(FdbRuntime::new(client.clone(), config));
    let claimed = runtime
      .scrape
      .claim_next("token-dead")
      .await
      .expect("claim")
      .expect("job");
    assert_eq!(claimed.id, "job-s");
    let sweeper = runtime.start_sweeper();
    wait_until(|| {
      client
        .job(FDB_SCRAPE_QUEUE_NAME, "job-s")
        .is_some_and(|job| job.status == FdbJobStatus::Queued && job.stalls == 1)
    })
    .await;
    sweeper.stop().await;
    assert!(runtime.counters.sweeps_total.load(Ordering::Relaxed) >= 1);
    assert!(
      runtime
        .counters
        .sweep_requeued_total
        .load(Ordering::Relaxed)
        >= 1
    );
    assert!(client.sweep_calls.load(Ordering::Relaxed) >= 2);
  }

  #[tokio::test]
  async fn fdb_runtime_metrics_and_health_cache_match_upstream() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "q1",
      scrape_payload("https://q1.test"),
      0,
    );
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "q2",
      scrape_payload("https://q2.test"),
      1,
    );
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "a1",
      scrape_payload("https://a1.test"),
      2,
    );
    client.set_status(FDB_SCRAPE_QUEUE_NAME, "a1", FdbJobStatus::Active);
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "c1",
      scrape_payload("https://c1.test"),
      3,
    );
    client.set_status(FDB_SCRAPE_QUEUE_NAME, "c1", FdbJobStatus::Completed);
    let mut config = test_config();
    config.health_cache = Duration::from_millis(25);
    config.health_timeout = Duration::from_millis(20);
    let runtime = FdbRuntime::new(client.clone(), config);
    let metrics = runtime.metrics().await.expect("metrics");
    assert!(metrics.contains("nuq_fdb_queue_scrape_job_count{status=\"queued\"} 2"));
    assert!(metrics.contains("nuq_fdb_queue_scrape_job_count{status=\"active\"} 1"));
    assert!(metrics.contains("nuq_fdb_queue_scrape_job_count{status=\"completed\"} 1"));
    assert!(metrics.contains("nuq_fdb_queue_scrape_job_count{status=\"failed\"} 0"));
    assert!(metrics.contains("nuq_fdb_queue_scrape_job_count{status=\"backlog\"} 0"));
    assert!(metrics.contains("firecrawl_nuq_fdb_pending_jobs 3"));

    assert!(runtime.health().await);
    client.health_ok.store(false, Ordering::Relaxed);
    assert!(runtime.health().await, "cached healthy result within 25ms");
    tokio::time::sleep(Duration::from_millis(35)).await;
    assert!(!runtime.health().await);
    assert!(
      runtime
        .counters
        .health_failures_total
        .load(Ordering::Relaxed)
        >= 1
    );

    client.health_ok.store(true, Ordering::Relaxed);
    client.health_delay_ms.store(80, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(35)).await;
    let started = Instant::now();
    assert!(!runtime.health().await);
    assert!(started.elapsed() < Duration::from_millis(70));
    client.health_delay_ms.store(0, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(35)).await;
    assert!(runtime.health().await);
  }

  #[tokio::test]
  async fn fdb_health_server_reports_health_and_metrics() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "m1",
      scrape_payload("https://m.test"),
      0,
    );
    let mut config = test_config();
    config.health_cache = Duration::from_millis(10);
    let runtime = Arc::new(FdbRuntime::new(client.clone(), config));
    let counters = Arc::clone(&runtime.counters);
    counters.jobs_claimed.fetch_add(2, Ordering::Relaxed);
    let (address, task) = bind_fdb_health_server(runtime, counters, "127.0.0.1", 0)
      .await
      .expect("bind health server");
    let http = reqwest::Client::new();
    let base = format!("http://{address}");
    let health = http
      .get(format!("{base}/health"))
      .send()
      .await
      .expect("health");
    assert_eq!(health.status(), reqwest::StatusCode::OK);
    assert_eq!(health.text().await.unwrap_or_default(), "OK");

    let metrics = http
      .get(format!("{base}/metrics"))
      .send()
      .await
      .expect("metrics")
      .text()
      .await
      .unwrap_or_default();
    assert!(metrics.contains("nuq_fdb_queue_scrape_job_count{status=\"queued\"} 1"));
    assert!(metrics.contains("firecrawl_nuq_fdb_pending_jobs 1"));
    assert!(metrics.contains("firecrawl_nuq_fdb_worker_jobs_claimed_total 2"));

    client.health_ok.store(false, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let health = http
      .get(format!("{base}/health"))
      .send()
      .await
      .expect("health");
    assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(health.text().await.unwrap_or_default(), "Not OK");
    task.abort();
  }

  #[tokio::test]
  async fn fdb_health_server_token_and_metrics_cache_limit_backend_work() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "m1",
      scrape_payload("https://m.test"),
      0,
    );
    let runtime = Arc::new(FdbRuntime::new(client.clone(), test_config()));
    let counters = Arc::clone(&runtime.counters);
    let (address, task) = bind_fdb_health_server_with_token(
      runtime,
      counters,
      "127.0.0.1",
      0,
      Some("ops-secret".to_string()),
    )
    .await
    .expect("bind health server");
    let http = reqwest::Client::new();
    let base = format!("http://{address}");

    let health = http
      .get(format!("{base}/health"))
      .send()
      .await
      .expect("health");
    assert_eq!(health.status(), reqwest::StatusCode::OK);

    let unauthorized = http
      .get(format!("{base}/metrics"))
      .send()
      .await
      .expect("metrics without token");
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    let wrong = http
      .get(format!("{base}/metrics"))
      .bearer_auth("wrong")
      .send()
      .await
      .expect("metrics wrong token");
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(client.counts_calls.load(Ordering::Relaxed), 0);

    for _ in 0..3 {
      let metrics = http
        .get(format!("{base}/metrics"))
        .bearer_auth("ops-secret")
        .send()
        .await
        .expect("metrics");
      assert_eq!(metrics.status(), reqwest::StatusCode::OK);
      let text = metrics.text().await.unwrap_or_default();
      assert!(text.contains("nuq_fdb_queue_scrape_job_count{status=\"queued\"} 1"));
    }
    assert_eq!(
      client.counts_calls.load(Ordering::Relaxed),
      1,
      "metrics probes within the cache TTL should share one FDB counts scan"
    );
    task.abort();
  }

  #[tokio::test]
  async fn fdb_worker_graceful_shutdown_finishes_inflight_job_only() {
    let client = Arc::new(MockFdbClient::new(1));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-1",
      scrape_payload("https://1.test"),
      0,
    );
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-2",
      scrape_payload("https://2.test"),
      1,
    );
    let mut config = test_config();
    config.queue.ready_shards = std::num::NonZeroU32::new(1).unwrap_or(std::num::NonZeroU32::MIN);
    let runtime = Arc::new(FdbRuntime::new(client.clone(), config));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let started = Arc::new(tokio::sync::Notify::new());
    let handler: FdbJobHandler = {
      let started = Arc::clone(&started);
      Arc::new(move |_job: FdbClaimedJob| {
        let started = Arc::clone(&started);
        Box::pin(async move {
          started.notify_one();
          tokio::time::sleep(Duration::from_millis(60)).await;
          FdbProcessOutcome::Completed(serde_json::json!({"done": true}))
        })
      })
    };
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
      worker
        .run(handler, None, async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    started.notified().await;
    let _ = tx.send(true);
    task.await.expect("worker exits after draining");
    let first = client.job(FDB_SCRAPE_QUEUE_NAME, "job-1").expect("job-1");
    assert_eq!(first.status, FdbJobStatus::Completed);
    assert_eq!(first.returnvalue, Some(serde_json::json!({"done": true})));
    let second = client.job(FDB_SCRAPE_QUEUE_NAME, "job-2").expect("job-2");
    assert_eq!(second.status, FdbJobStatus::Queued);
  }

  #[tokio::test]
  async fn fdb_worker_shutdown_interrupts_a_long_deferred_wait() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-deferred",
      scrape_payload("https://deferred.test"),
      0,
    );
    let runtime = Arc::new(FdbRuntime::new(client.clone(), test_config()));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let started = Arc::new(tokio::sync::Notify::new());
    let handler: FdbJobHandler = {
      let started = Arc::clone(&started);
      Arc::new(move |_job: FdbClaimedJob| {
        let started = Arc::clone(&started);
        Box::pin(async move {
          started.notify_one();
          FdbProcessOutcome::Delayed {
            until_ms: now_ms().saturating_add(MAX_DELAY_MS),
          }
        })
      })
    };
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
      worker
        .run(handler, None, async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    started.notified().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let shutdown_at = Instant::now();
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(1), task)
      .await
      .expect("shutdown must interrupt the deferred wait")
      .expect("worker task");
    assert!(
      shutdown_at.elapsed() < Duration::from_millis(500),
      "worker waited {:?} after shutdown",
      shutdown_at.elapsed()
    );
    let job = client
      .job(FDB_SCRAPE_QUEUE_NAME, "job-deferred")
      .expect("job");
    assert_eq!(
      job.status,
      FdbJobStatus::Active,
      "deferred job stays leased for the sweeper instead of being marked failed"
    );
  }

  #[tokio::test]
  async fn fdb_worker_retries_delayed_job_under_same_lease() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-d",
      scrape_payload("https://d.test"),
      0,
    );
    let runtime = Arc::new(FdbRuntime::new(client.clone(), test_config()));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let calls = Arc::new(AtomicUsize::new(0));
    let handler: FdbJobHandler = {
      let calls = Arc::clone(&calls);
      Arc::new(move |_job: FdbClaimedJob| {
        let calls = Arc::clone(&calls);
        Box::pin(async move {
          let attempt = calls.fetch_add(1, Ordering::Relaxed);
          if attempt == 0 {
            FdbProcessOutcome::Delayed {
              until_ms: now_ms().saturating_add(25),
            }
          } else {
            FdbProcessOutcome::Completed(serde_json::json!({"attempt": attempt}))
          }
        })
      })
    };
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
      worker
        .run(handler, None, async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    wait_until(|| {
      client
        .job(FDB_SCRAPE_QUEUE_NAME, "job-d")
        .is_some_and(|job| job.status == FdbJobStatus::Completed)
    })
    .await;
    let _ = tx.send(true);
    task.await.expect("worker exits");
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let job = client.job(FDB_SCRAPE_QUEUE_NAME, "job-d").expect("job");
    assert_eq!(job.returnvalue, Some(serde_json::json!({"attempt": 1})));
  }

  #[tokio::test]
  async fn fdb_worker_shutdown_interrupts_delayed_wait_without_finishing() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "job-delayed",
      scrape_payload("https://slow.test"),
      0,
    );
    let runtime = Arc::new(FdbRuntime::new(client.clone(), test_config()));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let started = Arc::new(tokio::sync::Notify::new());
    let handler: FdbJobHandler = {
      let started = Arc::clone(&started);
      Arc::new(move |_job: FdbClaimedJob| {
        let started = Arc::clone(&started);
        Box::pin(async move {
          started.notify_one();
          FdbProcessOutcome::Delayed {
            until_ms: now_ms().saturating_add(60_000),
          }
        })
      })
    };
    let observed = Arc::new(AtomicUsize::new(0));
    let observer: FdbTerminalObserver = {
      let observed = Arc::clone(&observed);
      Arc::new(move |_job: &FdbClaimedJob, _success: bool| {
        let observed = Arc::clone(&observed);
        Box::pin(async move {
          observed.fetch_add(1, Ordering::Relaxed);
        })
      })
    };
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
      worker
        .run(handler, Some(observer), async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        })
        .await;
    });
    started.notified().await;
    // Give the worker a moment to enter the deferred wait before shutting down.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), task)
      .await
      .expect("shutdown interrupts the deferred wait")
      .expect("worker exits");
    let job = client
      .job(FDB_SCRAPE_QUEUE_NAME, "job-delayed")
      .expect("job");
    assert_eq!(job.status, FdbJobStatus::Active);
    assert_eq!(client.finish_calls.load(Ordering::Relaxed), 0);
    assert_eq!(observed.load(Ordering::Relaxed), 0);
    assert_eq!(runtime.counters.jobs_completed.load(Ordering::Relaxed), 0);
    assert_eq!(runtime.counters.jobs_failed.load(Ordering::Relaxed), 0);
  }

  #[tokio::test]
  async fn claim_next_picks_lowest_priority_job_across_shards() {
    let client = Arc::new(MockFdbClient::new(8));
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "later",
      scrape_payload("https://l.test"),
      5,
    );
    client.seed(
      FDB_SCRAPE_QUEUE_NAME,
      "urgent",
      scrape_payload("https://u.test"),
      1,
    );
    let runtime = FdbRuntime::new(client.clone(), test_config());
    let claimed = runtime
      .scrape
      .claim_next("token")
      .await
      .expect("claim")
      .expect("job");
    assert_eq!(claimed.id, "urgent");
  }

  #[tokio::test]
  async fn crawl_finished_loop_completes_group_job() {
    // Exercises the crawl_finished claim/finish path with a group id and a
    // handler stub that stands in for finish_crawl_by_id's crawl lookup.
    let client = Arc::new(MockFdbClient::new(4));
    client.seed(
      FDB_CRAWL_FINISHED_QUEUE_NAME,
      "fin-1",
      serde_json::json!({}),
      0,
    );
    {
      let mut state = client.state.lock().unwrap_or_else(|e| e.into_inner());
      if let Some(job) = state.jobs.get_mut(&(
        FDB_CRAWL_FINISHED_QUEUE_NAME.to_string(),
        "fin-1".to_string(),
      )) {
        job.group_id = Some("crawl-42".to_string());
      }
    }
    let runtime = Arc::new(FdbRuntime::new(client.clone(), test_config()));
    let worker = FdbWorker::new(Arc::clone(&runtime), "worker-test");
    let token = worker.new_token();
    let job = runtime
      .crawl_finished
      .claim_next(&token)
      .await
      .expect("claim")
      .expect("crawl_finished job");
    assert_eq!(job.id, "fin-1");
    assert_eq!(
      crawl_id_from_finished_job(&job).as_deref(),
      Some("crawl-42")
    );
    assert!(
      runtime
        .crawl_finished
        .finish(&job.id, &token, FdbJobOutcome::Completed(Some(Value::Null)))
        .await
        .expect("finish")
    );
    assert_eq!(
      client
        .job(FDB_CRAWL_FINISHED_QUEUE_NAME, "fin-1")
        .map(|job| job.status),
      Some(FdbJobStatus::Completed)
    );
  }

  #[cfg(not(all(feature = "fdb-native", target_os = "linux")))]
  #[tokio::test]
  async fn native_backend_open_is_unavailable_on_non_native_builds() {
    let config = Config::from_env();
    let error = open_native_backend(&config, &FdbRuntimeConfig::default())
      .await
      .expect_err("non-native build rejects FDB backend");
    assert!(matches!(error, WorkerError::FdbUnavailable(_)));
  }
}
