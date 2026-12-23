//! The NuQ reconciler role, ported from
//! `apps/api/src/services/worker/nuq-reconciler-worker.ts` and the durable
//! completion-marker repair of `lib/crawl-redis.ts`.
//!
//! Every tick repairs:
//! 1. crawl completion markers queued after a failed `addCrawlJobDone` write
//!    (`crawl-job-done-repair` Redis hash, same key and JSON shape as
//!    upstream),
//! 2. expired Redis team concurrency leases (`reconcile_team_leases`),
//! 3. expired FoundationDB queue leases through the queue backend's sweeper
//!    when the process runs with `NUQ_BACKEND=fdb`.
//!
//! The loop, counters and HTTP endpoints are exercised through the
//! [`ReconcilerBackend`] trait; [`RedisReconcilerBackend`] is the production
//! implementation.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use firecrawl_queue::CrawlStore;
use firecrawl_queue::concurrency_repair::{ReconcileSummary, reconcile_team_leases};
use firecrawl_queue::queue::{
  FDB_CRAWL_FINISHED_QUEUE_NAME, FDB_SCRAPE_QUEUE_NAME, QueueBackendKind, QueueService,
};
use firecrawl_types::Config;
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};

use crate::WorkerError;
use crate::crawl_state::CrawlState;

/// Redis hash of crawl completion markers that could not be written, matching
/// `CRAWL_JOB_DONE_REPAIR_KEY` in `lib/crawl-redis.ts`.
pub const CRAWL_JOB_DONE_REPAIR_KEY: &str = "crawl-job-done-repair";
/// Entries per `HSCAN` batch (`CRAWL_JOB_DONE_REPAIR_BATCH`).
pub const CRAWL_JOB_DONE_REPAIR_BATCH: usize = 100;
/// Backlog warning threshold (`CRAWL_JOB_DONE_REPAIR_MAX`).
pub const CRAWL_JOB_DONE_REPAIR_MAX: i64 = 10_000;
/// Default reconciliation interval (`RECONCILER_INTERVAL_MS = 60 * 1000`).
pub const RECONCILER_INTERVAL: Duration = Duration::from_secs(60);
/// Default reconciler HTTP port (`NUQ_RECONCILER_WORKER_PORT`).
pub const DEFAULT_RECONCILER_PORT: u16 = 3012;
/// How long a `/ready` probe result is cached so repeated probes do not each
/// run the backend health check.
const READY_CACHE_TTL: Duration = Duration::from_secs(1);

/// One queued crawl completion marker, byte-compatible with upstream's
/// `crawlJobDoneRepairEntrySchema`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrawlDoneRepairEntry {
  pub id: String,
  pub job_id: String,
  pub success: bool,
  pub at: i64,
}

impl CrawlDoneRepairEntry {
  pub fn new(id: &str, job_id: &str, success: bool) -> Self {
    Self {
      id: id.to_string(),
      job_id: job_id.to_string(),
      success,
      at: now_ms(),
    }
  }

  fn field(&self) -> String {
    format!("{}:{}", self.id, self.job_id)
  }
}

fn now_ms() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .ok()
    .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
    .unwrap_or(0)
}

/// Best-effort durable record of a crawl completion marker whose write
/// failed. Mirrors `queueCrawlJobDoneRepair`: three attempts with exponential
/// backoff, never panics, returns whether the entry reached Redis.
pub async fn queue_crawl_job_done_repair(
  redis: &ConnectionManager,
  entry: &CrawlDoneRepairEntry,
) -> bool {
  let Ok(value) = serde_json::to_string(entry) else {
    return false;
  };
  for attempt in 1..=3u32 {
    let mut conn = redis.clone();
    let written: Result<i64, redis::RedisError> = redis::cmd("HSET")
      .arg(CRAWL_JOB_DONE_REPAIR_KEY)
      .arg(entry.field())
      .arg(&value)
      .query_async(&mut conn)
      .await;
    if written.is_ok() {
      return true;
    }
    if attempt < 3 {
      tokio::time::sleep(Duration::from_millis(50u64.saturating_mul(1u64 << attempt))).await;
    }
  }
  tracing::error!(
    crawl_id = %entry.id,
    job_id = %entry.job_id,
    "Failed to queue crawl completion marker repair"
  );
  false
}

/// Outcome of one crawl-marker repair scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlRepairSummary {
  pub scanned: usize,
  pub repaired: usize,
  pub invalid: usize,
  pub pending: i64,
}

/// Outcome of one queue-state repair pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueRepairSummary {
  pub sweeps: usize,
  pub scanned: u64,
  pub requeued: u64,
  pub failed: u64,
  pub skipped: u64,
}

/// Everything one reconciliation tick observed.
#[derive(Debug, Default)]
pub struct ReconcilePass {
  pub crawl: Option<CrawlRepairSummary>,
  pub queue: Option<QueueRepairSummary>,
  pub concurrency: Option<ReconcileSummary>,
  pub errors: Vec<String>,
}

