//! Queue errors, ported from the error surfaces of
//! `apps/api/src/services/queue-jobs.ts` (`ScrapeJobTimeoutError`,
//! `QueueFullError` propagation), `apps/api/src/lib/queue-full-error.ts`,
//! `apps/api/src/lib/crawl-redis.ts` ("Failed to add crawl job", "URL lock
//! pipeline failed after retries", "Failed to lock URLs after retries",
//! "Failed to mark crawl job as done after retries") and
//! `apps/api/src/service/defaults.ts` ("REDIS_URL is not configured").

use std::fmt;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The class name upstream gives the queue-full error (`QUEUE_FULL_ERROR_NAME`).
pub const QUEUE_FULL_ERROR_NAME: &str = "QueueFullError";

/// `QueueFullError` from `lib/queue-full-error.ts`: a plain `Error` carrying
/// `name = "QueueFullError"` and `statusCode = 429`, thrown before a job is
/// admitted when a bounded concurrency/queue gate is full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueFullError {
  pub queue_size: u64,
  pub queue_limit: u64,
}

impl QueueFullError {
  pub fn new(queue_size: u64, queue_limit: u64) -> Self {
    Self {
      queue_size,
      queue_limit,
    }
  }

  /// The exact upstream message, including the documentation link.
  pub fn message(&self) -> String {
    format!(
      "Queue limit reached: your team has {} jobs queued (limit: {}). Please wait for existing jobs to complete before adding more, or upgrade your plan for a higher limit. For more info, see https://docs.firecrawl.dev/rate-limits#concurrent-browser-limits",
      self.queue_size, self.queue_limit
    )
  }

  pub const fn status_code(&self) -> u16 {
    429
  }

  pub const fn name(&self) -> &'static str {
    QUEUE_FULL_ERROR_NAME
  }

  /// The serialized identity used by the API error response and any wire
  /// transport: class name, HTTP status, queue counters and message.
  pub fn to_wire(&self) -> QueueFullWire {
    QueueFullWire {
      name: QUEUE_FULL_ERROR_NAME.to_string(),
      status_code: self.status_code(),
      queue_size: self.queue_size,
      queue_limit: self.queue_limit,
      message: self.message(),
    }
  }

  pub fn from_wire(wire: &QueueFullWire) -> Result<Self, String> {
    if wire.name != QUEUE_FULL_ERROR_NAME {
      return Err(format!("unexpected queue-full error name: {}", wire.name));
    }
    if wire.status_code != 429 {
      return Err(format!(
        "unexpected queue-full status code: {}",
        wire.status_code
      ));
    }
    Ok(Self::new(wire.queue_size, wire.queue_limit))
  }
}

impl fmt::Display for QueueFullError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.message())
  }
}

impl std::error::Error for QueueFullError {}

/// The JSON shape `QueueFullError` keeps across serialization so its identity
/// (`name`, `statusCode`) and public response fields (`error` message) survive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueFullWire {
  pub name: String,
  pub status_code: u16,
  pub queue_size: u64,
  pub queue_limit: u64,
  pub message: String,
}

impl Serialize for QueueFullError {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    self.to_wire().serialize(serializer)
  }
}

impl<'de> Deserialize<'de> for QueueFullError {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    let wire = QueueFullWire::deserialize(deserializer)?;
    Self::from_wire(&wire).map_err(serde::de::Error::custom)
  }
}

/// A bounded admission gate for queued jobs. It mirrors the queue-limit
/// check in `queue-jobs.ts`: when the pending queue is at its limit, adding
/// another job throws `QueueFullError` with the current size and the limit;
/// releasing a job admits the next one.
#[derive(Debug)]
pub struct BoundedQueue {
  capacity: usize,
  queued: Mutex<usize>,
}

impl BoundedQueue {
  pub fn new(capacity: usize) -> Arc<Self> {
    Arc::new(Self {
      capacity,
      queued: Mutex::new(0),
    })
  }

  pub fn capacity(&self) -> usize {
    self.capacity
  }

