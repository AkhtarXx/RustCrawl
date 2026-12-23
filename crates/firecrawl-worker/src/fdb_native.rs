//! Native Linux adapter from [`FdbQueueClient`] to
//! `firecrawl_nuq_fdb::Client`. Compiled only with the `fdb-native` feature
//! on Linux so the default Windows/Redis build never links the FoundationDB
//! client library.
//!
//! The FoundationDB client futures that read ranges are not `Send` (they hold
//! `FdbKeyValue` raw-pointer records across await points), while the worker,
//! heartbeat, sweeper and axum handlers all run on Tokio's multi-thread
//! runtime. Every operation is therefore executed on a dedicated
//! current-thread runtime owned by one OS thread; callers await a `Send`
//! oneshot reply.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use firecrawl_nuq_fdb::{
  ClaimedJobView, Client, Gate, GroupOptions, JobOptions, JobView, NewJob, QueueConfig, SweepStats,
};
use firecrawl_queue::queue::{
  FDB_CRAWL_FINISHED_QUEUE_NAME, FDB_SCRAPE_QUEUE_NAME, FdbClaimedJob, FdbEnqueueJob, FdbFuture,
  FdbJobOutcome, FdbJobSnapshot, FdbJobStatus, FdbQueueClient, FdbQueueCounts, FdbQueueOptions,
  FdbSweepSummary,
};
use firecrawl_types::Config;
use foundationdb::api::FdbApiBuilder;
use tokio::sync::{mpsc, oneshot};

use crate::WorkerError;
use crate::fdb_runtime::FdbRuntimeConfig;

enum NativeRequest {
  Health {
    timeout: Duration,
    reply: oneshot::Sender<Result<i64, String>>,
  },
  Enqueue {
    config: QueueConfig,
    job: NewJob,
    reply: oneshot::Sender<Result<bool, String>>,
  },
  EnqueueBatch {
    config: QueueConfig,
    jobs: Vec<NewJob>,
    reply: oneshot::Sender<Result<Vec<bool>, String>>,
  },
  ReadJob {
    config: QueueConfig,
    id: String,
    reply: oneshot::Sender<Result<Option<FdbJobSnapshot>, String>>,
  },
  ClaimAny {
    config: QueueConfig,
    token: String,
    reply: oneshot::Sender<Result<Option<FdbClaimedJob>, String>>,
  },
  ClaimShard {
    config: QueueConfig,
    shard: u32,
    token: String,
    reply: oneshot::Sender<Result<Option<FdbClaimedJob>, String>>,
  },
  CreateGroup {
    queue: String,
    id: String,
    owner: String,
    reply: oneshot::Sender<Result<bool, String>>,
  },
  Renew {
    queue: String,
    id: String,
    token: String,
    ttl: Duration,
    reply: oneshot::Sender<Result<bool, String>>,
  },
  Finish {
    config: QueueConfig,
    id: String,
    token: String,
    outcome: FdbJobOutcome,
    reply: oneshot::Sender<Result<bool, String>>,
  },
  RequeueExpired {
    queue: String,
    id: String,
    expiry_ms: i64,
    reply: oneshot::Sender<Result<bool, String>>,
  },
  Counts {
    config: QueueConfig,
    reply: oneshot::Sender<Result<FdbQueueCounts, String>>,
  },
  Sweep {
    config: QueueConfig,
    sweep_external_slots: bool,
    sweeper_id: String,
    reply: oneshot::Sender<Result<FdbSweepSummary, String>>,
  },
}

pub struct NativeFdbBackend {
  sender: Option<mpsc::UnboundedSender<NativeRequest>>,
  thread: Mutex<Option<std::thread::JoinHandle<()>>>,
  options: FdbQueueOptions,
  health_timeout: Duration,
  sweeper_id: String,
}

impl std::fmt::Debug for NativeFdbBackend {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("NativeFdbBackend")
      .field("queue", &FDB_SCRAPE_QUEUE_NAME)
      .field("options", &self.options)
      .finish_non_exhaustive()
  }
}

