//! Job priority resolution, ported from `resolveJobPriority` in
//! `apps/api/src/lib/limits.ts`.
//!
//! The original asks the installed service's limits module
//! (`currentLimits().jobPriority({ ctx, base })`) and falls back to the base
//! priority when the module throws (even if the error-report callback itself
//! fails). Self-host installs `noLimits` (see
//! `apps/api/src/service/defaults.ts`), whose `jobPriority` passes the base
//! through, so the port resolves directly to the base value — the same value
//! every original self-host call site receives.
//!
//! BullMQ priorities are lower-is-first; the base values below are the ones
//! the original's call sites pass in.

/// Base priority for a synchronous `/v2/scrape` job
/// (`controllers/v2/scrape.ts` calls `resolveJobPriority(ctx, 10, ...)`).
pub const SCRAPE_JOB_PRIORITY: i32 = 10;

/// Base priority for a crawl kickoff's discovered-page jobs
/// (`services/worker/scrape-worker.ts` calls
/// `resolveJobPriority(kickoffCtx, 15, ...)`).
pub const CRAWL_JOB_PRIORITY: i32 = 15;

/// Default priority for batch scrape members
/// (`controllers/v2/batch-scrape.ts` uses a default of `20`).
pub const BATCH_JOB_PRIORITY: i32 = 20;

/// Batch scrapes over 1000 URLs resolve through the limits module with a
/// base of 21 (`controllers/v2/batch-scrape.ts`).
pub const LARGE_BATCH_JOB_PRIORITY: i32 = 21;

/// Priority used when none was resolved; `queue-jobs.ts` defaults the
/// `priority` argument of `addScrapeJob`/`addScrapeJobs` to `0`.
pub const DEFAULT_JOB_PRIORITY: i32 = 0;

/// Trusted process-local limits extension. Redis priorities are bounded.
pub type Resolver = fn(i32) -> Option<i32>;
static RESOLVER: std::sync::OnceLock<Resolver> = std::sync::OnceLock::new();

pub fn install_priority_resolver(resolver: Resolver) -> Result<(), Resolver> {
  RESOLVER.set(resolver)
}

fn resolve(base: i32, resolver: Option<&Resolver>) -> i32 {
  resolver
    .and_then(|f| std::panic::catch_unwind(|| f(base)).ok().flatten())
    .filter(|p| (0..=2_097_152).contains(p))
    .unwrap_or(base)
}

pub fn resolve_job_priority(base: i32) -> i32 {
  resolve(base, RESOLVER.get())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn handles_resolver_failure_and_invalid_overrides() {
    let priority: Resolver = |_| Some(7);
    let invalid: Resolver = |_| Some(-1);
    let missing: Resolver = |_| None;
    assert_eq!(resolve(20, Some(&priority)), 7);
    assert_eq!(resolve(20, Some(&invalid)), 20);
    assert_eq!(resolve(20, Some(&missing)), 20);
  }
  #[test]
  fn resolves_to_the_base_priority() {
    assert_eq!(resolve_job_priority(SCRAPE_JOB_PRIORITY), 10);
    assert_eq!(resolve_job_priority(CRAWL_JOB_PRIORITY), 15);
    assert_eq!(resolve_job_priority(BATCH_JOB_PRIORITY), 20);
    assert_eq!(resolve_job_priority(LARGE_BATCH_JOB_PRIORITY), 21);
  }

  #[test]
  fn base_priorities_match_the_original_call_sites() {
    assert_eq!(SCRAPE_JOB_PRIORITY, 10);
    assert_eq!(CRAWL_JOB_PRIORITY, 15);
    assert_eq!(BATCH_JOB_PRIORITY, 20);
    assert_eq!(LARGE_BATCH_JOB_PRIORITY, 21);
    assert_eq!(DEFAULT_JOB_PRIORITY, 0);
  }
}
