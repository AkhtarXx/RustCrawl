//! Per-team concurrency limiting, ported coarsely for self-host from
//! `apps/api/src/services/worker/team-semaphore.ts` (the Redis-lease
//! semaphore) and `apps/api/src/lib/concurrency-limit.ts` (the active-jobs
//! registry).
//!
//! The original keeps a Redis ZSET of active job ids per team
//! (`pushConcurrencyLimitActiveJob`, TTL 60s, renewed on an interval) and a
//! Lua-scripted semaphore whose acquire loop backs off 25ms -> 250ms with
//! jitter. The self-host port holds the same shape with in-process
//! primitives: a `tokio::sync::Semaphore` per team and an in-memory
//! active-jobs registry, equivalent because a self-host deployment runs one
//! worker process per queue.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use firecrawl_types::error::ScrapeFailure;
use rand::Rng;

/// `acquireBlocking`'s backoff curve from team-semaphore.ts.
const BASE_DELAY_MS: u64 = 25;
const MAX_DELAY_MS: u64 = 250;
/// The per-team active-jobs registry — the in-memory mirror of the original's
/// `concurrency-limit:<team>` ZSET.
#[derive(Debug, Default)]
struct ActiveJobs {
  teams: BTreeMap<String, BTreeMap<String, std::time::Instant>>,
}

/// Per-team semaphores plus the active-jobs registry.
///
/// The original's semaphore leases expire after 30s (`SEMAPHORE_TTL`) and are
/// renewed on an interval; the in-process port holds the permit for the job's
/// whole runtime instead, which needs no renewal.
#[derive(Debug, Default)]
pub struct TeamConcurrencyLimiter {
  semaphores: Mutex<HashMap<String, Arc<Semaphore>>>,
  active: Mutex<ActiveJobs>,
}

/// A held team slot. Released by drop, like the original's `release()` +
/// `removeConcurrencyLimitActiveJob` pair.
#[derive(Debug)]
pub struct ConcurrencyPermit {
  /// `None` on the unlimited (`limit === null`) bypass.
  permit: Option<OwnedSemaphorePermit>,
  team_id: String,
  holder_id: String,
  limiter: Arc<TeamConcurrencyLimiter>,
}

impl Drop for ConcurrencyPermit {
  fn drop(&mut self) {
    if self.permit.is_some() {
      self
        .limiter
        .remove_concurrency_limit_active_job(&self.team_id, &self.holder_id);
    }
  }
}

impl TeamConcurrencyLimiter {
  /// `withSemaphore`'s `limit === null` bypass: self-host runs without team
  /// limits unless `MAX_CONCURRENT_JOBS` opts in (0 = unlimited).
  pub fn limit_for(config: &firecrawl_types::Config) -> Option<usize> {
    let limit = config.max_concurrent_jobs as usize;
    (limit > 0).then_some(limit)
  }

  fn semaphore(&self, team_id: &str, limit: usize) -> Arc<Semaphore> {
    let Ok(mut semaphores) = self.semaphores.lock() else {
      return Arc::new(Semaphore::new(limit.max(1)));
    };
    let limit = limit.max(1);
    semaphores
      .entry(team_id.to_string())
      .or_insert_with(|| Arc::new(Semaphore::new(limit)))
      .clone()
  }

  /// `pushConcurrencyLimitActiveJob`: registers a job as holding a team slot.
  pub fn push_concurrency_limit_active_job(&self, team_id: &str, job_id: &str) {
    if let Ok(mut active) = self.active.lock() {
      active
        .teams
        .entry(team_id.to_string())
        .or_default()
        .insert(job_id.to_string(), std::time::Instant::now());
    }
  }

  /// `removeConcurrencyLimitActiveJob`.
  pub fn remove_concurrency_limit_active_job(&self, team_id: &str, job_id: &str) {
    if let Ok(mut active) = self.active.lock()
      && let Some(team) = active.teams.get_mut(team_id)
    {
      team.remove(job_id);
    }
  }

  /// `count`: how many jobs hold the team's slots right now.
  pub fn active_count(&self, team_id: &str) -> usize {
    let Ok(active) = self.active.lock() else {
      return 0;
    };
    active
      .teams
      .get(team_id)
      .map(|team| team.len())
      .unwrap_or(0)
  }