impl Drop for NativeFdbBackend {
  fn drop(&mut self) {
    // Dropping the last sender ends the request loop; the thread then drops
    // the client before its network guard and exits. Never block the caller
    // (often a Tokio worker thread) on that shutdown: reap the thread from a
    // helper thread when it has not finished immediately.
    self.sender.take();
    let handle = self
      .thread
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .take();
    if let Some(handle) = handle {
      if handle.is_finished() {
        let _ = handle.join();
      } else {
        let _ = std::thread::Builder::new()
          .name("nuq-fdb-client-reap".to_string())
          .spawn(move || {
            let _ = handle.join();
          });
      }
    }
  }
}

fn map_error(error: firecrawl_nuq_fdb::Error) -> String {
  error.to_string()
}

fn now_ms() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .ok()
    .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
    .unwrap_or(0)
}

fn queue_config(queue: &str, options: FdbQueueOptions) -> QueueConfig {
  let is_scrape = queue == FDB_SCRAPE_QUEUE_NAME;
  QueueConfig {
    name: queue.to_string(),
    ready_shards: options.ready_shards,
    buckets: options.time_buckets,
    team_pending_shards: NonZeroU32::MIN,
    has_groups: is_scrape,
    finished_queue: is_scrape.then(|| FDB_CRAWL_FINISHED_QUEUE_NAME.to_string()),
    stores_results_externally: false,
    lease_ms: i64::try_from(options.lease_ttl.as_millis()).unwrap_or(i64::MAX),
  }
}

fn parse_status(value: &str) -> FdbJobStatus {
  match value {
    "pending" => FdbJobStatus::Pending,
    "queued" => FdbJobStatus::Queued,
    "active" => FdbJobStatus::Active,
    "completed" => FdbJobStatus::Completed,
    "failed" => FdbJobStatus::Failed,
    "cancelled" => FdbJobStatus::Cancelled,
    _ => FdbJobStatus::Pending,
  }
}

fn snapshot_from_view(view: JobView) -> FdbJobSnapshot {
  FdbJobSnapshot {
    status: parse_status(&view.status),
    created_at_ms: view.created_at_ms,
    priority: view.priority,
    finished_at_ms: view.finished_at_ms,
    payload_chunks: view.payload_chunks,
    payload: view.data,
    returnvalue: view.returnvalue,
    failed_reason: view.failed_reason,
  }
}

fn claimed_from_view(view: ClaimedJobView) -> FdbClaimedJob {
  FdbClaimedJob {
    id: view.id,
    lease_expires_at_ms: view.lease_expires_at_ms,
    payload: view.data,
    group_id: view.group_id,
  }
}

fn sweep_summary(stats: &SweepStats) -> FdbSweepSummary {
  let scanned = u64::try_from(stats.leases_scanned).unwrap_or(u64::MAX);
  let requeued = u64::try_from(stats.leases_requeued).unwrap_or(u64::MAX);
  let failed = u64::try_from(stats.leases_failed).unwrap_or(u64::MAX);
  FdbSweepSummary {
    scanned,
    requeued,
    failed,
    skipped: scanned.saturating_sub(requeued).saturating_sub(failed),
  }
}

/// Parses the Prometheus gauge lines emitted by `Client::get_metrics`.
fn parse_metric_counts(metrics: &str) -> FdbQueueCounts {
  let mut counts = FdbQueueCounts::default();
  for line in metrics.lines() {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
      continue;
    }
    let Some((key, value)) = line.rsplit_once(' ') else {
      continue;
    };
    let Ok(value) = value.trim().parse::<u64>() else {
      continue;
    };
    if key.ends_with("status=\"queued\"}") {
      counts.queued = value;
    } else if key.ends_with("status=\"active\"}") {
      counts.active = value;
    } else if key.ends_with("status=\"completed\"}") {
      counts.completed = value;
    } else if key.ends_with("status=\"failed\"}") {
      counts.failed = value;
    } else if key.ends_with("status=\"backlog\"}") {
      counts.backlog = value;
    }
  }
  counts
}

fn payload_group_id(payload: &serde_json::Value) -> Option<String> {
  ["crawl_id", "crawlId", "group_id", "groupId"]
    .iter()
    .find_map(|key| payload.get(*key).and_then(serde_json::Value::as_str))
    .filter(|value| !value.is_empty())
    .map(str::to_string)
}

