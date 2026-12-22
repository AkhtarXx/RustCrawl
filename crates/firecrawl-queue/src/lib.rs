//! Job queue and Redis-backed crawl state, ported from
//! `apps/api/src/services/queue-service.ts` (queue registry),
//! `apps/api/src/services/queue-jobs.ts` (job enqueueing),
//! `apps/api/src/lib/crawl-redis.ts` (crawl state),
//! `apps/api/src/lib/crawl-state-store.ts` (store selection),
//! `apps/api/src/lib/idempotency.ts` + `apps/api/src/service/defaults.ts`
//! (`redisIdempotency`) and `apps/api/src/lib/limits.ts`
//! (`resolveJobPriority`).
//!
//! Deviation (documented in the port plan): the original's `nuq` queue
//! library (Postgres/RabbitMQ/FoundationDB backends) is replaced by BullMQ
//! on Redis — the queue library the original itself used before nuq — via
//! the official Rust `bullmq` crate, which is wire-compatible with Node
//! BullMQ. Queue names, job payloads and the public API stay compatible.
//! Self-host has a single Redis instance, so the multi-store crawl-state
//! fallback selection of `crawl-state-store.ts` collapses to the one
//! `REDIS_URL` store.

pub mod concurrency_repair;
pub mod crawl_store;
pub mod error;
pub mod idempotency;
pub mod job;
#[cfg(feature = "nuq-wire")]
pub mod nuq_slots;
#[cfg(feature = "nuq-wire")]
pub mod nuq_wire;
pub mod priority;
pub mod queue;
pub mod registry;

pub use bullmq::types::JobCounts;
pub use crawl_store::{CrawlJobRef, CrawlStore, StoredCrawl, connect_redis};
pub use error::QueueError;
pub use idempotency::IdempotencyStore;
pub use job::{
  CrawlDelay, JobCrawlerOptions, JobMode, JobName, ScrapeJobData, ScrapeJobInternal, SitemapFetch,
  SitemapMode, V1OriginalFormat, WebhookConfig, WebhookEvent,
};
pub use priority::{
  BATCH_JOB_PRIORITY, CRAWL_JOB_PRIORITY, DEFAULT_JOB_PRIORITY, LARGE_BATCH_JOB_PRIORITY,
  SCRAPE_JOB_PRIORITY, resolve_job_priority,
};
pub use queue::{
  CRAWL_QUEUE_NAME, CRAWL_STATUS_QUEUE_NAME, PRECRAWL_QUEUE_NAME, QueueService, SCRAPE_QUEUE_NAME,
  ScrapeJob, new_job_id, redis_connection_options,
};
