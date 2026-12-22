//! Queue errors, ported from the error surfaces of
//! `apps/api/src/services/queue-jobs.ts` (`ScrapeJobTimeoutError`,
//! `QueueFullError` propagation), `apps/api/src/lib/crawl-redis.ts`
//! ("Failed to add crawl job", "URL lock pipeline failed after retries",
//! "Failed to lock URLs after retries", "Failed to mark crawl job as done
//! after retries") and `apps/api/src/service/defaults.ts`
//! ("REDIS_URL is not configured").

use thiserror::Error;

/// Everything that can go wrong while producing queue jobs or maintaining
/// crawl state in Redis.
#[derive(Debug, Error)]
pub enum QueueError {
  /// A Redis command or connection failed.
  #[error("redis error: {0}")]
  Redis(#[from] redis::RedisError),

  /// A deployment requested NuQ on FoundationDB.
  #[error(
    "FoundationDB queue runtime is unavailable in this build; cannot start Redis workers for the requested FoundationDB deployment"
  )]
  FoundationDbUnavailable,

  /// A FoundationDB queue operation failed or the backend is unavailable.
  #[error("FoundationDB queue error: {0}")]
  FoundationDb(String),

  /// A BullMQ queue operation failed.
  #[error("bullmq error: {0}")]
  BullMq(#[from] bullmq::Error),

  /// A job payload or stored crawl could not be (de)serialized.
  #[error("serialization error: {0}")]
  Serialization(#[from] serde_json::Error),

  /// A URL could not be parsed where the original's `new URL()` would throw.
  #[error("invalid url: {0}")]
  InvalidUrl(String),

  /// `REDIS_URL` is required for the requested operation. The original
  /// throws `"REDIS_URL is not configured"` from the idempotency module.
  #[error("redis is not configured: REDIS_URL is not set")]
  NotConfigured,

  /// A retried Redis pipeline kept failing. The original throws after three
  /// attempts (e.g. `"Failed to mark crawl job as done after retries"`).
  #[error("redis pipeline failed after retries ({operation}): {source}")]
  PipelineFailed {
    /// The operation that kept failing, for log filtering.
    operation: &'static str,
    /// The error observed on the final attempt.
    #[source]
    source: redis::RedisError,
  },
}
