//! In-process extensions for trusted embedders. No callbacks are supplied by
//! HTTP clients. Ported from `apps/api/src/scraper/scrapeURL/hooks.ts` and the
//! lifecycle hook points of `service/hooks.ts`.
//!
//! Hooks receive the scrape's [`ScrapeMeta`] (including its shared
//! [`ScrapeState`]) and may transform the pipeline at each lifecycle point or
//! observe the finished result. Completion observers are bounded and must not
//! turn a successful scrape into an error.

use crate::EngineScrapeResult;
use crate::meta::ScrapeMeta;
use firecrawl_types::options::ScrapeOptions;
use firecrawl_types::{Document, ScrapeFailure};
use futures::FutureExt;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use crate::meta::FeatureFlag;

pub type HookFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
const HOOK_BUDGET: Duration = Duration::from_millis(250);

static NEXT_STATE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Shared per-request state visible to every hook invocation and the finished
/// event. Mirrors the plain `ScrapeState` object of the original.
#[derive(Debug, Clone)]
pub struct ScrapeState {
  id: u64,
  inner: Arc<Mutex<serde_json::Map<String, serde_json::Value>>>,
}

impl Default for ScrapeState {
  fn default() -> Self {
    Self {
      id: NEXT_STATE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
      inner: Arc::new(Mutex::new(serde_json::Map::new())),
    }
  }
}

impl ScrapeState {
  pub fn new() -> Self {
    Self::default()
  }

  /// Stable identity of this request state, shared by every clone.
  pub fn id(&self) -> u64 {
    self.id
  }

  pub fn get(&self, key: &str) -> Option<serde_json::Value> {
    self
      .inner
      .lock()
      .ok()
      .and_then(|state| state.get(key).cloned())
  }

  pub fn set(&self, key: impl Into<String>, value: impl Into<serde_json::Value>) {
    if let Ok(mut state) = self.inner.lock() {
      state.insert(key.into(), value.into());
    }
  }

  /// Appends `label` to the array stored at `key` (creating it when absent).
  pub fn push(&self, key: &str, label: impl Into<serde_json::Value>) {
    if let Ok(mut state) = self.inner.lock() {
      let entry = state
        .entry(key.to_string())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
      if let Some(items) = entry.as_array_mut() {
        items.push(label.into());
      }
    }
  }

  pub fn snapshot(&self) -> BTreeMap<String, serde_json::Value> {
    self
      .inner
      .lock()
      .map(|state| state.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
      .unwrap_or_default()
  }

  pub fn is_empty(&self) -> bool {
    self
      .inner
      .lock()
      .map(|state| state.is_empty())
      .unwrap_or(true)
  }
}

/// `scrape.start` plan: options and derived features a hook may adjust before
/// the robots check and engine waterfall.
#[derive(Debug, Clone)]
pub struct ScrapeStartPlan {
  pub url: Option<String>,
  pub unnormalized_source_url: Option<String>,
  pub options: ScrapeOptions,
  pub features: BTreeSet<FeatureFlag>,
  pub needs_markdown: bool,
  pub check_robots: Option<bool>,
}

/// Plan of `scrape.engines.select` / `scrape.engine.fallback`: candidate
/// engine names in waterfall order plus warning suppression.
#[derive(Debug, Clone, Default)]
pub struct EngineSelectPlan {
  pub candidates: Vec<String>,
  pub suppress_unsupported_warnings: bool,
  pub continue_waterfall: bool,
}

/// Context passed to `scrape.engine.fallback`.
#[derive(Debug, Clone)]
pub struct EngineFallbackInfo {
  pub failed: String,
  pub error: ScrapeFailure,
}

/// `scrape.html.clean` plan: raw HTML and cleaning options; a hook may return
/// pre-cleaned `html` directly or adjust the options.
#[derive(Debug, Clone)]
pub struct HtmlCleanPlan {
  pub url: String,
  pub raw_html: String,
  pub include_tags: Vec<String>,
  pub exclude_tags: Vec<String>,
  pub only_main_content: bool,
  pub html: Option<String>,
}

/// The event delivered to `scrape.finished` observers.
#[derive(Debug, Clone)]
pub struct ScrapeFinishedEvent {
  pub job_id: String,
  pub kind: String,
  pub url: String,
  pub options: ScrapeOptions,
  pub state: BTreeMap<String, serde_json::Value>,
  pub result: Result<Document, ScrapeFailure>,
  pub charged: Option<f64>,
  pub time_taken_ms: u64,
}

impl ScrapeFinishedEvent {
  pub fn document(&self) -> Option<&Document> {
    self.result.as_ref().ok()
  }