  /// `acquireBlocking`: polls the team semaphore with the original's backoff
  /// (25ms base, x1.5 growth, 250ms cap, jitter of up to a quarter of the
  /// delay) until a slot frees up or the deadline passes, in which case the
  /// `ConcurrencyQueueTimeoutError` behavior fires. Returns a bypass permit
  /// when the team has no limit.
  pub async fn acquire(
    self: &Arc<Self>,
    team_id: &str,
    holder_id: &str,
    limit: Option<usize>,
    timeout: Option<Duration>,
  ) -> Result<ConcurrencyPermit, ScrapeFailure> {
    let Some(limit) = limit else {
      tracing::debug!(team_id, "Bypassing concurrency limit");
      return Ok(ConcurrencyPermit {
        permit: None,
        team_id: team_id.to_string(),
        holder_id: holder_id.to_string(),
        limiter: Arc::clone(self),
      });
    };

    let semaphore = self.semaphore(team_id, limit);
    // No timeout means waiting for as long as it takes.
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let mut delay_ms = BASE_DELAY_MS;

    loop {
      if let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() {
        tracing::debug!(team_id, holder_id, "Acquired concurrency slot");
        // Register the job as holding the team slot, like the original's
        // `pushConcurrencyLimitActiveJob` inside `withSemaphore`; the
        // permit's `Drop` removes it again.
        self.push_concurrency_limit_active_job(team_id, holder_id);
        return Ok(ConcurrencyPermit {
          permit: Some(permit),
          team_id: team_id.to_string(),
          holder_id: holder_id.to_string(),
          limiter: Arc::clone(self),
        });
      }
      if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        tracing::warn!(
          team_id,
          holder_id,
          "Timed out waiting for a concurrency slot"
        );
        return Err(ScrapeFailure::ConcurrencyQueueTimeout);
      }
      let jitter_bound = delay_ms.checked_div(4).unwrap_or(1).max(1);
      let jitter = rand::rng().random_range(0..jitter_bound);
      tokio::time::sleep(Duration::from_millis(delay_ms.saturating_add(jitter))).await;
      delay_ms = delay_ms
        .saturating_mul(3)
        .checked_div(2)
        .unwrap_or(MAX_DELAY_MS)
        .min(MAX_DELAY_MS);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use firecrawl_types::Config;

  fn config_with_max(max: u32) -> Config {
    let mut config = Config::from_env();
    config.max_concurrent_jobs = max;
    config
  }

  #[test]
  fn limit_follows_max_concurrent_jobs() {
    assert_eq!(TeamConcurrencyLimiter::limit_for(&config_with_max(0)), None);
    assert_eq!(
      TeamConcurrencyLimiter::limit_for(&config_with_max(5)),
      Some(5)
    );
  }

  #[test]
  fn registry_tracks_active_jobs_like_the_original() {
    let limiter = TeamConcurrencyLimiter::default();
    limiter.push_concurrency_limit_active_job("team", "job-1");
    limiter.push_concurrency_limit_active_job("team", "job-2");
    assert_eq!(limiter.active_count("team"), 2);
    limiter.remove_concurrency_limit_active_job("team", "job-1");
    assert_eq!(limiter.active_count("team"), 1);
    assert_eq!(limiter.active_count("other"), 0);
  }

  #[tokio::test]
  async fn permit_release_frees_the_slot_for_the_next_job() {
    let limiter = Arc::new(TeamConcurrencyLimiter::default());
    let first = match limiter.acquire("team", "job-1", Some(1), None).await {
      Ok(permit) => permit,
      Err(_) => return,
    };
    assert_eq!(limiter.active_count("team"), 1);

    let limiter_two = Arc::clone(&limiter);
    let waiter = tokio::task::spawn(async move {
      limiter_two
        .acquire("team", "job-2", Some(1), Some(Duration::from_secs(5)))
        .await
    });

    // The slot is held, so the waiter is backed off; releasing it lets the
    // waiter through on its next poll.
    drop(first);
    let second = waiter.await.ok().and_then(|result| result.ok());
    assert!(second.is_some());
    // The waiter's permit is what holds the registry entry now.
    assert_eq!(limiter.active_count("team"), 1);
    drop(second);
    assert_eq!(limiter.active_count("team"), 0);
  }

  #[tokio::test]
  async fn timeout_fires_concurrency_queue_failure() {
    let limiter = Arc::new(TeamConcurrencyLimiter::default());
    let held = match limiter.acquire("team", "job-1", Some(1), None).await {
      Ok(permit) => permit,
      Err(_) => return,
    };
    let outcome = limiter
      .acquire("team", "job-2", Some(1), Some(Duration::from_millis(50)))
      .await;
    drop(held);
    assert!(matches!(
      outcome,
      Err(ScrapeFailure::ConcurrencyQueueTimeout)
    ));
  }

  #[tokio::test]
  async fn unlimited_teams_bypass_the_semaphore() {
    let limiter = Arc::new(TeamConcurrencyLimiter::default());
    let first = limiter.acquire("team", "job-1", None, None).await.is_ok();
    let second = limiter.acquire("team", "job-2", None, None).await.is_ok();
    assert!(first && second);
  }
}
