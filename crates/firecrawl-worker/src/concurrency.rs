//! A Redis-backed team limit shared by every worker using the same queue.

use std::future::Future;
use std::time::Duration;

use rand::Rng;
use redis::aio::ConnectionManager;
use tokio::time::Instant;
use uuid::Uuid;

const LEASE_MS: u64 = 30_000;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const REDIS_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_POLL_MS: u64 = 250;

// Use Redis's clock so replicas agree about when a slot has expired.
const ACQUIRE: &str = r#"
local t = redis.call('TIME')
local now = t[1] * 1000 + math.floor(t[2] / 1000)
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now)
if redis.call('ZCARD', KEYS[1]) >= tonumber(ARGV[2]) then return 0 end
redis.call('ZADD', KEYS[1], now + ARGV[3], ARGV[1])
redis.call('PEXPIRE', KEYS[1], ARGV[3])
return 1
"#;

// A renewal must never recreate a slot after its lease has expired.
const RENEW: &str = r#"
local t = redis.call('TIME')
local now = t[1] * 1000 + math.floor(t[2] / 1000)
local expires = redis.call('ZSCORE', KEYS[1], ARGV[1])
if not expires or tonumber(expires) <= now then return 0 end
redis.call('ZADD', KEYS[1], 'XX', now + ARGV[2], ARGV[1])
redis.call('PEXPIRE', KEYS[1], ARGV[2])
return 1
"#;

#[derive(Debug, thiserror::Error)]
pub enum ConcurrencyError {
  #[error("Timed out waiting for a team concurrency slot")]
  WaitTimeout,
  #[error("Team concurrency lease expired or was lost")]
  LeaseLost,
  #[error("Redis did not answer the team concurrency request in time")]
  RedisTimeout,
  #[error("Team concurrency Redis operation failed: {0}")]
  Redis(#[from] redis::RedisError),
}

#[derive(Debug)]
pub struct TeamConcurrencyLimiter {
  redis: ConnectionManager,
}

#[derive(Debug)]
struct Lease {
  redis: ConnectionManager,
  key: String,
  token: String,
  acquired_at: Instant,
}

#[derive(Debug)]
pub struct ConcurrencyPermit {
  lease: Option<Lease>,
}

impl TeamConcurrencyLimiter {
  pub fn new(redis: ConnectionManager) -> Self {
    Self { redis }
  }

  pub fn limit_for(config: &firecrawl_types::Config) -> Option<usize> {
    let limit = config.max_concurrent_jobs as usize;
    (limit > 0).then_some(limit)
  }

  pub async fn acquire(
    &self,
    team_id: &str,
    holder_id: &str,
    limit: Option<usize>,
    wait_timeout: Option<Duration>,
  ) -> Result<ConcurrencyPermit, ConcurrencyError> {
    let Some(limit) = limit.filter(|limit| *limit > 0) else {
      return Ok(ConcurrencyPermit { lease: None });
    };
    let acquire = self.wait_for_slot(team_id, holder_id, limit);
    match wait_timeout {
      Some(timeout) => tokio::time::timeout(timeout, acquire)
        .await
        .map_err(|_| ConcurrencyError::WaitTimeout)?,
      None => acquire.await,
    }
  }

  async fn wait_for_slot(
    &self,
    team_id: &str,
    holder_id: &str,
    limit: usize,
  ) -> Result<ConcurrencyPermit, ConcurrencyError> {
    let mut lease = Lease {
      redis: self.redis.clone(),
      key: firecrawl_queue::concurrency_repair::team_lease_key(team_id),
      // Distinguish the same job being attempted again after a worker loss.
      token: format!("{holder_id}:{}", Uuid::new_v4()),
      acquired_at: Instant::now(),
    };
    let mut delay_ms = 25_u64;
    loop {
      lease.acquired_at = Instant::now();
      let acquired = lease
        .query(
          redis::cmd("EVAL")
            .arg(ACQUIRE)
            .arg(1)
            .arg(&lease.key)
            .arg(&lease.token)
            .arg(limit)
            .arg(LEASE_MS),
        )
        .await?;
      if acquired == 1 {
        return Ok(ConcurrencyPermit { lease: Some(lease) });
      }
      let jitter = rand::rng().random_range(0..delay_ms.saturating_div(4).max(1));
      tokio::time::sleep(Duration::from_millis(delay_ms.saturating_add(jitter))).await;
      delay_ms = delay_ms
        .saturating_add(delay_ms.saturating_div(2))
        .min(MAX_POLL_MS);
    }
  }
}

impl ConcurrencyPermit {
  /// Keep the lease alive only while this work is running. Cancel the work if
  /// Redis can no longer confirm ownership, so a stale job cannot run on an
  /// expired lease.
  pub async fn run<T>(mut self, work: impl Future<Output = T>) -> Result<T, ConcurrencyError> {
    let result = match self.lease.as_ref() {
      Some(lease) => tokio::select! {
        biased;
        error = lease.monitor() => Err(error),
        result = work => Ok(result),
      },
      None => Ok(work.await),
    };
    if let Some(lease) = self.lease.take() {
      lease.release().await;
    }
    result
  }
}

impl Drop for ConcurrencyPermit {
  fn drop(&mut self) {
    // Explicit release is awaited on normal completion. Cancellation attempts
    // the same cleanup, and worker death is covered by Redis expiry.
    if let Some(lease) = self.lease.take()
      && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
      runtime.spawn(lease.release());
    }
  }
}

