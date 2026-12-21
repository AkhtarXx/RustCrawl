//! In-process extensions for trusted embedders. No callbacks are supplied by HTTP clients.
use crate::meta::ScrapeMeta;
use firecrawl_types::{Document, ScrapeFailure};
use std::sync::OnceLock;

pub trait ScrapeHooks: Send + Sync {
  /// Called with fetched HTML before DOM cleanup. Return None to leave it untouched.
  fn before_clean(&self, _meta: &ScrapeMeta, _raw: &str) -> Option<String> {
    None
  }
  /// Called after the entire pipeline, including uploads, retries and timeouts.
  fn finished(&self, _meta: &ScrapeMeta, _result: Result<&Document, &ScrapeFailure>) {}
}

static HOOKS: OnceLock<Box<dyn ScrapeHooks>> = OnceLock::new();
pub fn install(hooks: Box<dyn ScrapeHooks>) -> Result<(), Box<dyn ScrapeHooks>> {
  HOOKS.set(hooks)
}
pub(crate) fn get() -> Option<&'static dyn ScrapeHooks> {
  HOOKS.get().map(Box::as_ref)
}

/// Optional observers must not turn a successful scrape into an error.
pub(crate) fn notify(
  hooks: &dyn ScrapeHooks,
  meta: &ScrapeMeta,
  result: &Result<Document, ScrapeFailure>,
) {
  if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    hooks.finished(meta, result.as_ref())
  }))
  .is_err()
  {
    tracing::warn!("scrape completion observer failed");
  }
}

pub(crate) fn before_clean(
  hooks: &dyn ScrapeHooks,
  meta: &ScrapeMeta,
  raw: &str,
) -> Option<String> {
  std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    hooks.before_clean(meta, raw)
  }))
  .ok()
  .flatten()
}
