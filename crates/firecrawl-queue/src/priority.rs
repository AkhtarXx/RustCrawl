//! Job priority resolution, ported from `resolveJobPriority` in
//! `apps/api/src/lib/limits.ts`.
//!
//! The original asks the installed service's limits module
//! (`currentLimits().jobPriority({ ctx, base })`) with the request context
//! and falls back to the base priority when the module throws (even if the
//! error-report callback itself fails). The resolver is asynchronous because
//! limits modules can consult remote state, and it receives the owning
//! request's context so two owners can receive different overrides for the
//! same base priority.
//!
//! Self-host installs no resolver, whose behavior matches `noLimits()`: pass
//! the base priority through unchanged.
//!
//! BullMQ priorities are lower-is-first; the base values below are the ones
//! the original's call sites pass in.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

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

/// BullMQ's highest accepted priority (`2 ** 21`).
pub const MAX_JOB_PRIORITY: i32 = 2_097_152;

/// The request/owner context carried into priority resolution. Mirrors the
/// fields of `RequestContext` (`service/request-context.ts`) that a limits
/// module can key overrides on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPriorityContext {
  pub team_id: String,
  pub zero_data_retention: bool,
  pub us_only: bool,
  pub crawl_id: Option<String>,
  pub origin: Option<String>,
}

impl JobPriorityContext {
  pub fn new(team_id: impl Into<String>) -> Self {
    Self {
      team_id: team_id.into(),
      zero_data_retention: false,
      us_only: false,
      crawl_id: None,
      origin: None,
    }
  }

  pub fn with_zero_data_retention(mut self, zero_data_retention: bool) -> Self {
    self.zero_data_retention = zero_data_retention;
    self
  }

  pub fn with_us_only(mut self, us_only: bool) -> Self {
    self.us_only = us_only;
    self
  }

  pub fn with_crawl_id(mut self, crawl_id: Option<String>) -> Self {
    self.crawl_id = crawl_id;
    self
  }

  pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
    self.origin = Some(origin.into());
    self
  }
}

/// The future an asynchronous priority resolver returns: the override, or a
/// failure that falls back to the base priority.
pub type PriorityFuture = Pin<Box<dyn Future<Output = Result<i32, String>> + Send + 'static>>;

/// Trusted process-local limits extension. Redis/BullMQ priorities are
/// bounded, so out-of-range overrides fall back to the base.
pub type AsyncResolver = Arc<dyn Fn(JobPriorityContext, i32) -> PriorityFuture + Send + Sync>;

static RESOLVER: OnceLock<AsyncResolver> = OnceLock::new();

/// Installs the process-wide priority resolver. A second install returns the
/// resolver it was given, mirroring a once-initialized service slot.
pub fn install_priority_resolver(resolver: AsyncResolver) -> Result<(), AsyncResolver> {
  RESOLVER.set(resolver)
}

fn valid_priority(priority: i32) -> bool {
  (0..=MAX_JOB_PRIORITY).contains(&priority)
}

/// Wraps a boxed future so a panic while polling it is caught and turned into
/// `Err`, mirroring the `try { await ... } catch` around the limits module in
/// the original. `Pin<Box<dyn Future>>` is `Unpin`, so this wrapper is too and
/// needs no unsafe projection.
struct CatchUnwindFuture {
  future: PriorityFuture,
}

impl Future for CatchUnwindFuture {
  type Output = Result<Result<i32, String>, Box<dyn std::any::Any + Send>>;

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let future = &mut self.future;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| future.as_mut().poll(cx))) {
      Ok(Poll::Ready(result)) => Poll::Ready(Ok(result)),
      Ok(Poll::Pending) => Poll::Pending,
      Err(payload) => Poll::Ready(Err(payload)),
    }
  }
}

/// Resolves `base` through `resolver` with `ctx`, falling back to `base` when
/// the resolver fails, panics before returning or while polling its future, or
/// returns an invalid priority. `on_error` is invoked with a description of
/// the failure; a panic inside `on_error` is swallowed so the base fallback is
/// preserved.
pub async fn resolve_job_priority_with_resolver(
  ctx: &JobPriorityContext,
  base: i32,
  resolver: Option<&AsyncResolver>,
  on_error: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> i32 {
  let Some(resolver) = resolver else {
    return base;
  };
  let report = |message: &str| {
    if let Some(on_error) = on_error {
      let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_error(message)));
    }
  };
  let future =
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| resolver(ctx.clone(), base))) {
      Ok(future) => future,
      Err(_) => {
        report("priority resolver panicked");
        return base;
      }
    };
  match (CatchUnwindFuture { future }).await {
    Ok(Ok(priority)) if valid_priority(priority) => priority,
    Ok(Ok(priority)) => {
      report(&format!(
        "priority resolver returned invalid priority {priority}"
      ));
      base
    }
    Ok(Err(error)) => {
      report(&error);
      base
    }
    Err(_) => {
      report("priority resolver panicked");
      base
    }
  }
}

/// Resolves job scheduling priority via the installed async resolver, falling
/// back to `base` on error, panic, or an out-of-range override.
pub async fn resolve_job_priority(ctx: &JobPriorityContext, base: i32) -> i32 {
  resolve_job_priority_with_resolver(ctx, base, RESOLVER.get(), None).await
}