/// Boxed future returned by [`ReconcilerBackend`] operations.
pub type ReconcileFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// The state-repair operations the reconciler drives.
pub trait ReconcilerBackend: fmt::Debug + Send + Sync {
  /// Drain a bounded batch of queued crawl completion markers.
  fn repair_crawl_markers(&self) -> ReconcileFuture<'_, CrawlRepairSummary>;
  /// Reconcile expired team concurrency leases.
  fn reconcile_concurrency(&self) -> ReconcileFuture<'_, ReconcileSummary>;
  /// Repair expired FoundationDB queue leases (no-op on the Redis backend).
  fn repair_queue_state(&self) -> ReconcileFuture<'_, QueueRepairSummary>;
  /// Readiness probe for the reconciler's dependencies.
  fn health(&self) -> ReconcileFuture<'_, ()>;
}

/// Prometheus counters exported by the reconciler, keeping the upstream
/// `concurrency_queue_reconciler_*` metric names.
#[derive(Debug, Default)]
pub struct ReconcilerCounters {
  pub runs_total: AtomicU64,
  pub failures_total: AtomicU64,
  pub jobs_recovered_total: AtomicU64,
  pub crawl_markers_repaired_total: AtomicU64,
  pub queue_jobs_requeued_total: AtomicU64,
}

impl ReconcilerCounters {
  pub fn render_prometheus(&self) -> String {
    let mut text = String::new();
    for (name, help, value) in [
      (
        "concurrency_queue_reconciler_runs_total",
        "Total completed concurrency queue reconciler runs",
        self.runs_total.load(Ordering::Relaxed),
      ),
      (
        "concurrency_queue_reconciler_failures_total",
        "Total failed concurrency queue reconciler runs",
        self.failures_total.load(Ordering::Relaxed),
      ),
      (
        "concurrency_queue_reconciler_jobs_recovered_total",
        "Total drifted jobs recovered by the reconciler",
        self.jobs_recovered_total.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_reconciler_crawl_markers_repaired_total",
        "Total crawl completion markers repaired from the repair hash",
        self.crawl_markers_repaired_total.load(Ordering::Relaxed),
      ),
      (
        "firecrawl_nuq_reconciler_queue_jobs_requeued_total",
        "Total FoundationDB jobs requeued by reconciler sweeps",
        self.queue_jobs_requeued_total.load(Ordering::Relaxed),
      ),
    ] {
      text.push_str(&format!(
        "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}\n"
      ));
    }
    text
  }
}

/// Runs one reconciliation pass, updating counters. Crawl and queue repair
/// failures are logged without failing the concurrency run; a concurrency
/// failure increments `failures_total`, like upstream.
pub async fn run_reconciler_pass(
  backend: &dyn ReconcilerBackend,
  counters: &ReconcilerCounters,
) -> ReconcilePass {
  let mut pass = ReconcilePass::default();
  match backend.repair_crawl_markers().await {
    Ok(summary) => {
      counters
        .crawl_markers_repaired_total
        .fetch_add(summary.repaired as u64, Ordering::Relaxed);
      if summary.pending > CRAWL_JOB_DONE_REPAIR_MAX {
        tracing::error!(
          backlog = summary.pending,
          "Crawl completion repair backlog exceeds limit"
        );
      }
      pass.crawl = Some(summary);
    }
    Err(error) => {
      tracing::error!(%error, "Crawl completion marker repair run failed");
      pass.errors.push(format!("crawl: {error}"));
    }
  }
  match backend.repair_queue_state().await {
    Ok(summary) => {
      counters
        .queue_jobs_requeued_total
        .fetch_add(summary.requeued, Ordering::Relaxed);
      pass.queue = Some(summary);
    }
    Err(error) => {
      tracing::error!(%error, "Queue state repair run failed");
      pass.errors.push(format!("queue: {error}"));
    }
  }
  match backend.reconcile_concurrency().await {
    Ok(summary) => {
      counters.runs_total.fetch_add(1, Ordering::Relaxed);
      let recovered = (summary.jobs_requeued as u64).saturating_add(summary.jobs_started as u64);
      counters
        .jobs_recovered_total
        .fetch_add(recovered, Ordering::Relaxed);
      tracing::info!(
        teams_scanned = summary.teams_scanned,
        teams_with_drift = summary.teams_with_drift,
        jobs_requeued = summary.jobs_requeued,
        jobs_started = summary.jobs_started,
        expired_leases_removed = summary.expired_leases_removed,
        "Concurrency queue reconciler run complete"
      );
      pass.concurrency = Some(summary);
    }
    Err(error) => {
      counters.failures_total.fetch_add(1, Ordering::Relaxed);
      tracing::error!(%error, "Concurrency queue reconciler run failed");
      pass.errors.push(format!("concurrency: {error}"));
    }
  }
  pass
}

