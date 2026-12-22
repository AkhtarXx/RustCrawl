//! Scrape engine and engine-feature registries, ported from
//! `apps/api/src/service/engines.ts` and the static metadata of
//! `apps/api/src/scraper/scrapeURL/engines/metadata.ts`.
//!
//! An extension registers engines and feature priorities. A later
//! registration of the same engine name replaces the earlier one while
//! keeping its registration slot; feature definitions are replaced in place.
//! `enabled()` is evaluated at call time so a deployment can flip a
//! contributed engine on or off without rebuilding the service. Built-in
//! engines keep their upstream capability metadata and their `enabled()`
//! predicates read the current deployment configuration; their `scrape`
//! callback runs the built-in engine through the real `firecrawl-scrape`
//! pipeline pinned to that engine.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use firecrawl_scrape::EngineScrapeResult;
use firecrawl_scrape::internal::InternalOptions;
use firecrawl_scrape::meta::Engine as BuiltInEngine;
use firecrawl_types::{Config, ScrapeOptions};

/// Boxed future returned by an engine's scrape callback.
pub type EngineFuture =
  Pin<Box<dyn Future<Output = Result<EngineScrapeResult, EngineError>> + Send + 'static>>;

pub type EngineScrapeFn = Arc<dyn Fn(EngineRequest) -> EngineFuture + Send + Sync>;
pub type EngineEnabledFn = Arc<dyn Fn() -> bool + Send + Sync>;
pub type EngineMaxTimeFn = Arc<dyn Fn(&EngineRequest) -> u64 + Send + Sync>;

/// Input handed to an engine's scrape callback.
#[derive(Debug, Clone)]
pub struct EngineRequest {
  pub id: String,
  pub url: String,
  pub options: ScrapeOptions,
  pub config: Config,
}

impl EngineRequest {
  pub fn new(id: impl Into<String>, url: impl Into<String>, config: Config) -> Self {
    Self {
      id: id.into(),
      url: url.into(),
      options: ScrapeOptions::default(),
      config,
    }
  }

  pub fn with_options(mut self, options: ScrapeOptions) -> Self {
    self.options = options;
    self
  }
}

/// Why an engine could not scrape or could not be registered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
  #[error("{0}")]
  Failed(String),
  #[error("Engine name must be a non-empty string")]
  InvalidName,
  #[error("Engine \"{name}\" quality must be a finite number")]
  InvalidQuality { name: String },
  #[error("Engine feature \"{name}\" priority must be a non-negative finite number")]
  InvalidFeaturePriority { name: String },
}

impl From<String> for EngineError {
  fn from(message: String) -> Self {
    Self::Failed(message)
  }
}

impl From<&str> for EngineError {
  fn from(message: &str) -> Self {
    Self::Failed(message.to_string())
  }
}

/// A scrape engine registered on the service.
#[derive(Clone)]
pub struct Engine {
  pub name: String,
  /// Relative preference among engines with the same feature support score.
  pub quality: i32,
  /// Features this engine supports. Absent or false means unsupported.
  pub features: BTreeMap<String, bool>,
  /// Whether this engine is active in the current deployment, evaluated at
  /// call time.
  pub enabled: EngineEnabledFn,
  /// Runs the engine for one scrape request.
  pub scrape: EngineScrapeFn,
  /// Upper bound in milliseconds before waterfalling to the next engine.
  pub max_reasonable_time: Option<EngineMaxTimeFn>,
  /// Omitted from automatic fallback selection; only run when chosen.
  pub explicit_only: bool,
  /// Serves cached scrape results.
  pub cache: bool,
  /// Parses binary files only rather than fetching general HTML pages.
  pub file_only: bool,
  /// Supports authenticated browser profiles.
  pub supports_profile: bool,
  /// Can prefetch binary files via a browser handoff.
  pub prefetches_files: bool,
  /// Accepts a 2xx/304 response with empty text as a complete document.
  pub allow_empty_content: bool,
}

impl fmt::Debug for Engine {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Engine")
      .field("name", &self.name)
      .field("quality", &self.quality)
      .field("features", &self.features)
      .field("explicit_only", &self.explicit_only)
      .field("cache", &self.cache)
      .field("file_only", &self.file_only)
      .field("supports_profile", &self.supports_profile)
      .field("prefetches_files", &self.prefetches_files)
      .field("allow_empty_content", &self.allow_empty_content)
      .finish()
  }
}