fn new_job_from_enqueue(job: FdbEnqueueJob) -> NewJob {
  let group_id = payload_group_id(&job.payload);
  NewJob {
    id: job.id,
    data: job.payload,
    options: JobOptions {
      priority: Some(job.priority),
      listenable: None,
      owner_id: job.owner,
      group_id,
      bypass_gate: None,
      times_out_at_ms: None,
      zero_data_retention: Some(job.zero_data_retention),
    },
  }
}

async fn handle_request(client: &Client, options: FdbQueueOptions, request: NativeRequest) {
  match request {
    NativeRequest::Health { timeout, reply } => {
      let ok = client.health_check(timeout).await;
      let _ = reply.send(if ok {
        Ok(1)
      } else {
        Err("FoundationDB health check failed".to_string())
      });
    }
    NativeRequest::Enqueue { config, job, reply } => {
      // `FdbQueueClient::enqueue` returns `false` when the job id already
      // exists; `enqueue_job_if_absent` checks and inserts in one transaction.
      // Self-host admission is unlimited (no team/key/queue cap); the core
      // transaction still rejects duplicate ids and updates group accounting.
      let result = client
        .enqueue_job_if_absent(&config, job, &Gate::unlimited())
        .await
        .map_err(map_error);
      let _ = reply.send(result);
    }
    NativeRequest::EnqueueBatch {
      config,
      jobs,
      reply,
    } => {
      let count = jobs.len();
      // Self-host admission is unlimited (no team/key/queue cap). A batch
      // that fits one transaction chunk is one FDB transaction; oversized
      // batches preflight all chunks and hard-delete/retry-rollback earlier
      // chunks if a later chunk fails, so a duplicate or failure publishes
      // nothing unless a worker already finalized a chunk job or rollback
      // exhausted its retries (surfaced as an error, never as partial success).
      let result = match client
        .add_jobs_atomic(&config, &jobs, &Gate::unlimited())
        .await
      {
        Ok(enqueued) => Ok(vec![true; enqueued.len()]),
        Err(error) if error.is_duplicate_job() => Ok(vec![false; count]),
        Err(error) => Err(map_error(error)),
      };
      let _ = reply.send(result);
    }
    NativeRequest::ReadJob { config, id, reply } => {
      let result = client
        .get_job(&config, &id)
        .await
        .map_err(map_error)
        .map(|view| view.map(snapshot_from_view));
      let _ = reply.send(result);
    }
    NativeRequest::ClaimAny {
      config,
      token,
      reply,
    } => {
      let result = client
        .claim_job(&config, &token)
        .await
        .map_err(map_error)
        .map(|view| view.map(claimed_from_view));
      let _ = reply.send(result);
    }
    NativeRequest::ClaimShard {
      config,
      shard,
      token,
      reply,
    } => {
      let result = client
        .claim_from_shard(&config, i64::from(shard), &token)
        .await
        .map_err(map_error)
        .map(|view| view.map(claimed_from_view));
      let _ = reply.send(result);
    }
    NativeRequest::CreateGroup {
      queue,
      id,
      owner,
      reply,
    } => {
      let result = client
        .create_group(&queue, &id, &owner, GroupOptions::default())
        .await
        .map(|_| true)
        .map_err(map_error);
      let _ = reply.send(result);
    }
    NativeRequest::Renew {
      queue,
      id,
      token,
      ttl,
      reply,
    } => {
      let result = client
        .renew_lease(&queue, &id, &token, options.time_buckets, ttl)
        .await
        .map_err(map_error);
      let _ = reply.send(result);
    }
    NativeRequest::Finish {
      config,
      id,
      token,
      outcome,
      reply,
    } => {
      let result = match &outcome {
        FdbJobOutcome::Completed(value) => {
          client
            .finish_job(&config, &id, &token, value.as_ref())
            .await
        }
        FdbJobOutcome::Failed(reason) => client.fail_job(&config, &id, &token, reason).await,
      }
      .map_err(map_error);
      let _ = reply.send(result);
    }
    NativeRequest::RequeueExpired {
      queue,
      id,
      expiry_ms,
      reply,
    } => {
      let result = client
        .requeue_expired_standalone(
          &queue,
          &id,
          options.time_buckets,
          expiry_ms,
          options.ready_shards,
        )
        .await
        .map_err(map_error);
      let _ = reply.send(result);
    }
    NativeRequest::Counts { config, reply } => {
      let result = client
        .get_metrics(&config.name)
        .await
        .map_err(map_error)
        .map(|text| parse_metric_counts(&text));
      let _ = reply.send(result);
    }
    NativeRequest::Sweep {
      config,
      sweep_external_slots,
      sweeper_id,
      reply,
    } => {
      let now = now_ms();
      let result = client
        .sweep_once(
          std::slice::from_ref(&config),
          sweep_external_slots,
          &sweeper_id,
          now,
        )
        .await
        .map_err(map_error)
        .map(|stats| stats.first().map(sweep_summary).unwrap_or_default());
      let _ = reply.send(result);
    }
  }
}