/// Runs the reconciler until `shutdown` resolves, executing one pass
/// immediately and then waiting `interval` between passes.
pub async fn run_reconciler_loop(
  backend: Arc<dyn ReconcilerBackend>,
  interval: Duration,
  counters: Arc<ReconcilerCounters>,
  shutdown: impl Future<Output = ()>,
) {
  tokio::pin!(shutdown);
  loop {
    let pass = run_reconciler_pass(backend.as_ref(), counters.as_ref()).await;
    tracing::debug!(
      crawl = ?pass.crawl,
      queue = ?pass.queue,
      errors = pass.errors.len(),
      "Reconciler tick complete"
    );
    tokio::select! {
      biased;
      _ = &mut shutdown => break,
      _ = tokio::time::sleep(interval) => {}
    }
  }
  tracing::info!("NuQ reconciler worker shut down");
}

/// Production reconciler backend: Redis crawl state and concurrency leases,
/// plus the FoundationDB sweeper when the queue service uses FDB.
pub struct RedisReconcilerBackend {
  store: CrawlStore,
  redis: CrawlState,
  queue: QueueService,
  scan_cursor: Mutex<u64>,
}

impl fmt::Debug for RedisReconcilerBackend {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RedisReconcilerBackend")
      .field("backend", &self.queue.backend_kind())
      .finish()
  }
}

impl RedisReconcilerBackend {
  pub fn new(store: CrawlStore, redis: CrawlState, queue: QueueService) -> Self {
    Self {
      store,
      redis,
      queue,
      scan_cursor: Mutex::new(0),
    }
  }
}

impl ReconcilerBackend for RedisReconcilerBackend {
  fn repair_crawl_markers(&self) -> ReconcileFuture<'_, CrawlRepairSummary> {
    Box::pin(async move {
      let mut conn = self.redis.connection();
      let cursor = *self
        .scan_cursor
        .lock()
        .unwrap_or_else(|error| error.into_inner());
      let (next, fields): (u64, Vec<String>) = redis::cmd("HSCAN")
        .arg(CRAWL_JOB_DONE_REPAIR_KEY)
        .arg(cursor)
        .arg("COUNT")
        .arg(CRAWL_JOB_DONE_REPAIR_BATCH)
        .query_async(&mut conn)
        .await
        .map_err(|error| error.to_string())?;
      *self
        .scan_cursor
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = next;

      let mut summary = CrawlRepairSummary::default();
      let mut index = 0usize;
      while index.saturating_add(1) < fields.len() {
        let field = fields.get(index).cloned().unwrap_or_default();
        let raw = fields
          .get(index.saturating_add(1))
          .cloned()
          .unwrap_or_default();
        index = index.saturating_add(2);
        summary.scanned = summary.scanned.saturating_add(1);
        let entry: Option<CrawlDoneRepairEntry> = serde_json::from_str(&raw)
          .ok()
          .filter(|entry: &CrawlDoneRepairEntry| !entry.id.is_empty() && !entry.job_id.is_empty());
        let Some(entry) = entry else {
          let _: Result<i64, redis::RedisError> = redis::cmd("HDEL")
            .arg(CRAWL_JOB_DONE_REPAIR_KEY)
            .arg(&field)
            .query_async(&mut conn)
            .await;
          summary.invalid = summary.invalid.saturating_add(1);
          continue;
        };
        match self
          .store
          .add_crawl_job_done(&entry.id, &entry.job_id, entry.success)
          .await
        {
          Ok(()) => {
            let removed: Result<i64, redis::RedisError> = redis::cmd("HDEL")
              .arg(CRAWL_JOB_DONE_REPAIR_KEY)
              .arg(&field)
              .query_async(&mut conn)
              .await;
            if removed.is_ok() {
              summary.repaired = summary.repaired.saturating_add(1);
            }
          }
          Err(error) => {
            tracing::warn!(
              %error,
              crawl_id = %entry.id,
              job_id = %entry.job_id,
              "Crawl completion marker repair still failing"
            );
          }
        }
      }
      let backlog: i64 = redis::cmd("HLEN")
        .arg(CRAWL_JOB_DONE_REPAIR_KEY)
        .query_async(&mut conn)
        .await
        .map_err(|error| error.to_string())?;
      summary.pending = backlog;
      Ok(summary)
    })
  }

  fn reconcile_concurrency(&self) -> ReconcileFuture<'_, ReconcileSummary> {
    Box::pin(async move {
      let conn = self.redis.connection();
      reconcile_team_leases(&conn, None)
        .await
        .map_err(|error| error.to_string())
    })
  }

  fn repair_queue_state(&self) -> ReconcileFuture<'_, QueueRepairSummary> {
    Box::pin(async move {
      let Some(fdb) = self.queue.fdb_client() else {
        return Ok(QueueRepairSummary::default());
      };
      let mut summary = QueueRepairSummary::default();
      for queue in [FDB_SCRAPE_QUEUE_NAME, FDB_CRAWL_FINISHED_QUEUE_NAME] {
        let sweep = fdb
          .sweep_expired(queue)
          .await
          .map_err(|error| format!("{queue}: {error}"))?;
        summary.sweeps = summary.sweeps.saturating_add(1);
        summary.scanned = summary.scanned.saturating_add(sweep.scanned);
        summary.requeued = summary.requeued.saturating_add(sweep.requeued);
        summary.failed = summary.failed.saturating_add(sweep.failed);
        summary.skipped = summary.skipped.saturating_add(sweep.skipped);
      }
      Ok(summary)
    })
  }

  fn health(&self) -> ReconcileFuture<'_, ()> {
    Box::pin(async move {
      self
        .store
        .check_writable()
        .await
        .map_err(|error| error.to_string())?;
      if let Some(fdb) = self.queue.fdb_client() {
        let version = tokio::time::timeout(Duration::from_secs(1), fdb.health())
          .await
          .map_err(|_| "FoundationDB health check timed out".to_string())?
          .map_err(|error| error)?;
        let _ = version;
      }
      Ok(())
    })
  }
}