/// `resolveJobPriority(ctx, base, onError)` from `lib/limits.ts`: reports a
/// resolver failure to `onError` and still returns `base`.
pub async fn resolve_job_priority_reporting(
  ctx: &JobPriorityContext,
  base: i32,
  on_error: &(dyn Fn(&str) + Send + Sync),
) -> i32 {
  resolve_job_priority_with_resolver(ctx, base, RESOLVER.get(), Some(on_error)).await
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Mutex;

  fn resolver(
    f: impl Fn(JobPriorityContext, i32) -> Result<i32, String> + Send + Sync + 'static,
  ) -> AsyncResolver {
    Arc::new(move |ctx, base| -> PriorityFuture {
      let result = f(ctx, base);
      Box::pin(async move { result })
    })
  }

  #[tokio::test]
  async fn two_owners_receive_distinct_overrides_for_the_same_base() {
    let resolver = resolver(|ctx, base| match ctx.team_id.as_str() {
      "owner-a" => Ok(4),
      "owner-b" => Ok(33),
      _ => Ok(base),
    });
    let owner_a = JobPriorityContext::new("owner-a");
    let owner_b = JobPriorityContext::new("owner-b");
    assert_eq!(
      resolve_job_priority_with_resolver(&owner_a, SCRAPE_JOB_PRIORITY, Some(&resolver), None)
        .await,
      4
    );
    assert_eq!(
      resolve_job_priority_with_resolver(&owner_b, SCRAPE_JOB_PRIORITY, Some(&resolver), None)
        .await,
      33
    );
  }

  #[tokio::test]
  async fn resolver_failure_and_invalid_priority_fall_back_and_report() {
    let resolver = resolver(|ctx, base| match ctx.team_id.as_str() {
      "failing" => Err("limits backend unavailable".to_string()),
      "invalid-low" => Ok(-1),
      "invalid-high" => Ok(MAX_JOB_PRIORITY + 1),
      "panicking" => panic!("resolver exploded"),
      _ => Ok(base),
    });
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let collect = {
      let errors = Arc::clone(&errors);
      move |message: &str| {
        errors
          .lock()
          .unwrap_or_else(|poison| poison.into_inner())
          .push(message.to_string());
      }
    };
    for (team, expected_base) in [
      ("failing", 10),
      ("invalid-low", 10),
      ("invalid-high", 10),
      ("panicking", 10),
    ] {
      let ctx = JobPriorityContext::new(team);
      assert_eq!(
        resolve_job_priority_with_resolver(&ctx, expected_base, Some(&resolver), Some(&collect))
          .await,
        expected_base
      );
    }
    let reported = errors
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .clone();
    assert_eq!(reported.len(), 4);
    assert!(reported[0].contains("limits backend unavailable"));
    assert!(reported[1].contains("invalid priority -1"));
    assert!(reported[2].contains("invalid priority"));
    assert!(reported[3].contains("panicked"));
  }

  #[tokio::test]
  async fn panic_while_polling_the_resolver_future_falls_back_to_base() {
    let resolver: AsyncResolver = Arc::new(|_, _| -> PriorityFuture {
      Box::pin(async {
        tokio::task::yield_now().await;
        panic!("resolver future exploded while polling");
      })
    });
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let collect = {
      let errors = Arc::clone(&errors);
      move |message: &str| {
        errors
          .lock()
          .unwrap_or_else(|poison| poison.into_inner())
          .push(message.to_string());
      }
    };
    let ctx = JobPriorityContext::new("team");
    assert_eq!(
      resolve_job_priority_with_resolver(&ctx, 20, Some(&resolver), Some(&collect)).await,
      20
    );
    let reported = errors
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .clone();
    assert_eq!(reported.len(), 1);
    assert!(reported[0].contains("panicked"));
  }

  #[tokio::test]
  async fn error_report_callback_failure_preserves_base_fallback() {
    let resolver = resolver(|_, _| Err("down".to_string()));
    let ctx = JobPriorityContext::new("team");
    let panicking_report = |_: &str| panic!("reporter broke");
    assert_eq!(
      resolve_job_priority_with_resolver(&ctx, 20, Some(&resolver), Some(&panicking_report)).await,
      20
    );
  }

  #[tokio::test]
  async fn context_fields_reach_the_resolver() {
    let resolver = resolver(|ctx, base| {
      Ok(
        if ctx.zero_data_retention && ctx.us_only && ctx.origin.as_deref() == Some("api") {
          base + 1
        } else {
          base
        },
      )
    });
    let ctx = JobPriorityContext::new("team")
      .with_zero_data_retention(true)
      .with_us_only(true)
      .with_crawl_id(Some("crawl-1".to_string()))
      .with_origin("api");
    assert_eq!(
      resolve_job_priority_with_resolver(&ctx, 20, Some(&resolver), None).await,
      21
    );
  }

  #[tokio::test]
  async fn resolves_to_the_base_priority_without_a_resolver() {
    let ctx = JobPriorityContext::new("self-host");
    assert_eq!(
      resolve_job_priority_with_resolver(&ctx, SCRAPE_JOB_PRIORITY, None, None).await,
      10
    );
    assert_eq!(
      resolve_job_priority_with_resolver(&ctx, CRAWL_JOB_PRIORITY, None, None).await,
      15
    );
    assert_eq!(
      resolve_job_priority_with_resolver(&ctx, BATCH_JOB_PRIORITY, None, None).await,
      20
    );
    assert_eq!(
      resolve_job_priority_with_resolver(&ctx, LARGE_BATCH_JOB_PRIORITY, None, None).await,
      21
    );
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