/// Boots the FoundationDB network and opens the native client on a dedicated
/// client thread. The network guard lives on that thread and stops when the
/// backend is dropped. Startup waits asynchronously for the client thread so
/// callers never block a Tokio worker thread.
pub async fn open(
  _config: &Config,
  runtime: &FdbRuntimeConfig,
) -> Result<Arc<dyn FdbQueueClient>, WorkerError> {
  let options = runtime.queue;
  let health_timeout = runtime.health_timeout;
  let cluster = runtime
    .cluster_file
    .clone()
    .or_else(|| std::env::var("FDB_CLUSTER_FILE").ok())
    .filter(|value| !value.trim().is_empty());
  let (sender, mut receiver) = mpsc::unbounded_channel::<NativeRequest>();
  let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
  let thread = std::thread::Builder::new()
    .name("nuq-fdb-client".to_string())
    .spawn(move || {
      let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
      {
        Ok(runtime) => runtime,
        Err(error) => {
          let _ = ready_tx.send(Err(format!("failed to start FDB client runtime: {error}")));
          return;
        }
      };
      let api = match FdbApiBuilder::default().set_runtime_version(720).build() {
        Ok(api) => api,
        Err(error) => {
          let _ = ready_tx.send(Err(error.to_string()));
          return;
        }
      };
      // SAFETY: this thread boots the FDB network once and keeps the guard
      // alive until after the client is dropped when the request loop ends.
      #[allow(unsafe_code)]
      let network = match unsafe { api.boot() } {
        Ok(network) => network,
        Err(error) => {
          let _ = ready_tx.send(Err(error.to_string()));
          return;
        }
      };
      let client = match Client::open(cluster.as_deref(), options.operation_timeout) {
        Ok(client) => client,
        Err(error) => {
          let _ = ready_tx.send(Err(error.to_string()));
          drop(network);
          return;
        }
      };
      if ready_tx.send(Ok(())).is_err() {
        return;
      }
      runtime.block_on(async move {
        while let Some(request) = receiver.recv().await {
          handle_request(&client, options, request).await;
        }
      });
      drop(network);
    })
    .map_err(|error| WorkerError::Fdb(format!("failed to start FDB client thread: {error}")))?;

  match ready_rx.await {
    Ok(Ok(())) => Ok(Arc::new(NativeFdbBackend {
      sender: Some(sender),
      thread: Mutex::new(Some(thread)),
      options,
      health_timeout,
      sweeper_id: format!("rustcrawl-fdb-worker-{}", uuid::Uuid::new_v4()),
    })),
    Ok(Err(error)) => {
      // The client thread has already sent its result and is returning.
      let _ = tokio::task::spawn_blocking(move || {
        let _ = thread.join();
      })
      .await;
      Err(WorkerError::Fdb(error))
    }
    Err(_) => {
      let _ = tokio::task::spawn_blocking(move || {
        let _ = thread.join();
      })
      .await;
      Err(WorkerError::Fdb(
        "FDB client thread stopped before opening the cluster".to_string(),
      ))
    }
  }
}

impl NativeFdbBackend {
  async fn request<T: Send + 'static>(
    &self,
    build: impl FnOnce(oneshot::Sender<Result<T, String>>) -> NativeRequest,
  ) -> Result<T, String> {
    let Some(sender) = &self.sender else {
      return Err("FDB client thread is closed".to_string());
    };
    let (reply, response) = oneshot::channel();
    sender
      .send(build(reply))
      .map_err(|_| "FDB client thread stopped".to_string())?;
    response
      .await
      .map_err(|_| "FDB client thread stopped".to_string())?
  }
}