  pub fn error(&self) -> Option<&ScrapeFailure> {
    self.result.as_ref().err()
  }
}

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

  /// `scrape.start`: transform the start plan; returning an error aborts the
  /// scrape before robots or engine selection.
  fn scrape_start<'a>(
    &'a self,
    plan: ScrapeStartPlan,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<ScrapeStartPlan, ScrapeFailure>> {
    Box::pin(async move { Ok(plan) })
  }

  /// `scrape.engines.select`: transform the candidate engine list.
  fn scrape_engines_select<'a>(
    &'a self,
    plan: EngineSelectPlan,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineSelectPlan, ScrapeFailure>> {
    Box::pin(async move { Ok(plan) })
  }

  /// `scrape.engine.fallback`: transform remaining candidates after an engine
  /// failure; `continue_waterfall` lets a loop-ending error fall through.
  fn scrape_engine_fallback<'a>(
    &'a self,
    plan: EngineSelectPlan,
    _info: EngineFallbackInfo,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineSelectPlan, ScrapeFailure>> {
    Box::pin(async move { Ok(plan) })
  }

  /// `scrape.fetched`: transform the winning engine result before document
  /// assembly and transformers.
  fn scrape_fetched<'a>(
    &'a self,
    result: EngineScrapeResult,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineScrapeResult, ScrapeFailure>> {
    Box::pin(async move { Ok(result) })
  }

  /// `scrape.html.clean`: pre-clean hook. The default bridges the legacy
  /// `before_clean` callback.
  fn scrape_html_clean<'a>(
    &'a self,
    mut plan: HtmlCleanPlan,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<HtmlCleanPlan, ScrapeFailure>> {
    Box::pin(async move {
      if plan.html.is_none() {
        plan.html = self.before_clean_async(meta, &plan.raw_html).await;
      }
      Ok(plan)
    })
  }

  /// `scrape.document.markdown`: transform the document after clean-content
  /// and before the prompt-injection guard.
  fn scrape_document_markdown<'a>(
    &'a self,
    document: Document,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move { Ok(document) })
  }

  /// `scrape.document.derived`: transform after links/images/metadata
  /// derivation and before LLM-backed secondary steps.
  fn scrape_document_derived<'a>(
    &'a self,
    document: Document,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move { Ok(document) })
  }

  /// `scrape.document.extracted`: transform after secondary extraction steps.
  fn scrape_document_extracted<'a>(
    &'a self,
    document: Document,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move { Ok(document) })
  }

  /// `scrape.document.final`: final privacy/safety transform. Always runs for
  /// completed documents, including partial results.
  fn scrape_document_final<'a>(
    &'a self,
    document: Document,
    _meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move { Ok(document) })
  }

  /// `scrape.finished`: observe the completed event. The default bridges the
  /// legacy `finished_async` callback.
  fn scrape_finished_async<'a>(
    &'a self,
    meta: &'a ScrapeMeta,
    event: &'a ScrapeFinishedEvent,
  ) -> HookFuture<'a, ()> {
    Box::pin(async move {
      self.finished_async(meta, event.result.as_ref()).await;
    })
  }
}

static HOOKS: OnceLock<RwLock<Option<Arc<dyn ScrapeHooks>>>> = OnceLock::new();

fn hooks_slot() -> &'static RwLock<Option<Arc<dyn ScrapeHooks>>> {
  HOOKS.get_or_init(|| RwLock::new(None))
}

tokio::task_local! {
  static SCOPED_HOOKS: Arc<dyn ScrapeHooks>;
}