impl Engine {
  pub fn new<F, Fut>(
    name: impl Into<String>,
    quality: i32,
    enabled: impl Fn() -> bool + Send + Sync + 'static,
    scrape: F,
  ) -> Self
  where
    F: Fn(EngineRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<EngineScrapeResult, EngineError>> + Send + 'static,
  {
    Self {
      name: name.into(),
      quality,
      features: BTreeMap::new(),
      enabled: Arc::new(enabled),
      scrape: Arc::new(move |request| Box::pin(scrape(request))),
      max_reasonable_time: None,
      explicit_only: false,
      cache: false,
      file_only: false,
      supports_profile: false,
      prefetches_files: false,
      allow_empty_content: false,
    }
  }

  pub fn features(mut self, features: impl IntoIterator<Item = (&'static str, bool)>) -> Self {
    self.features = features
      .into_iter()
      .map(|(name, supported)| (name.to_string(), supported))
      .collect();
    self
  }

  pub fn feature(mut self, name: &str, supported: bool) -> Self {
    self.features.insert(name.to_string(), supported);
    self
  }

  pub fn max_reasonable_time(mut self, millis: u64) -> Self {
    self.max_reasonable_time = Some(Arc::new(move |_| millis));
    self
  }

  pub fn explicit_only(mut self) -> Self {
    self.explicit_only = true;
    self
  }

  pub fn cache(mut self) -> Self {
    self.cache = true;
    self
  }

  pub fn file_only(mut self) -> Self {
    self.file_only = true;
    self
  }

  pub fn supports_profile(mut self) -> Self {
    self.supports_profile = true;
    self
  }

  pub fn prefetches_files(mut self) -> Self {
    self.prefetches_files = true;
    self
  }

  pub fn allow_empty_content(mut self) -> Self {
    self.allow_empty_content = true;
    self
  }

  /// Whether the engine declares support for `feature`.
  pub fn supports(&self, feature: &str) -> bool {
    self.features.get(feature).copied().unwrap_or(false)
  }
}

/// Scoring weight for an engine feature flag during engine selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineFeature {
  pub priority: u32,
}

/// Description of a registered engine feature in `ServiceDescription`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedEngineFeature {
  pub owner: String,
  pub priority: u32,
}

/// One extension's engine contributions.
#[derive(Clone, Default)]
pub struct EngineSource {
  pub owner: String,
  pub engines: Vec<Engine>,
  pub engine_features: BTreeMap<String, EngineFeature>,
}

impl fmt::Debug for EngineSource {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("EngineSource")
      .field("owner", &self.owner)
      .field(
        "engines",
        &self.engines.iter().map(|e| &e.name).collect::<Vec<_>>(),
      )
      .field("engine_features", &self.engine_features)
      .finish()
  }
}

#[derive(Clone)]
struct RegisteredEngine {
  owner: String,
  engine: Engine,
}

/// The scrape engines and feature priorities registered on a service.
#[derive(Clone)]
pub struct EngineRegistry {
  /// Registration slots, in order; replacement keeps the slot.
  order: Arc<Vec<String>>,
  engines: Arc<BTreeMap<String, RegisteredEngine>>,
  features: Arc<BTreeMap<String, (String, EngineFeature)>>,
  described_engines: Arc<BTreeMap<String, String>>,
  described_features: Arc<BTreeMap<String, DescribedEngineFeature>>,
}

impl fmt::Debug for EngineRegistry {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("EngineRegistry")
      .field(
        "engines",
        &self.all().iter().map(|e| &e.name).collect::<Vec<_>>(),
      )
      .field("features", &self.features())
      .finish()
  }
}

impl EngineRegistry {
  /// Builds the registry from extension sources in registration order. A
  /// later registration of the same engine or feature name replaces an
  /// earlier one.
  pub fn build(sources: Vec<EngineSource>) -> Result<Self, EngineError> {
    let mut order: Vec<String> = Vec::new();
    let mut engines: BTreeMap<String, RegisteredEngine> = BTreeMap::new();
    let mut features: BTreeMap<String, (String, EngineFeature)> = BTreeMap::new();

    for source in sources {
      for engine in source.engines {
        if engine.name.trim().is_empty() {
          return Err(EngineError::InvalidName);
        }
        if !order.contains(&engine.name) {
          order.push(engine.name.clone());
        }
        engines.insert(
          engine.name.clone(),
          RegisteredEngine {
            owner: source.owner.clone(),
            engine,
          },
        );
      }
      for (name, feature) in source.engine_features {
        if name.trim().is_empty() {
          return Err(EngineError::InvalidFeaturePriority { name });
        }
        features.insert(name, (source.owner.clone(), feature));
      }
    }

    let described_engines = engines
      .iter()
      .map(|(name, entry)| (name.clone(), entry.owner.clone()))
      .collect();
    let described_features = features
      .iter()
      .map(|(name, (owner, feature))| {
        (
          name.clone(),
          DescribedEngineFeature {
            owner: owner.clone(),
            priority: feature.priority,
          },
        )
      })
      .collect();

    Ok(Self {
      order: Arc::new(order),
      engines: Arc::new(engines),
      features: Arc::new(features),
      described_engines: Arc::new(described_engines),
      described_features: Arc::new(described_features),
    })
  }

