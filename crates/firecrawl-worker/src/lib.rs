//! The Firecrawl worker: BullMQ job processors for the scrape queue, ported
//! from `apps/api/src/services/worker/scrape-worker.ts` (the scrape job
//! processor: `scrape`/`single_urls`/`batch_scrape` names plus the
//! `crawl_kickoff`/`batch_scrape_kickoff` and `sitemap` kickoff jobs) and
//! `apps/api/src/services/worker/crawl-logic.ts` (`finishCrawlSuper`, run
//! here from one background sweep over every active crawl), replacing the original's
//! nuq queue backend with BullMQ-on-Redis exactly as the port plan pins it.
//!
//! `run_worker` selects the queue backend from `NUQ_BACKEND` /
//! `FDB_CLUSTER_FILE`: the default Redis path connects
//! `firecrawl_queue::QueueService` + `CrawlStore`, spawns a BullMQ worker on
//! the scrape queue with concurrency `NUM_WORKERS_PER_QUEUE`, and shuts down
//! gracefully on Ctrl-C/SIGTERM. When FoundationDB is selected, the NuQ FDB
//! runtime in [`fdb_runtime`] claims, renews and finishes FDB jobs and runs
//! the sweeper, health and metrics endpoints. [`reconciler`] is the separate
//! repair role exposed by the `firecrawl-reconciler` binary.

mod concurrency;
mod crawl_logic;
mod crawl_state;
#[cfg(all(feature = "fdb-native", target_os = "linux"))]
mod fdb_native;
pub mod fdb_runtime;
mod health;
pub mod reconciler;
mod scrape_job;
mod webhook;

pub use concurrency::{ConcurrencyError, ConcurrencyPermit, TeamConcurrencyLimiter};
pub use fdb_runtime::{
  FdbJobHandler, FdbProcessOutcome, FdbQueue, FdbRuntime, FdbRuntimeConfig, FdbRuntimeCounters,
  FdbTerminalObserver, FdbWorker, SweeperHandle,
};
pub use reconciler::{
  CrawlDoneRepairEntry, CrawlRepairSummary, QueueRepairSummary, ReconcilePass, ReconcilerBackend,
  ReconcilerCounters, RedisReconcilerBackend,
};
pub use webhook::{
  DEFAULT_WEBHOOK_EVENTS, WebhookConfig, WebhookEvent, WebhookPayload, WebhookSendResult,
  WebhookSender, WebhookSenderContext, get_webhook_config, signature_header, spawn_webhook_event,
  webhook_event_matches_filter, webhook_http_client,
};

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bullmq::types::JobState;
use bullmq::worker::{CancellationToken, WorkerEvent};
use bullmq::{Job, Worker};
use serde_json::{Value, json};

use firecrawl_queue::{CRAWL_QUEUE_NAME, CrawlStore, QueueService, ScrapeJobData};
use firecrawl_types::Config;

use crawl_state::CrawlState;

/// The scrape queue's BullMQ name — the pre-nuq original's
/// `services/queue-service.ts` named its scrape queue `ScrapeQueue`, and the
/// port keeps the queue names compatible.
pub const SCRAPE_QUEUE_NAME: &str = "ScrapeQueue";

/// BullMQ's default key prefix (`bull`), which the original also ran with.
pub const BULLMQ_PREFIX: &str = "bull";

/// Grace period the worker gives in-flight jobs when shutting down.
const SHUTDOWN_GRACE_MS: u64 = 5000;

/// How often a job may be recovered from a dead worker before it fails. The
/// original tolerates nine; BullMQ's default of one loses jobs on the second
/// restart.
const MAX_STALLED_COUNT: u32 = 9;

/// Default Redis URL when `REDIS_URL` is unset, matching the original's bare
/// `new IORedis()` fallback.
const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// Everything the job processors need, shared behind an `Arc` so the BullMQ
/// processor closure can be `'static`.
pub(crate) struct WorkerState {
  pub(crate) config: Config,
  pub(crate) queue: QueueService,
  pub(crate) store: CrawlStore,
  pub(crate) redis: CrawlState,
  pub(crate) concurrency: TeamConcurrencyLimiter,
}