/// Runs `future` with `hooks` as the active scrape hook implementation,
/// overriding the process-wide registry for that task. Concurrent requests
/// with different services stay isolated.
pub async fn scope_hooks<F: Future>(hooks: Arc<dyn ScrapeHooks>, future: F) -> F::Output {
  SCOPED_HOOKS.scope(hooks, future).await
}

/// Installs the process-wide hook implementation if none is installed yet.
///
/// Returns `Err(hooks)` when a hook set is already installed, matching the
/// original one-shot `OnceLock` contract. Use [`replace`] (or [`clear`]
/// followed by [`install`]) for explicit reconfiguration.
pub fn install(hooks: Box<dyn ScrapeHooks>) -> Result<(), Box<dyn ScrapeHooks>> {
  let mut slot = match hooks_slot().write() {
    Ok(slot) => slot,
    Err(poisoned) => poisoned.into_inner(),
  };
  if slot.is_some() {
    return Err(hooks);
  }
  *slot = Some(Arc::from(hooks));
  Ok(())
}

/// Replaces the process-wide hook implementation.
pub fn replace(hooks: Arc<dyn ScrapeHooks>) {
  match hooks_slot().write() {
    Ok(mut slot) => *slot = Some(hooks),
    Err(poisoned) => *poisoned.into_inner() = Some(hooks),
  }
}

/// Removes the process-wide hook implementation.
pub fn clear() {
  match hooks_slot().write() {
    Ok(mut slot) => *slot = None,
    Err(poisoned) => *poisoned.into_inner() = None,
  }
}

pub(crate) fn get() -> Option<Arc<dyn ScrapeHooks>> {
  if let Ok(hooks) = SCOPED_HOOKS.try_with(Arc::clone) {
    return Some(hooks);
  }
  match hooks_slot().read() {
    Ok(slot) => slot.clone(),
    Err(poisoned) => poisoned.into_inner().clone(),
  }
}

async fn bounded<T>(
  label: &str,
  future: HookFuture<'_, Result<T, ScrapeFailure>>,
) -> Result<T, ScrapeFailure> {
  match tokio::time::timeout(HOOK_BUDGET, AssertUnwindSafe(future).catch_unwind()).await {
    Ok(Ok(Ok(value))) => Ok(value),
    Ok(Ok(Err(failure))) => Err(failure),
    Ok(Err(_panic)) => {
      tracing::warn!(hook = label, "scrape hook panicked");
      Err(ScrapeFailure::Unknown {
        inner: format!("scrape hook {label} panicked"),
      })
    }
    Err(_) => {
      tracing::warn!(hook = label, "scrape hook timed out");
      Err(ScrapeFailure::Unknown {
        inner: format!("scrape hook {label} timed out"),
      })
    }
  }
}

pub(crate) async fn call_start(
  hooks: &dyn ScrapeHooks,
  plan: ScrapeStartPlan,
  meta: &ScrapeMeta,
) -> Result<ScrapeStartPlan, ScrapeFailure> {
  bounded("scrape.start", hooks.scrape_start(plan, meta)).await
}

pub(crate) async fn call_engines_select(
  hooks: &dyn ScrapeHooks,
  plan: EngineSelectPlan,
  meta: &ScrapeMeta,
) -> Result<EngineSelectPlan, ScrapeFailure> {
  bounded(
    "scrape.engines.select",
    hooks.scrape_engines_select(plan, meta),
  )
  .await
}

pub(crate) async fn call_engine_fallback(
  hooks: &dyn ScrapeHooks,
  plan: EngineSelectPlan,
  info: EngineFallbackInfo,
  meta: &ScrapeMeta,
) -> Result<EngineSelectPlan, ScrapeFailure> {
  bounded(
    "scrape.engine.fallback",
    hooks.scrape_engine_fallback(plan, info, meta),
  )
  .await
}

pub(crate) async fn call_fetched(
  hooks: &dyn ScrapeHooks,
  result: EngineScrapeResult,
  meta: &ScrapeMeta,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  bounded("scrape.fetched", hooks.scrape_fetched(result, meta)).await
}

