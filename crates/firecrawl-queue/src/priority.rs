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

/// Resolves the scheduling priority for a job. With the self-host
/// `noLimits` module the resolved value is always the base priority, exactly
/// like the original's `resolveJobPriority(ctx, base)` — the limits module
/// hook point is not part of the self-host surface.
pub fn resolve_job_priority(base: i32) -> i32 {
  base
}

#[cfg(test)]
mod tests {
  use super::*;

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