/// Worker failures, kept intentionally coarse: queue and crawl-state errors
/// are stringified at the boundary so the crate does not depend on the queue
/// crate's exact error type.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
  #[error("queue error: {0}")]
  Queue(String),
  #[error("redis error: {0}")]
  Redis(#[from] redis::RedisError),
  #[error("bullmq error: {0}")]
  Bullmq(#[from] bullmq::Error),
  #[error("invalid job payload: {0}")]
  InvalidJob(String),
  #[error("{0}")]
  FdbUnavailable(String),
  #[error("FoundationDB worker error: {0}")]
  Fdb(String),
}

fn queue_error(err: firecrawl_queue::QueueError) -> WorkerError {
  WorkerError::Queue(err.to_string())
}

/// The launch parameters of a scrape job, mirroring the original's job-data
/// object: `mode` derives from `kind`, `scrapeOptions`/`internalOptions`/
/// `crawlerOptions` ride under their original camelCase keys, and
/// `team_id`/`crawl_id` stay snake_case. `kind` is the worker's own
/// job-kind vocabulary (`single_urls`/`batch_scrape`/`sitemap`/kickoff
/// names); `crawlerOptions` null-vs-present is the crawl-member
/// discriminator, exactly like the original's `job.data.crawlerOptions`.
pub(crate) struct ScrapeJobSpec<'a> {
  pub kind: &'a str,
  pub url: &'a str,
  pub options: &'a Value,
  pub internal: &'a Value,
  pub team_id: &'a str,
  pub crawl_id: &'a str,
  pub origin: Option<&'a str>,
  pub crawler_options: Option<&'a Value>,
  /// `isCrawlSourceScrape`: this is the crawl's start page.
  pub is_source: bool,
}

/// Builds a `ScrapeJobData`-shaped payload on the wire from
/// [`ScrapeJobSpec`].
pub(crate) fn build_scrape_job_value(spec: ScrapeJobSpec<'_>) -> Value {
  let ScrapeJobSpec {
    kind,
    url,
    options,
    internal,
    team_id,
    crawl_id,
    origin,
    crawler_options,
    is_source,
  } = spec;
  let mut internal = internal.clone();
  if !internal.is_object() {
    internal = json!({});
  }
  if let Some(fields) = internal.as_object_mut() {
    fields.insert("teamId".to_string(), json!(team_id));
    fields.insert("crawlId".to_string(), json!(crawl_id));
  }
  // `ScrapeJobData::mode` spells the pipeline stages, not the BullMQ names:
  // sitemap fetchers are kickoff-sitemap jobs under the `sitemap` name.
  let mode = match kind {
    "sitemap" => "kickoff_sitemap",
    "crawl_kickoff" | "batch_scrape_kickoff" => "kickoff",
    _ => "single_urls",
  };
  let mut value = json!({
    "mode": mode,
    "url": url,
    "scrapeOptions": options,
    "internalOptions": internal,
    "team_id": team_id,
    "crawl_id": crawl_id,
    // `ScrapeJobData::origin` is a plain string on the wire.
    "origin": origin.unwrap_or("api"),
    "crawlerOptions": crawler_options,
    "isCrawlSourceScrape": is_source,
  });
  if mode == "kickoff_sitemap"
    && let Some(fields) = value.as_object_mut()
  {
    fields.insert("sitemap_url".to_string(), json!(url));
  }
  value
}

/// Tracks a crawl member under its crawl and adds it to the scrape queue,
/// returning its job id. Tracking comes first: a job that finished before its
/// id was recorded could let the crawl complete early.
pub(crate) async fn enqueue_scrape_job(
  state: &WorkerState,
  spec: ScrapeJobSpec<'_>,
  priority: i32,
) -> Result<String, WorkerError> {
  let kind = spec.kind;
  let crawl_id = spec.crawl_id.to_string();
  let value = build_scrape_job_value(spec);
  let data: ScrapeJobData = serde_json::from_value(value)
    .map_err(|err| WorkerError::InvalidJob(format!("{kind} job payload rejected: {err}")))?;

  let job_id = firecrawl_queue::new_job_id();
  let is_sitemap = kind == "sitemap";
  if is_sitemap {
    state.store.add_sitemap_job_id(&crawl_id, &job_id).await
  } else {
    state.store.add_crawl_job_id(&crawl_id, &job_id).await
  }
  .map_err(queue_error)?;

  let job = firecrawl_queue::ScrapeJob {
    job_id: job_id.clone(),
    data,
    priority: Some(priority),
  };
  if let Err(err) = state.queue.add_scrape_jobs(vec![job]).await {
    // Nothing will ever report this id done, so do it here.
    if is_sitemap {
      state.store.add_sitemap_job_done(&crawl_id, &job_id).await
    } else {
      state
        .store
        .add_crawl_job_done(&crawl_id, &job_id, false)
        .await
    }
    .map_err(queue_error)?;
    return Err(queue_error(err));
  }
  Ok(job_id)
}

