//! In-process extensions for trusted embedders. No callbacks are supplied by HTTP clients.
use crate::meta::ScrapeMeta;
use firecrawl_types::{Document, ScrapeFailure};
use futures::FutureExt;
use std::{future::Future, panic::AssertUnwindSafe, pin::Pin, sync::OnceLock, time::Duration};

pub type HookFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
const HOOK_BUDGET: Duration = Duration::from_millis(250);

pub trait ScrapeHooks: Send + Sync {
  /// Called with fetched HTML before DOM cleanup. Return None to leave it untouched.
  fn before_clean(&self, _meta: &ScrapeMeta, _raw: &str) -> Option<String> {
    None
  }
  /// Called after the entire pipeline, including uploads, retries and timeouts.
  fn finished(&self, _meta: &ScrapeMeta, _result: Result<&Document, &ScrapeFailure>) {}

  /// Async form of the transform. Dropped if it exceeds the hook budget.
  fn before_clean_async<'a>(
    &'a self,
    meta: &'a ScrapeMeta,
    raw: &'a str,
  ) -> HookFuture<'a, Option<String>> {
    Box::pin(async move { self.before_clean(meta, raw) })
  }

  /// Async form of the completion observer. Use cooperative async work.
  fn finished_async<'a>(
    &'a self,
    meta: &'a ScrapeMeta,
    result: Result<&'a Document, &'a ScrapeFailure>,
  ) -> HookFuture<'a, ()> {
    Box::pin(async move { self.finished(meta, result) })
  }
}

static HOOKS: OnceLock<Box<dyn ScrapeHooks>> = OnceLock::new();
pub fn install(hooks: Box<dyn ScrapeHooks>) -> Result<(), Box<dyn ScrapeHooks>> {
  HOOKS.set(hooks)
}
pub(crate) fn get() -> Option<&'static dyn ScrapeHooks> {
  HOOKS.get().map(Box::as_ref)
}

/// Optional observers must not turn a successful scrape into an error.
pub(crate) async fn notify(
  hooks: &dyn ScrapeHooks,
  meta: &ScrapeMeta,
  result: &Result<Document, ScrapeFailure>,
) {
  let observer = async { hooks.finished_async(meta, result.as_ref()).await };
  if !matches!(
    tokio::time::timeout(HOOK_BUDGET, AssertUnwindSafe(observer).catch_unwind()).await,
    Ok(Ok(()))
  ) {
    tracing::warn!("scrape completion observer failed or timed out");
  }
}

pub(crate) async fn before_clean(
  hooks: &dyn ScrapeHooks,
  meta: &ScrapeMeta,
  raw: &str,
) -> Option<String> {
  let transform = async { hooks.before_clean_async(meta, raw).await };
  match tokio::time::timeout(HOOK_BUDGET, AssertUnwindSafe(transform).catch_unwind()).await {
    Ok(Ok(html)) => html,
    _ => {
      tracing::warn!("scrape pre-clean hook failed or timed out");
      None
    }
  }
}