  /// Every registered engine in registration order, without calling
  /// `enabled()`.
  pub fn all(&self) -> Vec<Engine> {
    self
      .order
      .iter()
      .filter_map(|name| self.engines.get(name).map(|entry| entry.engine.clone()))
      .collect()
  }

  /// Engines whose `enabled()` returns true at call time, in registration
  /// order.
  pub fn enabled(&self) -> Vec<Engine> {
    self
      .all()
      .into_iter()
      .filter(|engine| (engine.enabled)())
      .collect()
  }

  /// The registered engine for `name`, whether currently enabled or not.
  pub fn get(&self, name: &str) -> Option<Engine> {
    self.engines.get(name).map(|entry| entry.engine.clone())
  }

  /// The registered definition for `name`.
  pub fn feature(&self, name: &str) -> Option<EngineFeature> {
    self.features.get(name).map(|(_, feature)| *feature)
  }

  /// Every registered feature definition, keyed by feature name.
  pub fn features(&self) -> BTreeMap<String, EngineFeature> {
    self
      .features
      .iter()
      .map(|(name, (_, feature))| (name.clone(), *feature))
      .collect()
  }

  pub fn describe_engines(&self) -> BTreeMap<String, String> {
    (*self.described_engines).clone()
  }

  pub fn describe_features(&self) -> BTreeMap<String, DescribedEngineFeature> {
    (*self.described_features).clone()
  }

  /// Invokes the registered engine's scrape callback. Returns an error when
  /// the engine is not registered or is currently disabled.
  pub async fn scrape(
    &self,
    name: &str,
    request: EngineRequest,
  ) -> Result<EngineScrapeResult, EngineError> {
    let engine = self
      .get(name)
      .ok_or_else(|| EngineError::Failed(format!("Built-in engine \"{name}\" is not defined")))?;
    if !(engine.enabled)() {
      return Err(EngineError::Failed(format!(
        "Engine \"{name}\" is not enabled"
      )));
    }
    (engine.scrape)(request).await
  }
}

/// Static feature priorities of the built-in engines, ported from
/// `coreEngineFeatures` in `engines/metadata.ts`.
pub fn core_engine_features() -> BTreeMap<String, EngineFeature> {
  [
    ("actions", 20),
    ("waitFor", 1),
    ("waitForSelector", 10),
    ("screenshot", 10),
    ("screenshot@fullScreen", 10),
    ("pdf", 100),
    ("document", 100),
    ("image", 100),
    ("atsv", 90),
    ("useFastMode", 90),
    ("location", 10),
    ("mobile", 10),
    ("viewport", 10),
    ("colorScheme", 10),
    ("dismissOverlays", 10),
    ("includeFrames", 10),
    ("skipTlsVerification", 10),
    ("stealthProxy", 20),
    ("disableAdblock", 10),
    ("network", 25),
  ]
  .into_iter()
  .map(|(name, priority)| (name.to_string(), EngineFeature { priority }))
  .collect()
}

fn config_enabled(
  check: impl Fn(&Config) -> bool + Send + Sync + 'static,
) -> impl Fn() -> bool + Send + Sync + 'static {
  move || check(&Config::from_env())
}

fn builtin_scrape(engine: BuiltInEngine) -> EngineScrapeFn {
  Arc::new(move |request| {
    Box::pin(async move {
      let internal = InternalOptions {
        force_engine: vec![engine],
        ..InternalOptions::default()
      };
      match firecrawl_scrape::scrape(
        request.id,
        request.url,
        request.options,
        internal,
        &request.config,
      )
      .await
      {
        Ok(document) => {
          let url = document.url.unwrap_or_default();
          let html = document.raw_html.or(document.html).unwrap_or_default();
          Ok(EngineScrapeResult {
            url,
            html,
            markdown: document.markdown,
            raw_base64: document.raw_base64,
            network: document.network,
            screenshot: document.screenshot,
            status_code: 200,
            ..EngineScrapeResult::default()
          })
        }
        Err(failure) => Err(EngineError::Failed(failure.to_string())),
      }
    })
  })
}