/// Routes a job by its BullMQ name, mirroring the original's `mode`
/// discriminator: kickoff names go to the crawl-start logic, `sitemap` to the
/// sitemap fetcher, and everything else —
/// `scrape`, `single_urls`, `batch_scrape` — to the scrape processor. A job
/// carrying `sitemapUrl` is a sitemap job whatever its name says, which keeps
/// the worker correct even if the queue enqueues it under a generic name.
///
/// This is a plain fn returning a `'static` boxed future, not an `async fn`:
/// the processor closure coerces to `Arc<dyn Fn(...)>`, and the resulting
/// higher-ranked `Send` check trips rustc's "implementation of `Send` is not
/// general enough" auto-trait leak (rust#89976) through the opaque futures of
/// every borrow-taking async fn in the call graph. Boxing here discharges
/// `Send` once, at a concrete boundary, and the closure only ever sees
/// `Pin<Box<dyn Future + Send>>`.
pub(crate) fn dispatch(
  state: Arc<WorkerState>,
  job: Job,
) -> Pin<Box<dyn Future<Output = Result<Value, bullmq::Error>> + Send>> {
  Box::pin(async move {
    let job_id = job.id().to_string();
    let data = job.data().clone();
    match job.name() {
      "crawl_kickoff" | "batch_scrape_kickoff" => {
        crawl_logic::process_kickoff_job(&state, &job_id, &data).await
      }
      "sitemap" => crawl_logic::process_sitemap_job(&state, &job_id, &data).await,
      // Earlier builds queued one long-lived sweep job per crawl. Hand any
      // that are left in Redis to the shared sweeper.
      "crawl" => crawl_logic::adopt_legacy_sweep_job(&state, &data).await,
      _ => {
        // The queue's `ScrapeJobData` serializes its sitemap field snake_case;
        // the original's TS payloads spelled it camelCase. Accept both.
        if data.get("sitemapUrl").is_some() || data.get("sitemap_url").is_some() {
          crawl_logic::process_sitemap_job(&state, &job_id, &data).await
        } else {
          Box::pin(scrape_job::process_scrape_job(&state, &job_id, &data, &job)).await
        }
      }
    }
  })
}

/// Writes a crawl completion marker and, if the write fails after
/// `CrawlStore`'s internal retries, queues the durable repair entry drained
/// by the reconciler role.
pub(crate) async fn mark_crawl_job_done(
  state: &WorkerState,
  crawl_id: &str,
  job_id: &str,
  success: bool,
) -> Result<(), WorkerError> {
  if let Err(error) = state
    .store
    .add_crawl_job_done(crawl_id, job_id, success)
    .await
  {
    let entry = reconciler::CrawlDoneRepairEntry::new(crawl_id, job_id, success);
    reconciler::queue_crawl_job_done_repair(&state.redis.connection(), &entry).await;
    return Err(queue_error(error));
  }
  Ok(())
}

async fn record_scrape_terminal(
  state: &WorkerState,
  job_id: &str,
  success: bool,
) -> Result<(), WorkerError> {
  let Some(job) = state
    .queue
    .scrape_queue()
    .get_job(job_id)
    .await
    .map_err(queue_error)?
  else {
    return Ok(());
  };
  if !matches!(job.name(), "scrape" | "batch_scrape" | "single_urls") {
    return Ok(());
  }
  if let Some(crawl_id) = job
    .data()
    .get("crawl_id")
    .or_else(|| job.data().get("crawlId"))
    .and_then(Value::as_str)
  {
    if !success {
      // BullMQ emits Failed for transient attempts as well as final failures.
      if state
        .queue
        .scrape_queue()
        .get_job_state(job_id)
        .await
        .map_err(queue_error)?
        != JobState::Failed
      {
        return Ok(());
      }
      state.redis.jobs_qualified_remove(crawl_id, job_id).await?;
    }
    mark_crawl_job_done(state, crawl_id, job_id, success).await?;
  }
  Ok(())
}

