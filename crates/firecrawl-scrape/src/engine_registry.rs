//! Runtime registry for contributed scrape engines and the per-attempt
//! context every engine receives, ported from the engine registry pieces of
//! `apps/api/src/scraper/scrapeURL/engines/index.ts` and
//! `apps/api/src/service/engines.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use firecrawl_types::ScrapeFailure;

use crate::EngineScrapeResult;
use crate::meta::{FeatureFlag, ScrapeMeta};
use crate::request_context::AttemptRequestContext;

pub type EngineFuture<'a> =
  Pin<Box<dyn Future<Output = Result<EngineScrapeResult, ScrapeFailure>> + Send + 'a>>;

/// The scrape handler of a contributed engine.
pub type EngineScrapeFn =
  Arc<dyn for<'a> Fn(&'a ScrapeMeta, &'a AttemptContext) -> EngineFuture<'a> + Send + Sync>;

/// Per-attempt request context handed to an engine. It carries the profile
/// and cache eligibility snapshot plus a slot the engine fills when it served
/// a cache hit (`cacheInfo.created_at`).
#[derive(Debug)]
pub struct AttemptContext {
  pub engine: String,
  pub attempt: usize,
  pub request: AttemptRequestContext,
  cache_hit: Mutex<Option<String>>,
}

impl AttemptContext {
  pub fn new(engine: impl Into<String>, attempt: usize, request: AttemptRequestContext) -> Self {
    Self {
      engine: engine.into(),
      attempt,
      request,
      cache_hit: Mutex::new(None),
    }
  }

  /// Records that a cache-backed engine served a cached result created at
  /// `created_at` (ISO timestamp).
  pub fn record_cache_hit(&self, created_at: impl Into<String>) {
    if let Ok(mut slot) = self.cache_hit.lock() {
      *slot = Some(created_at.into());
    }
  }

  pub fn cache_hit(&self) -> Option<String> {
    self.cache_hit.lock().ok().and_then(|slot| slot.clone())
  }

  pub fn profile(&self) -> Option<&str> {
    self.request.profile.as_deref()
  }

  pub fn cache_eligible(&self) -> bool {
    self.request.cache_eligible
  }
}

/// A contributed engine registered into the normal waterfall.
pub struct ContributedEngine {
  pub name: String,
  pub quality: i32,
  pub features: BTreeSet<FeatureFlag>,
  pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
  pub scrape: EngineScrapeFn,
  pub max_reasonable_time: Arc<dyn Fn(&ScrapeMeta) -> u64 + Send + Sync>,
  pub explicit_only: bool,
  pub cache: bool,
  pub file_only: bool,
  pub supports_profile: bool,
  pub prefetches_files: bool,
  pub allow_empty_content: bool,
  pub method: String,
}

impl std::fmt::Debug for ContributedEngine {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ContributedEngine")
      .field("name", &self.name)
      .field("quality", &self.quality)
      .field("features", &self.features)
      .field("explicit_only", &self.explicit_only)
      .field("cache", &self.cache)
      .field("file_only", &self.file_only)
      .field("supports_profile", &self.supports_profile)
      .field("allow_empty_content", &self.allow_empty_content)
      .field("method", &self.method)
      .finish()
  }
}

impl ContributedEngine {
  /// A contributed engine with upstream defaults: enabled, quality `quality`,
  /// no cache/profile/file traits, and a 30s max reasonable time.
  pub fn new(
    name: impl Into<String>,
    quality: i32,
    features: impl IntoIterator<Item = FeatureFlag>,
    scrape: EngineScrapeFn,
  ) -> Self {
    Self {
      name: name.into(),
      quality,
      features: features.into_iter().collect(),
      enabled: Arc::new(|| true),
      scrape,
      max_reasonable_time: Arc::new(|_| 30_000),
      explicit_only: false,
      cache: false,
      file_only: false,
      supports_profile: false,
      prefetches_files: false,
      allow_empty_content: false,
      method: "scrape".to_string(),
    }
  }

  pub fn enabled(mut self, enabled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
    self.enabled = Arc::new(enabled);
    self
  }

  pub fn max_reasonable_time(
    mut self,
    max_reasonable_time: impl Fn(&ScrapeMeta) -> u64 + Send + Sync + 'static,
  ) -> Self {
    self.max_reasonable_time = Arc::new(max_reasonable_time);
    self
  }

  pub fn explicit_only(mut self, explicit_only: bool) -> Self {
    self.explicit_only = explicit_only;
    self
  }

  pub fn cache(mut self, cache: bool) -> Self {
    self.cache = cache;
    self
  }