fn builtin_max_time(engine: BuiltInEngine) -> EngineMaxTimeFn {
  Arc::new(move |_| firecrawl_scrape::meta::engine_max_reasonable_time(engine))
}

/// The built-in engines registered by `core_parts()`, in upstream
/// registration (waterfall tie-break) order.
pub fn core_engines() -> Vec<Engine> {
  let wikipedia = Engine::new(
    "wikipedia",
    500,
    config_enabled(|config| {
      config
        .wikipedia_enterprise_username
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        && config
          .wikipedia_enterprise_password
          .as_deref()
          .is_some_and(|value| !value.trim().is_empty())
    }),
    |request| (builtin_scrape(BuiltInEngine::Wikipedia))(request),
  )
  .features([
    ("skipTlsVerification", true),
    ("useFastMode", true),
    ("disableAdblock", true),
  ]);
  let wikipedia = Engine {
    max_reasonable_time: Some(builtin_max_time(BuiltInEngine::Wikipedia)),
    ..wikipedia
  };

  let playwright = Engine::new(
    "playwright",
    20,
    config_enabled(|config| {
      config
        .playwright_microservice_url
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    }),
    |request| (builtin_scrape(BuiltInEngine::Playwright))(request),
  )
  .features([
    ("waitFor", true),
    ("waitForSelector", true),
    ("skipTlsVerification", true),
  ]);
  let playwright = Engine {
    max_reasonable_time: Some(builtin_max_time(BuiltInEngine::Playwright)),
    ..playwright
  };

  let fetch = Engine::new(
    "fetch",
    5,
    || true,
    |request| (builtin_scrape(BuiltInEngine::Fetch))(request),
  )
  .features([("skipTlsVerification", true), ("useFastMode", true)]);
  let fetch = Engine {
    max_reasonable_time: Some(builtin_max_time(BuiltInEngine::Fetch)),
    ..fetch
  };

  let pdf = Engine::new(
    "pdf",
    -20,
    || true,
    |request| (builtin_scrape(BuiltInEngine::Pdf))(request),
  )
  .features([
    ("pdf", true),
    ("skipTlsVerification", true),
    ("useFastMode", true),
    ("stealthProxy", true),
    ("disableAdblock", true),
  ])
  .file_only();
  let pdf = Engine {
    max_reasonable_time: Some(builtin_max_time(BuiltInEngine::Pdf)),
    ..pdf
  };

  let document = Engine::new(
    "document",
    -20,
    || true,
    |request| (builtin_scrape(BuiltInEngine::Document))(request),
  )
  .features([
    ("document", true),
    ("skipTlsVerification", true),
    ("useFastMode", true),
    ("stealthProxy", true),
    ("disableAdblock", true),
  ])
  .file_only();
  let document = Engine {
    max_reasonable_time: Some(builtin_max_time(BuiltInEngine::Document)),
    ..document
  };

  vec![wikipedia, playwright, fetch, pdf, document]
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

  fn fake_engine(name: &str, enabled: Arc<AtomicBool>) -> Engine {
    let label = name.to_string();
    Engine::new(
      name,
      10,
      move || enabled.load(Ordering::SeqCst),
      move |request| {
        let label = label.clone();
        async move {
          Ok(EngineScrapeResult {
            url: request.url,
            html: format!("from {label}"),
            ..EngineScrapeResult::default()
          })
        }
      },
    )
  }

  fn features(listed: &[(&str, u32)]) -> BTreeMap<String, EngineFeature> {
    listed
      .iter()
      .map(|(name, priority)| {
        (
          (*name).to_string(),
          EngineFeature {
            priority: *priority,
          },
        )
      })
      .collect()
  }

  #[tokio::test]
  async fn core_features_and_engines_match_upstream_metadata() {
    let features = core_engine_features();
    assert_eq!(features.len(), 20);
    assert_eq!(features.get("actions").map(|f| f.priority), Some(20));
    assert_eq!(features.get("pdf").map(|f| f.priority), Some(100));
    assert_eq!(features.get("waitFor").map(|f| f.priority), Some(1));
    assert_eq!(features.get("network").map(|f| f.priority), Some(25));
    let engines = core_engines();
    let names: Vec<&str> = engines.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
      names,
      vec!["wikipedia", "playwright", "fetch", "pdf", "document"]
    );
    assert_eq!(engines.first().map(|e| e.quality), Some(500));
    assert!(
      engines
        .iter()
        .find(|e| e.name == "pdf")
        .is_some_and(|e| e.file_only)
    );
    // Built-in fetch is always enabled; playwright depends on config.
    assert!(
      engines
        .iter()
        .find(|e| e.name == "fetch")
        .is_some_and(|e| (e.enabled)())
    );
    let request = EngineRequest::new("id", "https://example.test", Config::from_env());
    let max = engines
      .iter()
      .find(|e| e.name == "fetch")
      .and_then(|e| e.max_reasonable_time.as_ref())
      .map(|func| func(&request));
    assert_eq!(max, Some(15_000));
  }

  #[tokio::test]
  async fn enabled_is_evaluated_at_call_time_and_all_does_not_call_it() {
    let calls = Arc::new(AtomicUsize::new(0));
    let flag = Arc::new(AtomicBool::new(true));
    let counter = Arc::clone(&calls);
    let flag_clone = Arc::clone(&flag);
    let engine = Engine::new(
      "contributed",
      10,
      move || {
        counter.fetch_add(1, Ordering::SeqCst);
        flag_clone.load(Ordering::SeqCst)
      },
      |request| async move {
        Ok(EngineScrapeResult {
          url: request.url,
          html: "ok".into(),
          ..EngineScrapeResult::default()
        })
      },
    );
    let registry = EngineRegistry::build(vec![EngineSource {
      owner: "mine".into(),
      engines: vec![engine],
      engine_features: BTreeMap::new(),
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    assert_eq!(registry.all().len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(registry.enabled().len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    flag.store(false, Ordering::SeqCst);
    assert!(registry.enabled().is_empty());
    // get() returns disabled engines; scrape() refuses disabled engines.
    assert!(registry.get("contributed").is_some());
    let request = EngineRequest::new("id", "https://example.test", Config::from_env());
    assert!(
      registry
        .scrape("contributed", request.clone())
        .await
        .is_err()
    );
    flag.store(true, Ordering::SeqCst);
    let result = registry.scrape("contributed", request).await;
    assert_eq!(result.ok().map(|r| r.html), Some("ok".to_string()));
  }

  #[test]
  fn duplicate_registration_replaces_in_place_and_updates_owner() {
    let on = Arc::new(AtomicBool::new(true));
    let registry = EngineRegistry::build(vec![
      EngineSource {
        owner: "core".into(),
        engines: vec![
          fake_engine("alpha", Arc::clone(&on)),
          fake_engine("beta", Arc::clone(&on)),
        ],
        engine_features: features(&[("pdf", 100), ("actions", 20)]),
      },
      EngineSource {
        owner: "mine".into(),
        engines: vec![fake_engine("alpha", Arc::clone(&on))],
        engine_features: features(&[("actions", 30), ("custom", 5)]),
      },
    ])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let names: Vec<String> = registry.all().into_iter().map(|e| e.name).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    assert_eq!(
      registry.describe_engines().get("alpha").map(String::as_str),
      Some("mine")
    );
    assert_eq!(
      registry.describe_engines().get("beta").map(String::as_str),
      Some("core")
    );
    assert_eq!(registry.feature("actions").map(|f| f.priority), Some(30));
    assert_eq!(registry.feature("pdf").map(|f| f.priority), Some(100));
    assert_eq!(
      registry.describe_features().get("actions"),
      Some(&DescribedEngineFeature {
        owner: "mine".into(),
        priority: 30
      })
    );
    assert_eq!(registry.features().len(), 3);
  }

  #[test]
  fn rejects_blank_engine_and_feature_names() {
    let on = Arc::new(AtomicBool::new(true));
    let blank_engine = EngineRegistry::build(vec![EngineSource {
      owner: "bad".into(),
      engines: vec![fake_engine("  ", Arc::clone(&on))],
      engine_features: BTreeMap::new(),
    }]);
    assert!(matches!(blank_engine, Err(EngineError::InvalidName)));
    let blank_feature = EngineRegistry::build(vec![EngineSource {
      owner: "bad".into(),
      engines: vec![],
      engine_features: features(&[("", 1)]),
    }]);
    assert!(matches!(
      blank_feature,
      Err(EngineError::InvalidFeaturePriority { .. })
    ));
  }
}