  pub fn len(&self) -> usize {
    *self
      .queued
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
  }

  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  pub fn is_full(&self) -> bool {
    self.len() >= self.capacity
  }

  /// Admits one job, or returns the upstream-shaped `QueueFullError` when
  /// the queue is saturated. The returned slot releases its place on drop.
  pub fn try_admit(self: &Arc<Self>) -> Result<QueueSlot, QueueFullError> {
    let mut queued = self
      .queued
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    if *queued >= self.capacity {
      return Err(QueueFullError::new(*queued as u64, self.capacity as u64));
    }
    *queued = queued.saturating_add(1);
    Ok(QueueSlot {
      queue: Arc::clone(self),
    })
  }
}

/// A held place in a [`BoundedQueue`]; dropping it releases the place.
#[derive(Debug)]
pub struct QueueSlot {
  queue: Arc<BoundedQueue>,
}

impl Drop for QueueSlot {
  fn drop(&mut self) {
    let mut queued = self
      .queue
      .queued
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    *queued = queued.saturating_sub(1);
  }
}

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

  /// The bounded job queue is full (`QueueFullError`, HTTP 429).
  #[error("{0}")]
  QueueFull(#[from] QueueFullError),
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn saturated_bounded_queue_reports_queue_full_and_admits_after_release() {
    let queue = BoundedQueue::new(2);
    assert_eq!(queue.capacity(), 2);
    let first = queue.try_admit().expect("first slot");
    let second = queue.try_admit().expect("second slot");
    assert!(queue.is_full());
    assert_eq!(queue.len(), 2);

    let error = queue.try_admit().expect_err("queue is full");
    assert_eq!(error.name(), "QueueFullError");
    assert_eq!(error.status_code(), 429);
    assert_eq!(error.queue_size, 2);
    assert_eq!(error.queue_limit, 2);
    assert_eq!(
      error.message(),
      "Queue limit reached: your team has 2 jobs queued (limit: 2). Please wait for existing jobs to complete before adding more, or upgrade your plan for a higher limit. For more info, see https://docs.firecrawl.dev/rate-limits#concurrent-browser-limits"
    );

    // The identity survives serialization through both JSON and the queue
    // error enum.
    let json = serde_json::to_string(&error).expect("serialize queue-full");
    let decoded: QueueFullError = serde_json::from_str(&json).expect("deserialize queue-full");
    assert_eq!(decoded, error);
    let wire: QueueFullWire = serde_json::from_str(&json).expect("wire shape");
    assert_eq!(wire.name, "QueueFullError");
    assert_eq!(wire.status_code, 429);
    assert_eq!(wire.queue_size, 2);
    assert_eq!(wire.queue_limit, 2);
    assert_eq!(wire.message, error.message());
    let queue_error = QueueError::from(error.clone());
    assert!(matches!(queue_error, QueueError::QueueFull(ref inner) if inner == &error));
    assert_eq!(queue_error.to_string(), error.message());

    drop(first);
    assert_eq!(queue.len(), 1);
    assert!(!queue.is_full());
    let third = queue.try_admit().expect("slot after release");
    assert_eq!(queue.len(), 2);
    assert!(queue.try_admit().is_err());
    drop((second, third));
    assert!(queue.is_empty());
  }

  #[test]
  fn zero_capacity_queue_is_always_full() {
    let queue = BoundedQueue::new(0);
    let error = queue.try_admit().expect_err("zero capacity");
    assert_eq!((error.queue_size, error.queue_limit), (0, 0));
  }

  #[test]
  fn queue_full_wire_rejects_a_foreign_error_identity() {
    let mut wire = QueueFullError::new(1, 1).to_wire();
    wire.name = "OtherError".to_string();
    assert!(QueueFullError::from_wire(&wire).is_err());
    let mut wire = QueueFullError::new(1, 1).to_wire();
    wire.status_code = 500;
    assert!(QueueFullError::from_wire(&wire).is_err());
  }
}