struct ReconcilerServerState {
  backend: Arc<dyn ReconcilerBackend>,
  counters: Arc<ReconcilerCounters>,
  token: Option<String>,
  ready_cache: Mutex<Option<(Instant, bool)>>,
}

impl ReconcilerServerState {
  fn cached_ready(&self) -> Option<bool> {
    let cache = self
      .ready_cache
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache
      .filter(|(checked_at, _)| checked_at.elapsed() < READY_CACHE_TTL)
      .map(|(_, ok)| ok)
  }

  fn store_ready(&self, ok: bool) {
    *self
      .ready_cache
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((Instant::now(), ok));
  }
}

fn ready_response(ok: bool) -> Response {
  if ok {
    (StatusCode::OK, "OK").into_response()
  } else {
    (StatusCode::SERVICE_UNAVAILABLE, "Not OK").into_response()
  }
}

async fn health_handler() -> (StatusCode, &'static str) {
  (StatusCode::OK, "OK")
}

async fn ready_handler(
  State(state): State<Arc<ReconcilerServerState>>,
  headers: HeaderMap,
) -> Response {
  if let Err((status, message)) = crate::health::authorize_ops(&headers, state.token.as_deref()) {
    return (status, message).into_response();
  }
  if let Some(ok) = state.cached_ready() {
    return ready_response(ok);
  }
  let ok = matches!(
    tokio::time::timeout(Duration::from_secs(1), state.backend.health()).await,
    Ok(Ok(()))
  );
  state.store_ready(ok);
  ready_response(ok)
}

async fn metrics_handler(
  State(state): State<Arc<ReconcilerServerState>>,
  headers: HeaderMap,
) -> Response {
  if let Err((status, message)) = crate::health::authorize_ops(&headers, state.token.as_deref()) {
    return (status, message).into_response();
  }
  let text = format!(
    "{}{}",
    state.counters.render_prometheus(),
    firecrawl_telemetry::render_prometheus()
  );
  (
    [(
      axum::http::header::CONTENT_TYPE,
      "text/plain; version=0.0.4; charset=utf-8",
    )],
    text,
  )
    .into_response()
}

/// Binds the reconciler's HTTP endpoints on `host:port` and returns the bound
/// address plus the serving task. `/ready` and `/metrics` are unauthenticated
/// unless `token` is set, in which case they require `Authorization: Bearer`.
pub async fn bind_reconciler_server_with_token(
  backend: Arc<dyn ReconcilerBackend>,
  counters: Arc<ReconcilerCounters>,
  host: &str,
  port: u16,
  token: Option<String>,
) -> std::io::Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>)> {
  crate::health::warn_if_ops_exposed(host, token.as_deref());
  let state = Arc::new(ReconcilerServerState {
    backend,
    counters,
    token,
    ready_cache: Mutex::new(None),
  });
  let router = Router::new()
    .route("/health", get(health_handler))
    .route("/ready", get(ready_handler))
    .route("/metrics", get(metrics_handler))
    .with_state(state);
  let listener = tokio::net::TcpListener::bind((host, port)).await?;
  let address = listener.local_addr()?;
  let task = tokio::spawn(async move {
    if let Err(error) = axum::serve(listener, router).await {
      tracing::error!(%error, "Reconciler HTTP server stopped");
    }
  });
  Ok((address, task))
}

/// Binds the reconciler's HTTP endpoints without a token.
pub async fn bind_reconciler_server(
  backend: Arc<dyn ReconcilerBackend>,
  counters: Arc<ReconcilerCounters>,
  host: &str,
  port: u16,
) -> std::io::Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>)> {
  bind_reconciler_server_with_token(backend, counters, host, port, None).await
}

/// Port from `NUQ_RECONCILER_WORKER_PORT` (default 3012).
pub fn reconciler_port_from_env() -> u16 {
  std::env::var("NUQ_RECONCILER_WORKER_PORT")
    .ok()
    .and_then(|value| value.trim().parse::<u16>().ok())
    .unwrap_or(DEFAULT_RECONCILER_PORT)
}

/// Interval from `NUQ_RECONCILER_INTERVAL_MS` (default 60 seconds).
pub fn reconciler_interval_from_env() -> Duration {
  std::env::var("NUQ_RECONCILER_INTERVAL_MS")
    .ok()
    .and_then(|value| value.trim().parse::<u64>().ok())
    .filter(|value| *value > 0)
    .map(Duration::from_millis)
    .unwrap_or(RECONCILER_INTERVAL)
}

