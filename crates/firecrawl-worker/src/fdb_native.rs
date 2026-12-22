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

use std::sync::{Arc, Mutex};
use std::time::Duration;

use firecrawl_nuq_fdb::{Client, NewStandaloneJob, Outcome};
use firecrawl_queue::queue::{
  FDB_SCRAPE_QUEUE_NAME, FdbClaimedJob, FdbEnqueueJob, FdbFuture, FdbJobOutcome, FdbJobSnapshot,
  FdbJobStatus, FdbQueueClient, FdbQueueCounts, FdbQueueOptions, FdbSweepSummary,
};
use firecrawl_types::Config;
use foundationdb::api::FdbApiBuilder;
use tokio::sync::{mpsc, oneshot};

use crate::WorkerError;
use crate::fdb_runtime::FdbRuntimeConfig;

enum NativeRequest {
  Health(oneshot::Sender<Result<i64, String>>),
  Enqueue {
    queue: String,
    job: FdbEnqueueJob,
    reply: oneshot::Sender<Result<bool, String>>,
  },
  ReadJob {
    queue: String,
    id: String,
    reply: oneshot::Sender<Result<Option<FdbJobSnapshot>, String>>,
  },
  Claim {
    queue: String,
    shard: u32,
    token: String,
    ttl: Duration,
    reply: oneshot::Sender<Result<Option<FdbClaimedJob>, String>>,
  },
  Renew {
    queue: String,
    id: String,
    token: String,
    ttl: Duration,
    reply: oneshot::Sender<Result<bool, String>>,
  },
  Finish {
    queue: String,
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
}

pub struct NativeFdbBackend {
  sender: Option<mpsc::UnboundedSender<NativeRequest>>,
  thread: Mutex<Option<std::thread::JoinHandle<()>>>,
  options: FdbQueueOptions,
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
    // the client before its network guard and exits.
    self.sender.take();
    let handle = self
      .thread
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .take();
    if let Some(handle) = handle {
      let _ = handle.join();
    }
  }
}

fn map_error(error: firecrawl_nuq_fdb::Error) -> String {
  error.to_string()
}

fn status(status: firecrawl_queue::nuq_wire::Status) -> FdbJobStatus {
  use firecrawl_queue::nuq_wire::Status;
  match status {
    Status::Pending => FdbJobStatus::Pending,
    Status::Queued => FdbJobStatus::Queued,
    Status::Active => FdbJobStatus::Active,
    Status::Completed => FdbJobStatus::Completed,
    Status::Failed => FdbJobStatus::Failed,
    Status::Cancelled => FdbJobStatus::Cancelled,
  }
}

async fn handle_request(client: &Client, options: FdbQueueOptions, request: NativeRequest) {
  match request {
    NativeRequest::Health(reply) => {
      let _ = reply.send(client.read_version().await.map_err(map_error));
    }
    NativeRequest::Enqueue { queue, job, reply } => {
      let result = client
        .enqueue_standalone(
          &queue,
          options.ready_shards,
          NewStandaloneJob {
            id: &job.id,
            owner: job.owner.as_deref(),
            priority: job.priority,
            zero_data_retention: job.zero_data_retention,
            payload: &job.payload,
          },
        )
        .await
        .map_err(map_error);
      let _ = reply.send(result);
    }
    NativeRequest::ReadJob { queue, id, reply } => {
      let result = client
        .read_job(&queue, &id)
        .await
        .map_err(map_error)
        .map(|snapshot| {
          snapshot.map(|snapshot| FdbJobSnapshot {
            status: status(snapshot.status),
            created_at_ms: snapshot.created_at_ms,
            priority: snapshot.priority,
            finished_at_ms: snapshot.finished_at_ms,
            payload_chunks: snapshot.payload_chunks,
            // The native client currently exposes metadata/status snapshots
            // only; payload and inline return-value reads arrive with the
            // queue library's getJob/getReturnValue support.
            payload: None,
            returnvalue: None,
            failed_reason: None,
          })
        });
      let _ = reply.send(result);
    }
    NativeRequest::Claim {
      queue,
      shard,
      token,
      ttl,
      reply,
    } => {
      let result = client
        .claim_standalone::<serde_json::Value>(
          &queue,
          shard,
          options.ready_shards,
          options.time_buckets,
          &token,
          ttl,
        )
        .await
        .map_err(map_error)
        .map(|claimed| {
          claimed.map(|job| FdbClaimedJob {
            id: job.id,
            lease_expires_at_ms: job.lease_expires_at_ms,
            payload: job.payload,
            group_id: None,
          })
        });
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
      queue,
      id,
      token,
      outcome,
      reply,
    } => {
      let outcome = match &outcome {
        FdbJobOutcome::Completed(Some(value)) => Outcome::Completed(Some(value)),
        FdbJobOutcome::Completed(None) => Outcome::Completed(None),
        FdbJobOutcome::Failed(reason) => Outcome::Failed(reason.as_str()),
      };
      let result = client
        .finish_standalone(&queue, &id, options.time_buckets, &token, outcome)
        .await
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
  }
}

/// Boots the FoundationDB network and opens the native client on a dedicated
/// client thread. The network guard lives on that thread and stops when the
/// backend is dropped.
pub fn open(
  _config: &Config,
  runtime: &FdbRuntimeConfig,
) -> Result<Arc<dyn FdbQueueClient>, WorkerError> {
  let options = runtime.queue;
  let cluster = runtime
    .cluster_file
    .clone()
    .or_else(|| std::env::var("FDB_CLUSTER_FILE").ok())
    .filter(|value| !value.trim().is_empty());
  let (sender, mut receiver) = mpsc::unbounded_channel::<NativeRequest>();
  let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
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

  match ready_rx.recv() {
    Ok(Ok(())) => Ok(Arc::new(NativeFdbBackend {
      sender: Some(sender),
      thread: Mutex::new(Some(thread)),
      options,
    })),
    Ok(Err(error)) => {
      let _ = thread.join();
      Err(WorkerError::Fdb(error))
    }
    Err(_) => {
      let _ = thread.join();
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
    Box::pin(async move { self.request(NativeRequest::Health).await })
  }

  fn enqueue(&self, queue: &str, job: FdbEnqueueJob) -> FdbFuture<'_, bool> {
    let queue = queue.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Enqueue { queue, job, reply })
        .await
    })
  }

  fn read_job(&self, queue: &str, id: &str) -> FdbFuture<'_, Option<FdbJobSnapshot>> {
    let queue = queue.to_string();
    let id = id.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::ReadJob { queue, id, reply })
        .await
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
      self
        .request(|reply| NativeRequest::Claim {
          queue,
          shard,
          token,
          ttl,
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
    let queue = queue.to_string();
    let id = id.to_string();
    let token = token.to_string();
    Box::pin(async move {
      self
        .request(|reply| NativeRequest::Finish {
          queue,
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

  fn counts(&self, _queue: &str) -> FdbFuture<'_, FdbQueueCounts> {
    Box::pin(async {
      Err("FoundationDB queue counts are not exposed by firecrawl-nuq-fdb::Client yet".to_string())
    })
  }

  fn sweep_expired(&self, _queue: &str) -> FdbFuture<'_, FdbSweepSummary> {
    Box::pin(async {
      Err("FoundationDB lease scanning is not exposed by firecrawl-nuq-fdb::Client yet".to_string())
    })
  }

  fn ready_shards(&self, _queue: &str) -> FdbFuture<'_, Option<Vec<u32>>> {
    // The worker falls back to its rotating shard scan until the client
    // exposes ready-shard occupancy counters.
    Box::pin(async { Ok(None) })
  }
}