  pub fn file_only(mut self, file_only: bool) -> Self {
    self.file_only = file_only;
    self
  }

  pub fn supports_profile(mut self, supports_profile: bool) -> Self {
    self.supports_profile = supports_profile;
    self
  }

  pub fn prefetches_files(mut self, prefetches_files: bool) -> Self {
    self.prefetches_files = prefetches_files;
    self
  }

  pub fn allow_empty_content(mut self, allow_empty_content: bool) -> Self {
    self.allow_empty_content = allow_empty_content;
    self
  }

  pub fn method(mut self, method: impl Into<String>) -> Self {
    self.method = method.into();
    self
  }
}

/// A request-scoped engine registry snapshot: contributed engines plus any
/// feature-priority overrides. A service installs one for the duration of a
/// core scrape so the scrape pipeline selects and invokes the engines that
/// service registered instead of the process-wide fallback registry.
#[derive(Debug, Clone, Default)]
pub struct EngineScope {
  pub engines: Vec<Arc<ContributedEngine>>,
  pub feature_priorities: BTreeMap<String, u32>,
}

impl EngineScope {
  /// Every scoped engine in registration order.
  pub fn registered(&self) -> Vec<Arc<ContributedEngine>> {
    self.engines.clone()
  }

  /// Looks up a scoped engine by name.
  pub fn get(&self, name: &str) -> Option<Arc<ContributedEngine>> {
    self
      .engines
      .iter()
      .find(|engine| engine.name == name)
      .cloned()
  }

  /// Priority for `flag`, falling back to the built-in static weight.
  pub fn feature_priority(&self, flag: FeatureFlag) -> u32 {
    self
      .feature_priorities
      .get(flag.as_str())
      .copied()
      .unwrap_or_else(|| flag.priority())
  }
}

tokio::task_local! {
  static SCOPE: Arc<EngineScope>;
}

/// Runs `future` with `scope` as the active engine registry snapshot.
pub async fn scope<F: Future>(scope: EngineScope, future: F) -> F::Output {
  SCOPE.scope(Arc::new(scope), future).await
}

/// The active request-scoped engine snapshot, if any.
pub fn current_scope() -> Option<Arc<EngineScope>> {
  SCOPE.try_with(Arc::clone).ok()
}

/// The feature priority in effect for the current task: the scoped service
/// override when one is active, otherwise the built-in weight.
pub fn feature_priority(flag: FeatureFlag) -> u32 {
  current_scope()
    .map(|scope| scope.feature_priority(flag))
    .unwrap_or_else(|| flag.priority())
}

static REGISTRY: OnceLock<RwLock<Vec<Arc<ContributedEngine>>>> = OnceLock::new();

fn registry() -> &'static RwLock<Vec<Arc<ContributedEngine>>> {
  REGISTRY.get_or_init(|| RwLock::new(Vec::new()))
}

/// Registers a contributed engine. Registering a name again replaces the
/// previous registration (last-wins, matching the service registry).
pub fn register(engine: ContributedEngine) -> Arc<ContributedEngine> {
  let engine = Arc::new(engine);
  let mut guard = match registry().write() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  };
  guard.retain(|existing| existing.name != engine.name);
  guard.push(Arc::clone(&engine));
  engine
}

/// Removes every contributed engine. Intended for embedders and tests that
/// install their own registry.
pub fn clear() {
  let mut guard = match registry().write() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  };
  guard.clear();
}

/// Removes one contributed engine by name.
pub fn unregister(name: &str) -> bool {
  let mut guard = match registry().write() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  };
  let before = guard.len();
  guard.retain(|engine| engine.name != name);
  guard.len() != before
}

/// A snapshot of every contributed engine in registration order. When a
/// request-scoped service snapshot is active, that snapshot wins.
pub fn registered() -> Vec<Arc<ContributedEngine>> {
  if let Some(scope) = current_scope() {
    return scope.registered();
  }
  match registry().read() {
    Ok(guard) => guard.clone(),
    Err(poisoned) => poisoned.into_inner().clone(),
  }
}

/// Looks up a contributed engine by name (including overrides of built-in
/// engine names). When a request-scoped service snapshot is active, that
/// snapshot wins.
pub fn get(name: &str) -> Option<Arc<ContributedEngine>> {
  if let Some(scope) = current_scope() {
    return scope.get(name);
  }
  match registry().read() {
    Ok(guard) => guard.iter().find(|engine| engine.name == name).cloned(),
    Err(poisoned) => poisoned
      .into_inner()
      .iter()
      .find(|engine| engine.name == name)
      .cloned(),
  }
}