impl Lease {
  async fn query(&self, command: &mut redis::Cmd) -> Result<i64, ConcurrencyError> {
    let mut conn = self.redis.clone();
    Ok(
      tokio::time::timeout(REDIS_TIMEOUT, command.query_async(&mut conn))
        .await
        .map_err(|_| ConcurrencyError::RedisTimeout)??,
    )
  }

  async fn monitor(&self) -> ConcurrencyError {
    let duration = Duration::from_millis(LEASE_MS);
    let mut renewed_at = self.acquired_at;
    loop {
      if renewed_at.elapsed() >= duration {
        return ConcurrencyError::LeaseLost;
      }
      tokio::time::sleep(HEARTBEAT_INTERVAL.saturating_sub(renewed_at.elapsed())).await;
      let started = Instant::now();
      let remaining = duration.saturating_sub(renewed_at.elapsed());
      if remaining.is_zero() {
        return ConcurrencyError::LeaseLost;
      }
      let mut command = redis::cmd("EVAL");
      command
        .arg(RENEW)
        .arg(1)
        .arg(&self.key)
        .arg(&self.token)
        .arg(LEASE_MS);
      match tokio::time::timeout(remaining, self.query(&mut command)).await {
        Ok(Ok(1)) => renewed_at = started,
        Ok(Err(error)) => return error,
        _ => return ConcurrencyError::LeaseLost,
      }
    }
  }

  async fn release(self) {
    if let Err(error) = self
      .query(redis::cmd("ZREM").arg(&self.key).arg(&self.token))
      .await
    {
      tracing::warn!(%error, "Team concurrency slot will be released by lease expiry");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use firecrawl_types::Config;

  #[test]
  fn limit_follows_max_concurrent_jobs() {
    let mut config = Config::from_env();
    config.max_concurrent_jobs = 0;
    assert_eq!(TeamConcurrencyLimiter::limit_for(&config), None);
    config.max_concurrent_jobs = 5;
    assert_eq!(TeamConcurrencyLimiter::limit_for(&config), Some(5));
  }

  #[tokio::test]
  #[ignore = "requires an isolated Redis at REDIS_URL"]
  async fn workers_share_slots_and_reject_expired_renewals()
  -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("REDIS_URL")?;
    let one = TeamConcurrencyLimiter::new(firecrawl_queue::connect_redis(&url).await?);
    let two = TeamConcurrencyLimiter::new(firecrawl_queue::connect_redis(&url).await?);
    let team = Uuid::new_v4().to_string();
    let first = one.acquire(&team, "job", Some(1), None).await?;
    assert!(matches!(
      two
        .acquire(&team, "job", Some(1), Some(Duration::from_millis(50)))
        .await,
      Err(ConcurrencyError::WaitTimeout)
    ));
    assert_eq!(first.run(async { 7 }).await?, 7);
    let second = two.acquire(&team, "job", Some(1), None).await?;
    let lease = second
      .lease
      .as_ref()
      .ok_or("second worker did not get a lease")?;
    lease
      .query(redis::cmd("ZADD").arg(&lease.key).arg(0).arg(&lease.token))
      .await?;
    let lost = second.run(std::future::pending::<()>()).await;
    assert!(matches!(lost, Err(ConcurrencyError::LeaseLost)));
    let third = one.acquire(&team, "job", Some(1), None).await?;
    third.run(async {}).await?;
    Ok(())
  }
}