/// Runs the standalone reconciler role until Ctrl-C/SIGTERM.
pub async fn run_reconciler(config: Config) -> Result<(), WorkerError> {
  run_reconciler_until(config, crate::shutdown_signal()).await
}

/// Runs the standalone reconciler role until `shutdown` resolves. A pass
/// already in flight finishes before the loop exits.
pub async fn run_reconciler_until<F>(config: Config, shutdown: F) -> Result<(), WorkerError>
where
  F: Future<Output = ()> + Send,
{
  let queue = match QueueBackendKind::from_env() {
    QueueBackendKind::Fdb => {
      let runtime = crate::fdb_runtime::FdbRuntimeConfig::from_env();
      let client = crate::fdb_runtime::open_native_backend(&config, &runtime).await?;
      QueueService::connect_fdb(client, runtime.queue)
    }
    QueueBackendKind::Redis => QueueService::connect(&config)
      .await
      .map_err(crate::queue_error)?,
  };
  let store = CrawlStore::connect(&config)
    .await
    .map_err(crate::queue_error)?;
  let redis = CrawlState::connect(&config).await?;
  let backend: Arc<dyn ReconcilerBackend> =
    Arc::new(RedisReconcilerBackend::new(store, redis, queue));
  let counters = Arc::new(ReconcilerCounters::default());
  let ops = crate::health::OpsEndpointConfig::from_env();
  let (host, port) = ops.bind_address(reconciler_port_from_env());
  let server = match bind_reconciler_server_with_token(
    Arc::clone(&backend),
    Arc::clone(&counters),
    &host,
    port,
    ops.token.clone(),
  )
  .await
  {
    Ok((address, task)) => {
      tracing::info!(%address, "NuQ reconciler worker HTTP endpoints started");
      Some(task)
    }
    Err(error) => {
      tracing::error!(%error, port, "Failed to start NuQ reconciler worker HTTP server");
      None
    }
  };
  let interval = reconciler_interval_from_env();
  run_reconciler_loop(backend, interval, counters, shutdown).await;
  if let Some(server) = server {
    server.abort();
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::collections::{HashMap, HashSet};
  use tokio::sync::watch;

  #[derive(Debug, Default)]
  struct FakeState {
    done_markers: HashSet<(String, String)>,
    /// Pending repair entries keyed by `crawl:job`, mirroring the Redis hash.
    pending: HashMap<String, CrawlDoneRepairEntry>,
    repair_applications: HashMap<(String, String), usize>,
    repaired_batches: usize,
    requeued: u64,
    concurrency_fail: bool,
    healthy: bool,
  }

  #[derive(Debug)]
  struct FakeReconcilerBackend {
    state: Mutex<FakeState>,
    crawl_repair_fail: std::sync::atomic::AtomicBool,
    health_calls: AtomicU64,
  }

  impl FakeReconcilerBackend {
    fn new() -> Self {
      Self {
        state: Mutex::new(FakeState {
          healthy: true,
          ..FakeState::default()
        }),
        crawl_repair_fail: std::sync::atomic::AtomicBool::new(false),
        health_calls: AtomicU64::new(0),
      }
    }

    /// Simulates a completion marker write that failed after the worker
    /// finished the job; the marker is only present in the repair queue.
    fn fail_completion_write(&self, crawl_id: &str, job_id: &str, success: bool) {
      let entry = CrawlDoneRepairEntry::new(crawl_id, job_id, success);
      let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
      state.pending.insert(entry.field(), entry);
    }

    fn done_marker_count(&self, crawl_id: &str, job_id: &str) -> usize {
      let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
      state
        .repair_applications
        .get(&(crawl_id.to_string(), job_id.to_string()))
        .copied()
        .unwrap_or(0)
        .max(usize::from(
          state
            .done_markers
            .contains(&(crawl_id.to_string(), job_id.to_string())),
        ))
    }

    fn pending_len(&self) -> usize {
      self
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pending
        .len()
    }

    fn runs(&self) -> usize {
      self
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .repaired_batches
    }
  }

  impl ReconcilerBackend for FakeReconcilerBackend {
    fn repair_crawl_markers(&self) -> ReconcileFuture<'_, CrawlRepairSummary> {
      Box::pin(async move {
        if self
          .crawl_repair_fail
          .load(std::sync::atomic::Ordering::SeqCst)
        {
          return Err("crawl state unavailable".to_string());
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.repaired_batches = state.repaired_batches.saturating_add(1);
        let entries: Vec<(String, CrawlDoneRepairEntry)> = state
          .pending
          .iter()
          .take(CRAWL_JOB_DONE_REPAIR_BATCH)
          .map(|(field, entry)| (field.clone(), entry.clone()))
          .collect();
        let mut summary = CrawlRepairSummary {
          scanned: entries.len(),
          pending: state.pending.len() as i64,
          ..CrawlRepairSummary::default()
        };
        for (field, entry) in entries {
          // Idempotent marker write: inserting the same done marker twice has
          // no additional effect, and each successful repair removes the
          // queued entry.
          state
            .done_markers
            .insert((entry.id.clone(), entry.job_id.clone()));
          let key = (entry.id.clone(), entry.job_id.clone());
          let previous = state.repair_applications.get(&key).copied().unwrap_or(0);
          state
            .repair_applications
            .insert(key, previous.saturating_add(1));
          state.pending.remove(&field);
          summary.repaired = summary.repaired.saturating_add(1);
        }
        summary.pending = state.pending.len() as i64;
        Ok(summary)
      })
    }

    fn reconcile_concurrency(&self) -> ReconcileFuture<'_, ReconcileSummary> {
      Box::pin(async move {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.concurrency_fail {
          return Err("redis unavailable".to_string());
        }
        Ok(ReconcileSummary {
          teams_scanned: 1,
          teams_with_drift: usize::from(state.requeued > 0),
          jobs_requeued: usize::try_from(state.requeued).unwrap_or(usize::MAX),
          jobs_started: 0,
          expired_leases_removed: state.requeued,
        })
      })
    }

    fn repair_queue_state(&self) -> ReconcileFuture<'_, QueueRepairSummary> {
      Box::pin(async move {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(QueueRepairSummary {
          sweeps: 2,
          scanned: state.requeued,
          requeued: state.requeued,
          failed: 0,
          skipped: 0,
        })
      })
    }

    fn health(&self) -> ReconcileFuture<'_, ()> {
      Box::pin(async move {
        self.health_calls.fetch_add(1, Ordering::Relaxed);
        if self.state.lock().unwrap_or_else(|e| e.into_inner()).healthy {
          Ok(())
        } else {
          Err("unhealthy".to_string())
        }
      })
    }
  }

  #[derive(Debug)]
  struct GatedReconcilerBackend {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
    completed: AtomicU64,
  }

  impl ReconcilerBackend for GatedReconcilerBackend {
    fn repair_crawl_markers(&self) -> ReconcileFuture<'_, CrawlRepairSummary> {
      Box::pin(async move {
        self.started.notify_one();
        self.release.notified().await;
        self.completed.fetch_add(1, Ordering::Relaxed);
        Ok(CrawlRepairSummary::default())
      })
    }

    fn reconcile_concurrency(&self) -> ReconcileFuture<'_, ReconcileSummary> {
      Box::pin(async { Ok(ReconcileSummary::default()) })
    }

    fn repair_queue_state(&self) -> ReconcileFuture<'_, QueueRepairSummary> {
      Box::pin(async { Ok(QueueRepairSummary::default()) })
    }

    fn health(&self) -> ReconcileFuture<'_, ()> {
      Box::pin(async { Ok(()) })
    }
  }

  async fn wait_until(mut condition: impl FnMut() -> bool) {
    for _ in 0..500 {
      if condition() {
        return;
      }
      tokio::time::sleep(Duration::from_millis(2)).await;
    }
  }

  #[tokio::test]
  async fn reconciler_loop_finishes_inflight_pass_before_exiting_on_shutdown() {
    let backend = Arc::new(GatedReconcilerBackend {
      started: tokio::sync::Notify::new(),
      release: tokio::sync::Notify::new(),
      completed: AtomicU64::new(0),
    });
    let counters = Arc::new(ReconcilerCounters::default());
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(run_reconciler_loop(
      backend.clone(),
      Duration::from_secs(60),
      counters.clone(),
      async move {
        let mut rx = rx;
        let _ = rx.wait_for(|stop| *stop).await;
      },
    ));
    backend.started.notified().await;
    let _ = tx.send(true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(backend.completed.load(Ordering::Relaxed), 0);
    assert!(!task.is_finished(), "loop exited with a pass in flight");
    backend.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), task)
      .await
      .expect("reconciler loop exits after in-flight pass")
      .expect("join reconciler loop");
    assert_eq!(backend.completed.load(Ordering::Relaxed), 1);
    assert_eq!(counters.runs_total.load(Ordering::Relaxed), 1);
  }

  #[tokio::test]
  async fn reconciler_repairs_failed_marker_and_is_idempotent_across_restarts() {
    let backend = Arc::new(FakeReconcilerBackend::new());
    backend.fail_completion_write("crawl-1", "job-1", true);
    assert_eq!(backend.done_marker_count("crawl-1", "job-1"), 0);

    // First process: repairs the failed completion marker and exits.
    let counters = Arc::new(ReconcilerCounters::default());
    let (tx, rx) = watch::channel(false);
    let loop_task = tokio::spawn(run_reconciler_loop(
      backend.clone(),
      Duration::from_millis(2),
      counters.clone(),
      async move {
        let mut rx = rx;
        let _ = rx.wait_for(|stop| *stop).await;
      },
    ));
    wait_until(|| backend.pending_len() == 0 && backend.runs() >= 2).await;
    let _ = tx.send(true);
    loop_task.await.expect("reconciler loop exits");
    assert_eq!(backend.done_marker_count("crawl-1", "job-1"), 1);
    assert_eq!(
      counters
        .crawl_markers_repaired_total
        .load(Ordering::Relaxed),
      1
    );
    let first_runs =
      usize::try_from(counters.runs_total.load(Ordering::Relaxed)).unwrap_or(usize::MAX);
    assert!(first_runs >= 2, "reconciler ran multiple ticks");

    // Restart the reconciler twice; the already-repaired marker must not be
    // applied again, while a new failed write is picked up.
    for restart in 0..2 {
      if restart == 1 {
        backend.fail_completion_write("crawl-2", "job-2", false);
      }
      let counters = Arc::new(ReconcilerCounters::default());
      let (tx, rx) = watch::channel(false);
      let backend_for_loop = backend.clone();
      let task = tokio::spawn(run_reconciler_loop(
        backend_for_loop,
        Duration::from_millis(2),
        counters.clone(),
        async move {
          let mut rx = rx;
          let _ = rx.wait_for(|stop| *stop).await;
        },
      ));
      wait_until(|| backend.pending_len() == 0 && backend.runs() >= first_runs + 1 + restart).await;
      let _ = tx.send(true);
      task.await.expect("restarted reconciler exits");
    }
    assert_eq!(backend.done_marker_count("crawl-1", "job-1"), 1);
    assert_eq!(backend.done_marker_count("crawl-2", "job-2"), 1);
    assert_eq!(backend.pending_len(), 0);
  }

  #[tokio::test]
  async fn reconciler_records_failures_and_keeps_counting_runs() {
    let backend = Arc::new(FakeReconcilerBackend::new());
    backend
      .state
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .concurrency_fail = true;
    backend
      .crawl_repair_fail
      .store(true, std::sync::atomic::Ordering::SeqCst);
    let counters = Arc::new(ReconcilerCounters::default());
    let pass = run_reconciler_pass(backend.as_ref(), counters.as_ref()).await;
    assert!(pass.errors.len() >= 2);
    assert_eq!(counters.runs_total.load(Ordering::Relaxed), 0);
    assert_eq!(counters.failures_total.load(Ordering::Relaxed), 1);

    backend
      .state
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .concurrency_fail = false;
    backend
      .crawl_repair_fail
      .store(false, std::sync::atomic::Ordering::SeqCst);
    let pass = run_reconciler_pass(backend.as_ref(), counters.as_ref()).await;
    assert!(pass.errors.is_empty());
    assert_eq!(counters.runs_total.load(Ordering::Relaxed), 1);
    let metrics = counters.render_prometheus();
    assert!(metrics.contains("concurrency_queue_reconciler_runs_total 1"));
    assert!(metrics.contains("concurrency_queue_reconciler_failures_total 1"));
    assert!(metrics.contains("concurrency_queue_reconciler_jobs_recovered_total"));
  }

  #[tokio::test]
  async fn reconciler_http_endpoints_report_health_readiness_and_metrics() {
    let backend = Arc::new(FakeReconcilerBackend::new());
    let counters = Arc::new(ReconcilerCounters::default());
    counters.runs_total.fetch_add(3, Ordering::Relaxed);
    let (address, task) = bind_reconciler_server(backend.clone(), counters.clone(), "127.0.0.1", 0)
      .await
      .expect("bind reconciler server");
    let client = reqwest::Client::new();
    let base = format!("http://{address}");
    let health = client
      .get(format!("{base}/health"))
      .send()
      .await
      .expect("health request");
    assert_eq!(health.status(), reqwest::StatusCode::OK);
    assert_eq!(health.text().await.unwrap_or_default(), "OK");

    let ready = client
      .get(format!("{base}/ready"))
      .send()
      .await
      .expect("ready request");
    assert_eq!(ready.status(), reqwest::StatusCode::OK);
    backend
      .state
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .healthy = false;
    // The ready result is cached for READY_CACHE_TTL; wait it out so the
    // backend's new state is observed.
    tokio::time::sleep(READY_CACHE_TTL + Duration::from_millis(50)).await;
    let ready = client
      .get(format!("{base}/ready"))
      .send()
      .await
      .expect("ready request");
    assert_eq!(ready.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

    let metrics = client
      .get(format!("{base}/metrics"))
      .send()
      .await
      .expect("metrics request")
      .text()
      .await
      .unwrap_or_default();
    assert!(metrics.contains("concurrency_queue_reconciler_runs_total 3"));
    task.abort();
  }

  #[tokio::test]
  async fn reconciler_ops_token_and_ready_cache_limit_backend_work() {
    let backend = Arc::new(FakeReconcilerBackend::new());
    let counters = Arc::new(ReconcilerCounters::default());
    let (address, task) = bind_reconciler_server_with_token(
      backend.clone(),
      counters,
      "127.0.0.1",
      0,
      Some("ops-secret".to_string()),
    )
    .await
    .expect("bind reconciler server");
    let client = reqwest::Client::new();
    let base = format!("http://{address}");

    // Liveness stays unauthenticated and cheap.
    let health = client
      .get(format!("{base}/health"))
      .send()
      .await
      .expect("health request");
    assert_eq!(health.status(), reqwest::StatusCode::OK);

    for path in ["/metrics", "/ready"] {
      let response = client
        .get(format!("{base}{path}"))
        .send()
        .await
        .expect("unauthenticated request");
      assert_eq!(
        response.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "{path}"
      );
      let response = client
        .get(format!("{base}{path}"))
        .bearer_auth("wrong")
        .send()
        .await
        .expect("wrong token request");
      assert_eq!(
        response.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "{path}"
      );
    }
    assert_eq!(backend.health_calls.load(Ordering::Relaxed), 0);

    let metrics = client
      .get(format!("{base}/metrics"))
      .bearer_auth("ops-secret")
      .send()
      .await
      .expect("metrics request");
    assert_eq!(metrics.status(), reqwest::StatusCode::OK);

    for _ in 0..3 {
      let ready = client
        .get(format!("{base}/ready"))
        .bearer_auth("ops-secret")
        .send()
        .await
        .expect("ready request");
      assert_eq!(ready.status(), reqwest::StatusCode::OK);
    }
    assert_eq!(
      backend.health_calls.load(Ordering::Relaxed),
      1,
      "ready probes within the cache TTL should share one backend health check"
    );
    task.abort();
  }

  #[tokio::test]
  #[ignore = "requires REDIS_URL pointing at a live Redis"]
  async fn live_redis_reconciler_repairs_failed_completion_marker_idempotently()
  -> Result<(), Box<dyn std::error::Error>> {
    let mut config = Config::from_env();
    if config.redis_url.is_none() {
      config.redis_url = Some(std::env::var("REDIS_URL")?);
    }
    let store = CrawlStore::connect(&config).await?;
    let redis = CrawlState::connect(&config).await?;
    let conn = redis.connection();
    let crawl_id = format!("reconciler-test-{}", uuid::Uuid::new_v4());
    let job_id = format!("job-{}", uuid::Uuid::new_v4());
    let mut raw = conn.clone();
    let _: i64 = redis::cmd("DEL")
      .arg(CRAWL_JOB_DONE_REPAIR_KEY)
      .query_async(&mut raw)
      .await?;
    store.add_crawl_job_id(&crawl_id, &job_id).await?;
    let entry = CrawlDoneRepairEntry::new(&crawl_id, &job_id, true);
    assert!(queue_crawl_job_done_repair(&conn, &entry).await);
    let _: i64 = redis::cmd("HSET")
      .arg(CRAWL_JOB_DONE_REPAIR_KEY)
      .arg("corrupt-entry")
      .arg("{not-json")
      .query_async(&mut raw)
      .await?;

    let queue = QueueService::connect(&config).await?;
    let backend = RedisReconcilerBackend::new(store.clone(), redis.clone(), queue);
    let first = backend
      .repair_crawl_markers()
      .await
      .map_err(std::io::Error::other)?;
    assert_eq!(first.scanned, 2);
    assert_eq!(first.repaired, 1);
    assert_eq!(first.invalid, 1);
    assert_eq!(first.pending, 0);
    let done = store.get_crawl_done_ids(&crawl_id).await?;
    assert!(done.contains(&job_id), "done ids: {done:?}");

    // A second pass and a restarted reconciler see no work and do not change
    // the marker set.
    let second = backend
      .repair_crawl_markers()
      .await
      .map_err(std::io::Error::other)?;
    assert_eq!(second.repaired, 0);
    assert_eq!(second.pending, 0);
    let counters = ReconcilerCounters::default();
    let pass = run_reconciler_pass(&backend, &counters).await;
    assert!(pass.crawl.is_some());
    assert_eq!(
      counters
        .crawl_markers_repaired_total
        .load(Ordering::Relaxed),
      0
    );
    let done_after = store.get_crawl_done_ids(&crawl_id).await?;
    assert_eq!(done_after, done);

    for suffix in [
      "jobs",
      "jobs_done",
      "jobs_donez_ordered",
      "last_job_done_at",
    ] {
      let _: i64 = redis::cmd("DEL")
        .arg(format!("crawl:{crawl_id}:{suffix}"))
        .query_async(&mut raw)
        .await?;
    }
    let _: i64 = redis::cmd("DEL")
      .arg(CRAWL_JOB_DONE_REPAIR_KEY)
      .query_async(&mut raw)
      .await?;
    Ok(())
  }

  #[test]
  fn repair_entry_serializes_like_upstream() {
    let entry = CrawlDoneRepairEntry {
      id: "crawl-1".to_string(),
      job_id: "job-1".to_string(),
      success: true,
      at: 1234,
    };
    let value = serde_json::to_value(&entry).expect("serialize");
    assert_eq!(
      value,
      serde_json::json!({"id":"crawl-1","job_id":"job-1","success":true,"at":1234})
    );
    let parsed: CrawlDoneRepairEntry = serde_json::from_value(value).expect("deserialize");
    assert_eq!(parsed, entry);
    assert_eq!(entry.field(), "crawl-1:job-1");
  }
}