pub(crate) async fn call_html_clean(
  hooks: &dyn ScrapeHooks,
  plan: HtmlCleanPlan,
  meta: &ScrapeMeta,
) -> Result<HtmlCleanPlan, ScrapeFailure> {
  let original = plan.clone();
  match tokio::time::timeout(
    HOOK_BUDGET,
    AssertUnwindSafe(hooks.scrape_html_clean(plan, meta)).catch_unwind(),
  )
  .await
  {
    Ok(Ok(Ok(updated))) => Ok(updated),
    Ok(Ok(Err(failure))) => Err(failure),
    Ok(Err(_panic)) => {
      tracing::warn!(
        hook = "scrape.html.clean",
        "scrape hook panicked; using original plan"
      );
      Ok(original)
    }
    Err(_) => {
      tracing::warn!(
        hook = "scrape.html.clean",
        "scrape hook timed out; using original plan"
      );
      Ok(original)
    }
  }
}

pub(crate) async fn call_document_markdown(
  hooks: &dyn ScrapeHooks,
  document: Document,
  meta: &ScrapeMeta,
) -> Result<Document, ScrapeFailure> {
  bounded(
    "scrape.document.markdown",
    hooks.scrape_document_markdown(document, meta),
  )
  .await
}

pub(crate) async fn call_document_derived(
  hooks: &dyn ScrapeHooks,
  document: Document,
  meta: &ScrapeMeta,
) -> Result<Document, ScrapeFailure> {
  bounded(
    "scrape.document.derived",
    hooks.scrape_document_derived(document, meta),
  )
  .await
}

pub(crate) async fn call_document_extracted(
  hooks: &dyn ScrapeHooks,
  document: Document,
  meta: &ScrapeMeta,
) -> Result<Document, ScrapeFailure> {
  bounded(
    "scrape.document.extracted",
    hooks.scrape_document_extracted(document, meta),
  )
  .await
}

pub(crate) async fn call_document_final(
  hooks: &dyn ScrapeHooks,
  document: Document,
  meta: &ScrapeMeta,
) -> Result<Document, ScrapeFailure> {
  bounded(
    "scrape.document.final",
    hooks.scrape_document_final(document, meta),
  )
  .await
}

/// Optional observers must not turn a successful scrape into an error.
pub(crate) async fn notify(
  hooks: &dyn ScrapeHooks,
  meta: &ScrapeMeta,
  result: &Result<Document, ScrapeFailure>,
) {
  let event = ScrapeFinishedEvent {
    job_id: meta.id.clone(),
    kind: if meta.internal.is_parse {
      "parse".to_string()
    } else {
      "scrape".to_string()
    },
    url: meta.url.clone(),
    options: meta.options.clone(),
    state: meta.state.snapshot(),
    result: result.clone(),
    charged: None,
    time_taken_ms: meta.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
  };
  let observer = async { hooks.scrape_finished_async(meta, &event).await };
  if !matches!(
    tokio::time::timeout(HOOK_BUDGET, AssertUnwindSafe(observer).catch_unwind()).await,
    Ok(Ok(()))
  ) {
    tracing::warn!("scrape completion observer failed or timed out");
  }
}

/// Legacy pre-clean helper kept for callers that only need raw HTML in/out.
#[allow(dead_code)]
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

#[cfg(test)]
mod tests {
  use super::*;

  struct NoopHooks;
  impl ScrapeHooks for NoopHooks {}

  #[test]
  fn install_is_one_shot_and_replace_clear_reconfigure() {
    clear();
    assert!(install(Box::new(NoopHooks)).is_ok());
    // A second install fails and keeps the first hook set installed.
    assert!(install(Box::new(NoopHooks)).is_err());
    assert!(get().is_some());

    // `replace` swaps the installed set without erroring.
    replace(Arc::new(NoopHooks));
    assert!(get().is_some());

    // `clear` removes it, after which `install` succeeds again.
    clear();
    assert!(get().is_none());
    assert!(install(Box::new(NoopHooks)).is_ok());
    clear();
  }
}