impl FdbQueueClient for NativeFdbBackend {
  fn health(&self) -> FdbFuture<'_, i64> {
    let timeout = self.health_timeout;
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Health { timeout, reply })
        .await
    })
  }

  fn enqueue(&self, queue: &str, job: FdbEnqueueJob) -> FdbFuture<'_, bool> {
    let config = queue_config(queue, self.options);
    let new_job = new_job_from_enqueue(job);
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Enqueue {
          config,
          job: new_job,
          reply,
        })
        .await
    })
  }

  fn enqueue_batch(&self, queue: &str, jobs: Vec<FdbEnqueueJob>) -> FdbFuture<'_, Vec<bool>> {
    let config = queue_config(queue, self.options);
    let jobs: Vec<NewJob> = jobs.into_iter().map(new_job_from_enqueue).collect();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::EnqueueBatch {
          config,
          jobs,
          reply,
        })
        .await
    })
  }

  fn read_job(&self, queue: &str, id: &str) -> FdbFuture<'_, Option<FdbJobSnapshot>> {
    let config = queue_config(queue, self.options);
    let id = id.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::ReadJob { config, id, reply })
        .await
    })
  }

  fn claim_any(
    &self,
    queue: &str,
    token: &str,
    _ttl: Duration,
  ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
    let config = queue_config(queue, self.options);
    let token = token.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::ClaimAny {
          config,
          token,
          reply,
        })
        .await
    })
  }

  fn claim(
    &self,
    queue: &str,
    shard: u32,
    token: &str,
    _ttl: Duration,
  ) -> FdbFuture<'_, Option<FdbClaimedJob>> {
    let config = queue_config(queue, self.options);
    let token = token.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::ClaimShard {
          config,
          shard,
          token,
          reply,
        })
        .await
    })
  }

  fn create_group(&self, queue: &str, id: &str, owner: &str) -> FdbFuture<'_, bool> {
    let queue = queue.to_string();
    let id = id.to_string();
    let owner = owner.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::CreateGroup {
          queue,
          id,
          owner,
          reply,
        })
        .await
    })
  }

  fn renew(&self, queue: &str, id: &str, token: &str, ttl: Duration) -> FdbFuture<'_, bool> {
    let queue = queue.to_string();
    let id = id.to_string();
    let token = token.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Renew {
          queue,
          id,
          token,
          ttl,
          reply,
        })
        .await
    })
  }

  fn finish(
    &self,
    queue: &str,
    id: &str,
    token: &str,
    outcome: FdbJobOutcome,
  ) -> FdbFuture<'_, bool> {
    let config = queue_config(queue, self.options);
    let id = id.to_string();
    let token = token.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Finish {
          config,
          id,
          token,
          outcome,
          reply,
        })
        .await
    })
  }

  fn requeue_expired(&self, queue: &str, id: &str, expiry_ms: i64) -> FdbFuture<'_, bool> {
    let queue = queue.to_string();
    let id = id.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::RequeueExpired {
          queue,
          id,
          expiry_ms,
          reply,
        })
        .await
    })
  }

  fn counts(&self, queue: &str) -> FdbFuture<'_, FdbQueueCounts> {
    let config = queue_config(queue, self.options);
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Counts { config, reply })
        .await
    })
  }

  fn sweep_expired(&self, queue: &str) -> FdbFuture<'_, FdbSweepSummary> {
    let config = queue_config(queue, self.options);
    let sweep_external_slots = config.name == FDB_SCRAPE_QUEUE_NAME;
    let sweeper_id = self.sweeper_id.clone();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Sweep {
          config,
          sweep_external_slots,
          sweeper_id,
          reply,
        })
        .await
    })
  }

  fn ready_shards(&self, _queue: &str) -> FdbFuture<'_, Option<Vec<u32>>> {
    // `claim_any` uses the queue core's occupancy scan; the shard listing is
    // no longer needed by the worker loop.
    Box::pin(async { Ok(None) })
  }
}