/// Runs the scrape-queue and crawl-queue workers until a shutdown signal
/// arrives. The original's worker processes every queue its harness starts;
/// the scrape queue carries member scrapes and sitemap fetches, and the crawl
/// queue carries kickoffs. One background sweep finishes crawls.
///
/// The binary in `src/bin/firecrawl-worker.rs` is a thin wrapper around
/// this; the server can also embed it for single-process deployments.
pub async fn run_worker(config: Config) -> Result<(), WorkerError> {
  if firecrawl_queue::queue::QueueBackendKind::from_env()
    == firecrawl_queue::queue::QueueBackendKind::Fdb
  {
    tracing::info!("NUQ_BACKEND selects FoundationDB; starting NuQ FDB worker");
    return fdb_runtime::run_fdb_worker(config).await;
  }
  let queue = QueueService::connect(&config).await.map_err(queue_error)?;
  let store = CrawlStore::connect(&config).await.map_err(queue_error)?;
  let redis = CrawlState::connect(&config).await?;
  let concurrency = TeamConcurrencyLimiter::new(redis.connection());
  let state = Arc::new(WorkerState {
    config: config.clone(),
    queue,
    store,
    redis,
    concurrency,
  });

  let concurrency = config.num_workers_per_queue.max(1) as usize;
  let redis_url = config
    .redis_url
    .clone()
    .unwrap_or_else(|| DEFAULT_REDIS_URL.to_string());
  let options = bullmq::options::WorkerOptions {
    concurrency,
    connection: bullmq::options::RedisConnectionOptions::new().url(redis_url),
    prefix: BULLMQ_PREFIX.to_string(),
    max_stalled_count: MAX_STALLED_COUNT,
    ..Default::default()
  };

  let processor: bullmq::worker::ProcessorFn = {
    let state = Arc::clone(&state);
    Arc::new(move |job: Job, _token: CancellationToken| dispatch(Arc::clone(&state), job))
  };

  let worker =
    Arc::new(Worker::with_options(SCRAPE_QUEUE_NAME, processor.clone(), options.clone()).await?);
  tracing::info!(
    queue = SCRAPE_QUEUE_NAME,
    concurrency,
    "🐂 Worker started, waiting for jobs"
  );

  let crawl_worker = Arc::new(Worker::with_options(CRAWL_QUEUE_NAME, processor, options).await?);
  tracing::info!(
    queue = CRAWL_QUEUE_NAME,
    concurrency,
    "🐂 Crawl worker started, waiting for jobs"
  );

  let events = tokio::spawn({
    let state = Arc::clone(&state);
    let worker = Arc::clone(&worker);
    let crawl_worker = Arc::clone(&crawl_worker);
    async move {
      loop {
        tokio::select! {
          Some(event) = worker.next_event() => {
            // BullMQ emits Completed after storing the return value. The
            // sweeper can repair the crawl marker if this write fails.
            let (job_id, success) = match event {
              WorkerEvent::Completed { job_id, result } if result.get("metadata").is_some() => (job_id, true),
              WorkerEvent::Failed { job_id, .. } => (job_id, false),
              _ => continue,
            };
            if let Err(error) = record_scrape_terminal(&state, &job_id, success).await {
              tracing::warn!(%job_id, %error, "Failed to record terminal crawl result");
            }
          }
          Some(_) = crawl_worker.next_event() => {}
          else => break,
        }
      }
    }
  });
  let sweeper = tokio::spawn(crawl_logic::run_crawl_sweeper(Arc::clone(&state)));
  let health = tokio::spawn(health::serve(Arc::clone(&state)));

  shutdown_signal().await;
  tracing::info!("Shutdown signal received, closing workers");
  sweeper.abort();
  health.abort();
  let scrape_closed = worker.close(SHUTDOWN_GRACE_MS).await;
  let crawl_closed = crawl_worker.close(SHUTDOWN_GRACE_MS).await;
  events.abort();
  scrape_closed?;
  crawl_closed?;
  firecrawl_scrape::shutdown_browser().await;
  tracing::info!("Workers closed");
  Ok(())
}

/// Resolves on Ctrl-C (`SIGINT`) or, on Unix, `SIGTERM` — what container
/// orchestrators send. Best practice per Tokio's graceful-shutdown guide:
/// install both handlers and race them.
pub(crate) async fn shutdown_signal() {
  let ctrl_c = async {
    if tokio::signal::ctrl_c().await.is_err() {
      tracing::warn!("Failed to install CTRL_C handler; shutting down anyway");
    }
  };

  #[cfg(unix)]
  let terminate = async {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
      Ok(mut signal) => {
        signal.recv().await;
      }
      Err(_) => tracing::warn!("Failed to install SIGTERM handler"),
    }
  };

  #[cfg(not(unix))]
  let terminate = std::future::pending::<()>();

  tokio::select! {
    _ = ctrl_c => {},
    _ = terminate => {},
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn scrape_job_payload_shape_matches_the_wire_contract() {
    let internal = json!({ "teamId": "old-team" });
    let value = build_scrape_job_value(ScrapeJobSpec {
      kind: "single_urls",
      url: "https://example.com/a",
      options: &json!({ "formats": ["markdown"] }),
      internal: &internal,
      team_id: "team-1",
      crawl_id: "crawl-1",
      origin: Some("api"),
      crawler_options: None,
      is_source: false,
    });
    // `mode` is the required discriminator; `job_name()` derives
    // `batch_scrape` from it plus the present `crawl_id`.
    assert_eq!(value.get("mode"), Some(&json!("single_urls")));
    assert_eq!(value.get("url"), Some(&json!("https://example.com/a")));
    assert_eq!(
      value.get("scrapeOptions"),
      Some(&json!({ "formats": ["markdown"] }))
    );
    assert_eq!(value.get("team_id"), Some(&json!("team-1")));
    assert_eq!(value.get("crawl_id"), Some(&json!("crawl-1")));
    assert_eq!(value.get("origin"), Some(&json!("api")));
    assert_eq!(value.get("crawlerOptions"), Some(&Value::Null));
    let data: ScrapeJobData = serde_json::from_value(value.clone()).unwrap_or_default();
    assert_eq!(data.mode, firecrawl_queue::JobMode::SingleUrls);
    assert_eq!(data.job_name().as_str(), "batch_scrape");
    // The internal mirror gets the owning team and crawl forced in.
    assert_eq!(
      value
        .get("internalOptions")
        .and_then(|internal| internal.get("teamId")),
      Some(&json!("team-1"))
    );
    assert_eq!(
      value
        .get("internalOptions")
        .and_then(|internal| internal.get("crawlId")),
      Some(&json!("crawl-1"))
    );
  }

  #[test]
  fn sitemap_payloads_are_kickoff_sitemap_jobs() {
    let value = build_scrape_job_value(ScrapeJobSpec {
      kind: "sitemap",
      url: "https://example.com/sitemap.xml",
      options: &json!({}),
      internal: &json!({}),
      team_id: "team",
      crawl_id: "crawl",
      origin: None,
      crawler_options: None,
      is_source: false,
    });
    assert_eq!(value.get("mode"), Some(&json!("kickoff_sitemap")));
    assert_eq!(
      value.get("sitemap_url"),
      Some(&json!("https://example.com/sitemap.xml"))
    );
    let data: ScrapeJobData = serde_json::from_value(value).unwrap_or_default();
    assert_eq!(data.job_name().as_str(), "sitemap");
  }

  #[test]
  fn non_object_internal_becomes_an_object() {
    let value = build_scrape_job_value(ScrapeJobSpec {
      kind: "sitemap",
      url: "https://example.com/sitemap.xml",
      options: &json!({}),
      internal: &json!("bogus"),
      team_id: "team",
      crawl_id: "crawl",
      origin: None,
      crawler_options: None,
      is_source: false,
    });
    let internal = value
      .get("internalOptions")
      .and_then(Value::as_object)
      .cloned();
    let internal = internal.expect("internal is an object");
    assert_eq!(internal.get("teamId"), Some(&json!("team")));
    assert_eq!(internal.get("crawlId"), Some(&json!("crawl")));
  }

  #[test]
  fn serialized_failure_carries_the_code_prefix() {
    let failure = firecrawl_types::error::ScrapeFailure::RacedRedirect;
    let serialized = scrape_job::serialize_failure(&failure);
    assert!(serialized.starts_with("SCRAPE_RACED_REDIRECT_ERROR|{"));
    assert!(serialized.contains("\"message\""));
    let plain = scrape_job::serialize_plain_error("Crawl not found");
    assert!(plain.starts_with("UNKNOWN_ERROR|{"));
    assert!(plain.contains("Crawl not found"));
  }
}
