//! LLM provider registry, ported from
//! `apps/api/src/service/llm-providers.ts` and the provider selection of
//! `apps/api/src/lib/generic-ai.ts`.
//!
//! Extensions register model providers; a later provider of the same name
//! replaces an earlier one while keeping the replaced provider's registration
//! slot. `enabled()` is evaluated at call time. The built-in providers are
//! OpenAI (enabled when `OPENAI_API_KEY` or `OPENAI_BASE_URL` is set) and
//! Ollama (enabled when `OLLAMA_BASE_URL` is set). `get_model` applies the
//! `MODEL_NAME` override, picks the default provider from the configuration,
//! and refuses unregistered or unconfigured providers with the upstream
//! messages; `extraction_provider` and `query_providers` keep the shared
//! fallback orders.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use firecrawl_types::Config;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::request_context::{RequestContext, context_us_only};
use crate::service::Service;

/// The default OpenAI-compatible base URL.
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// The default feature name in US-only refusal messages.
pub const DEFAULT_FEATURE: &str = "The model this request needs";

/// A resolved language model descriptor. Callers turn it into an
/// OpenAI-compatible client pointed at `base_url` with `api_key`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmModel {
  pub provider: String,
  pub model_id: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub base_url: Option<String>,
  /// Provider credential. Never serialized; `Debug` prints `<redacted>`.
  #[serde(skip_serializing)]
  pub api_key: Option<String>,
  /// Provider auth headers. Never serialized; `Debug` prints keys only.
  #[serde(default, skip_serializing)]
  pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for LlmModel {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let header_keys: Vec<&str> = self.headers.keys().map(String::as_str).collect();
    f.debug_struct("LlmModel")
      .field("provider", &self.provider)
      .field("model_id", &self.model_id)
      .field(
        "base_url",
        &self
          .base_url
          .as_deref()
          .map(firecrawl_types::net::redact_url),
      )
      .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
      .field("headers", &header_keys)
      .finish()
  }
}

/// Context passed to an LLM provider when resolving a language model.
#[derive(Debug, Clone, Default)]
pub struct LlmModelOptions {
  pub ctx: Option<RequestContext>,
  pub team_flags: Option<Value>,
  pub team_id: Option<String>,
  pub feature: Option<String>,
  /// Skip the `MODEL_NAME` override (upstream `ignoreModelOverride`).
  pub ignore_model_override: bool,
}

impl LlmModelOptions {
  pub fn with_ctx(mut self, ctx: RequestContext) -> Self {
    self.ctx = Some(ctx);
    self
  }

  pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
    self.feature = Some(feature.into());
    self
  }
}

/// Why a model could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmProviderError {
  #[error("LLM provider name must be a non-empty string")]
  InvalidName,
  #[error("LLM provider \"{0}\" is not registered")]
  NotRegistered(String),
  #[error("LLM provider \"{0}\" is not configured.")]
  NotConfigured(String),
  #[error("{0} is not available for teams restricted to US-only processing.")]
  UsOnlyUnavailable(String),
}

fn us_only_unavailable(feature: Option<&str>) -> LlmProviderError {
  LlmProviderError::UsOnlyUnavailable(feature.unwrap_or(DEFAULT_FEATURE).to_string())
}

type EnabledFn = Arc<dyn Fn() -> bool + Send + Sync>;
type ModelFn =
  Arc<dyn Fn(&str, &LlmModelOptions) -> Result<LlmModel, LlmProviderError> + Send + Sync>;

/// An LLM provider registered on the service.
#[derive(Clone)]
pub struct LlmProvider {
  name: String,
  enabled: EnabledFn,
  model: ModelFn,
}

impl fmt::Debug for LlmProvider {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("LlmProvider")
      .field("name", &self.name)
      .finish()
  }
}

impl LlmProvider {
  pub fn new<F>(
    name: impl Into<String>,
    enabled: impl Fn() -> bool + Send + Sync + 'static,
    model: F,
  ) -> Self
  where
    F: Fn(&str, &LlmModelOptions) -> Result<LlmModel, LlmProviderError> + Send + Sync + 'static,
  {
    Self {
      name: name.into(),
      enabled: Arc::new(enabled),
      model: Arc::new(model),
    }
  }

  pub fn name(&self) -> &str {
    &self.name
  }

  /// Whether this provider is active in the current deployment, evaluated
  /// at call time.
  pub fn is_enabled(&self) -> bool {
    (self.enabled)()
  }

  /// Resolves the language model `id` for this provider.
  pub fn model(&self, id: &str, options: &LlmModelOptions) -> Result<LlmModel, LlmProviderError> {
    (self.model)(id, options)
  }
}

/// Description of a registered LLM provider owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedLlmProvider {
  pub owner: String,
}

/// One extension's LLM provider contributions.
#[derive(Debug, Clone, Default)]
pub struct LlmProviderSource {
  pub owner: String,
  pub llm_providers: Vec<LlmProvider>,
}

#[derive(Clone)]
struct RegisteredProvider {
  owner: String,
  provider: LlmProvider,
}

/// The LLM providers registered on a service.
#[derive(Clone)]
pub struct LlmProviderRegistry {
  order: Arc<Vec<String>>,
  providers: Arc<BTreeMap<String, RegisteredProvider>>,
  described: Arc<BTreeMap<String, String>>,
}

impl fmt::Debug for LlmProviderRegistry {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("LlmProviderRegistry")
      .field(
        "providers",
        &self
          .all()
          .iter()
          .map(|p| p.name.clone())
          .collect::<Vec<_>>(),
      )
      .finish()
  }
}

impl LlmProviderRegistry {
  /// Builds the registry from extension sources in registration order. A
  /// later registration of the same provider name replaces the earlier one
  /// while keeping its registration slot.
  pub fn build(sources: Vec<LlmProviderSource>) -> Result<Self, LlmProviderError> {
    let mut order: Vec<String> = Vec::new();
    let mut providers: BTreeMap<String, RegisteredProvider> = BTreeMap::new();
    for source in sources {
      for provider in source.llm_providers {
        if provider.name.trim().is_empty() {
          return Err(LlmProviderError::InvalidName);
        }
        if !order.contains(&provider.name) {
          order.push(provider.name.clone());
        }
        providers.insert(
          provider.name.clone(),
          RegisteredProvider {
            owner: source.owner.clone(),
            provider,
          },
        );
      }
    }
    let described = providers
      .iter()
      .map(|(name, entry)| (name.clone(), entry.owner.clone()))
      .collect();
    Ok(Self {
      order: Arc::new(order),
      providers: Arc::new(providers),
      described: Arc::new(described),
    })
  }

  /// Every registered provider in registration order, without calling
  /// `enabled()`.
  pub fn all(&self) -> Vec<LlmProvider> {
    self
      .order
      .iter()
      .filter_map(|name| self.providers.get(name).map(|entry| entry.provider.clone()))
      .collect()
  }

  /// Providers whose `enabled()` returns true at call time, in registration
  /// order.
  pub fn enabled(&self) -> Vec<LlmProvider> {
    self
      .all()
      .into_iter()
      .filter(LlmProvider::is_enabled)
      .collect()
  }

  /// The registered provider for `name`, whether currently enabled or not.
  pub fn get(&self, name: &str) -> Option<LlmProvider> {
    self.providers.get(name).map(|entry| entry.provider.clone())
  }

  pub fn describe(&self) -> BTreeMap<String, String> {
    (*self.described).clone()
  }
}

/// Structured output, including the injection guard, prefers OpenAI-compatible
/// endpoints: OpenAI first, then Ollama, or `None` when neither is enabled.
pub fn extraction_provider(providers: &LlmProviderRegistry) -> Option<&'static str> {
  if providers.get("openai").is_some_and(|p| p.is_enabled()) {
    return Some("openai");
  }
  if providers.get("ollama").is_some_and(|p| p.is_enabled()) {
    return Some("ollama");
  }
  None
}

/// The query fallback order, shared between request admission and both query
/// modes: Vertex (or Google) first, then Ollama (or OpenAI), then a final
/// Vertex retry when Vertex is enabled.
pub fn query_providers(providers: &LlmProviderRegistry) -> Vec<&'static str> {
  let mut chain: Vec<&'static str> = Vec::new();
  let vertex = providers.get("vertex").is_some_and(|p| p.is_enabled());
  if vertex {
    chain.push("vertex");
  } else if providers.get("google").is_some_and(|p| p.is_enabled()) {
    chain.push("google");
  }
  if providers.get("ollama").is_some_and(|p| p.is_enabled()) {
    chain.push("ollama");
  } else if providers.get("openai").is_some_and(|p| p.is_enabled()) {
    chain.push("openai");
  }
  if vertex {
    chain.push("vertex");
  }
  chain
}

/// Resolves a model from the registry using `config` for the `MODEL_NAME`
/// override and default provider selection, mirroring `getModel` in
/// `lib/generic-ai.ts`.
pub fn get_model_with_config(
  providers: &LlmProviderRegistry,
  config: &Config,
  name: &str,
  provider: Option<&str>,
  options: &LlmModelOptions,
) -> Result<LlmModel, LlmProviderError> {
  let model_name = if options.ignore_model_override {
    name.to_string()
  } else {
    config
      .model_name
      .as_deref()
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .map(str::to_string)
      .unwrap_or_else(|| name.to_string())
  };
  let provider_name = match provider {
    Some(provider) => provider.to_string(),
    None => {
      if config
        .ollama_base_url
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
      {
        "ollama".to_string()
      } else {
        "openai".to_string()
      }
    }
  };
  let registered = providers
    .get(&provider_name)
    .ok_or_else(|| LlmProviderError::NotRegistered(provider_name.clone()))?;
  if !registered.is_enabled() {
    return Err(LlmProviderError::NotConfigured(provider_name));
  }
  registered.model(&model_name, options)
}

/// Resolves a model using the process configuration.
pub fn get_model(
  providers: &LlmProviderRegistry,
  name: &str,
  provider: Option<&str>,
  options: &LlmModelOptions,
) -> Result<LlmModel, LlmProviderError> {
  get_model_with_config(providers, &Config::from_env(), name, provider, options)
}

/// Builds the `firecrawl-llm` task-local model resolver backed by `registry`
/// and [`get_model_with_config`]. The resolver selects the extraction
/// provider (`extraction_provider`: OpenAI-compatible first, then Ollama),
/// matching upstream `getModel(modelName, extractionProvider(service.llmProviders))`
/// for the scrape extraction, summary and injection-guard paths, and passes
/// the active request context so US-only/vendor policy checks run inside the
/// provider.
pub fn model_resolver(registry: LlmProviderRegistry) -> firecrawl_llm::LlmModelResolver {
  std::sync::Arc::new(move |config, requested| {
    let options = crate::request_context::current()
      .map(|ctx| LlmModelOptions::default().with_ctx(ctx))
      .unwrap_or_default();
    let provider = extraction_provider(&registry);
    let model = get_model_with_config(&registry, config, requested, provider, &options)
      .map_err(|error| firecrawl_llm::LlmError::Provider(error.to_string()))?;
    Ok(firecrawl_llm::ResolvedLlmEndpoint {
      provider: model.provider,
      model_id: model.model_id,
      base_url: model
        .base_url
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string()),
      api_key: model.api_key,
      headers: model.headers.into_iter().collect(),
    })
  })
}

/// Runs `future` with `service`'s LLM provider registry installed as the
/// task-local resolver for the core scrape LLM extraction path. `None` leaves
/// `LlmClient` on its config selection.
pub async fn scope_llm<F, T>(service: Option<&Service>, future: F) -> T
where
  F: std::future::Future<Output = T>,
{
  match service {
    Some(service) => {
      let resolver = model_resolver(service.llm_providers.clone());
      firecrawl_llm::scope_model_resolver(resolver, future).await
    }
    None => future.await,
  }
}

/// [`scope_llm`] using the process-installed service, for core controllers.
pub async fn scope_installed_llm<F, T>(future: F) -> T
where
  F: std::future::Future<Output = T>,
{
  match crate::service::installed_service() {
    Some(service) => {
      let resolver = model_resolver(service.llm_providers.clone());
      firecrawl_llm::scope_model_resolver(resolver, future).await
    }
    None => future.await,
  }
}

fn trimmed_non_empty(value: Option<&str>) -> Option<String> {
  value
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .map(str::to_string)
}

/// Builds the built-in LLM providers reading their configuration from
/// `config` at call time. `core_llm_providers()` passes `Config::from_env`.
pub fn core_llm_providers_with<F>(config: F) -> Vec<LlmProvider>
where
  F: Fn() -> Config + Send + Sync + 'static,
{
  let config_arc = Arc::new(config);

  let openai_enabled_config = Arc::clone(&config_arc);
  let openai_model_config = Arc::clone(&config_arc);
  let openai = LlmProvider::new(
    "openai",
    move || {
      let config = openai_enabled_config();
      trimmed_non_empty(config.openai_api_key.as_deref()).is_some()
        || trimmed_non_empty(config.openai_base_url.as_deref()).is_some()
    },
    move |model_name, options| {
      if context_us_only(options.ctx.as_ref(), options.team_flags.as_ref()) {
        return Err(us_only_unavailable(options.feature.as_deref()));
      }
      let config = openai_model_config();
      let base_url = trimmed_non_empty(config.openai_base_url.as_deref())
        .map(|value| value.trim_end_matches('/').to_string())
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string());
      Ok(LlmModel {
        provider: "openai".to_string(),
        model_id: model_name.to_string(),
        base_url: Some(base_url),
        api_key: config.openai_api_key,
        headers: BTreeMap::new(),
      })
    },
  );

  let ollama_enabled_config = Arc::clone(&config_arc);
  let ollama_model_config = Arc::clone(&config_arc);
  let ollama = LlmProvider::new(
    "ollama",
    move || trimmed_non_empty(ollama_enabled_config().ollama_base_url.as_deref()).is_some(),
    move |model_name, options| {
      if context_us_only(options.ctx.as_ref(), options.team_flags.as_ref()) {
        return Err(us_only_unavailable(options.feature.as_deref()));
      }
      let config = ollama_model_config();
      let raw = trimmed_non_empty(config.ollama_base_url.as_deref()).unwrap_or_default();
      let mut base = raw.trim_end_matches('/').to_string();
      if !base.ends_with("/v1") {
        base.push_str("/v1");
      }
      Ok(LlmModel {
        provider: "ollama".to_string(),
        model_id: model_name.to_string(),
        base_url: Some(base),
        api_key: None,
        headers: BTreeMap::new(),
      })
    },
  );

  vec![openai, ollama]
}

/// Built-in LLM provider names, in registration order.
pub const CORE_LLM_PROVIDER_NAMES: [&str; 2] = ["openai", "ollama"];

/// Built-in LLM providers registered by `core_parts()`.
pub fn core_llm_providers() -> Vec<LlmProvider> {
  core_llm_providers_with(Config::from_env)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::request_context::{DataPolicy, Region};
  use crate::service::{CoreParts, Extension, ServiceConfig, create_service};
  use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

  fn base_config() -> Config {
    let mut config = Config::from_env();
    config.openai_api_key = None;
    config.openai_base_url = None;
    config.ollama_base_url = None;
    config.model_name = None;
    config
  }

  fn custom_provider(
    name: &'static str,
    enabled: Arc<AtomicBool>,
    label: &'static str,
  ) -> LlmProvider {
    LlmProvider::new(
      name,
      move || enabled.load(Ordering::SeqCst),
      move |id, _options| {
        Ok(LlmModel {
          provider: name.to_string(),
          model_id: format!("{label}:{id}"),
          base_url: Some(format!("https://{name}.test/v1")),
          api_key: None,
          headers: BTreeMap::new(),
        })
      },
    )
  }

  #[test]
  fn preserves_registration_order_and_evaluates_enabled_at_call_time() {
    let on = Arc::new(AtomicBool::new(true));
    let on_second = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let flag = Arc::clone(&on);
    let counting = LlmProvider::new(
      "counting",
      move || {
        counter.fetch_add(1, Ordering::SeqCst);
        flag.load(Ordering::SeqCst)
      },
      |id, _| {
        Ok(LlmModel {
          provider: "counting".into(),
          model_id: id.to_string(),
          base_url: None,
          api_key: None,
          headers: BTreeMap::new(),
        })
      },
    );
    let registry = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "mine".into(),
      llm_providers: vec![
        counting,
        custom_provider("second", Arc::clone(&on_second), "s"),
      ],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let names: Vec<String> = registry
      .all()
      .into_iter()
      .map(|p| p.name().to_string())
      .collect();
    assert_eq!(names, vec!["counting", "second"]);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(registry.enabled().len(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    on.store(false, Ordering::SeqCst);
    assert_eq!(registry.enabled().len(), 1);
    // get() returns disabled providers.
    assert!(registry.get("counting").is_some());
    assert!(registry.get("missing").is_none());
  }

  #[test]
  fn replaces_earlier_provider_in_place_and_updates_owner() {
    let on = Arc::new(AtomicBool::new(true));
    let registry = LlmProviderRegistry::build(vec![
      LlmProviderSource {
        owner: "core".into(),
        llm_providers: vec![
          custom_provider("alpha", Arc::clone(&on), "old"),
          custom_provider("beta", Arc::clone(&on), "beta"),
        ],
      },
      LlmProviderSource {
        owner: "mine".into(),
        llm_providers: vec![custom_provider("alpha", Arc::clone(&on), "new")],
      },
    ])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let names: Vec<String> = registry
      .all()
      .into_iter()
      .map(|p| p.name().to_string())
      .collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    assert_eq!(
      registry.describe().get("alpha").map(String::as_str),
      Some("mine")
    );
    assert_eq!(
      registry.describe().get("beta").map(String::as_str),
      Some("core")
    );
    let model = registry
      .get("alpha")
      .and_then(|p| p.model("m", &LlmModelOptions::default()).ok());
    assert_eq!(model.map(|m| m.model_id), Some("new:m".to_string()));
  }

  #[test]
  fn rejects_blank_provider_names() {
    let on = Arc::new(AtomicBool::new(true));
    let result = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "bad".into(),
      llm_providers: vec![custom_provider(" ", on, "x")],
    }]);
    assert!(matches!(result, Err(LlmProviderError::InvalidName)));
  }

  #[test]
  fn selects_custom_model_and_applies_model_name_override() {
    let on = Arc::new(AtomicBool::new(true));
    let registry = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "mine".into(),
      llm_providers: vec![custom_provider("acme", Arc::clone(&on), "acme")],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let mut config = base_config();
    config.model_name = Some("override-model".into());
    let selected = get_model_with_config(
      &registry,
      &config,
      "base-model",
      Some("acme"),
      &LlmModelOptions::default(),
    );
    assert_eq!(
      selected.ok().map(|m| (m.provider, m.model_id)),
      Some(("acme".to_string(), "acme:override-model".to_string()))
    );
    let options = LlmModelOptions {
      ignore_model_override: true,
      ..LlmModelOptions::default()
    };
    let raw = get_model_with_config(&registry, &config, "base-model", Some("acme"), &options);
    assert_eq!(
      raw.ok().map(|m| m.model_id),
      Some("acme:base-model".to_string())
    );
  }

  #[test]
  fn unavailable_provider_fallback_and_errors() {
    let on = Arc::new(AtomicBool::new(true));
    let off = Arc::new(AtomicBool::new(false));
    let config = base_config();
    let registry = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "mine".into(),
      llm_providers: vec![
        LlmProvider::new(
          "openai",
          move || false,
          |id, _| {
            Ok(LlmModel {
              provider: "openai".into(),
              model_id: id.to_string(),
              base_url: None,
              api_key: None,
              headers: BTreeMap::new(),
            })
          },
        ),
        LlmProvider::new(
          "ollama",
          {
            let on = Arc::clone(&on);
            move || on.load(Ordering::SeqCst)
          },
          |id, _| {
            Ok(LlmModel {
              provider: "ollama".into(),
              model_id: id.to_string(),
              base_url: Some("http://localhost:11434/v1".into()),
              api_key: None,
              headers: BTreeMap::new(),
            })
          },
        ),
        custom_provider("disabled", Arc::clone(&off), "off"),
      ],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    // OpenAI is unavailable, so extraction and query fall back to Ollama.
    assert_eq!(extraction_provider(&registry), Some("ollama"));
    assert_eq!(query_providers(&registry), vec!["ollama"]);
    // Default provider picks openai when OLLAMA_BASE_URL is unset, and fails
    // because openai is not configured.
    let error = get_model_with_config(&registry, &config, "gpt", None, &LlmModelOptions::default())
      .err()
      .map(|e| e.to_string())
      .unwrap_or_default();
    assert_eq!(error, "LLM provider \"openai\" is not configured.");
    // An unregistered provider is reported as not registered.
    let missing = get_model_with_config(
      &registry,
      &config,
      "gpt",
      Some("missing"),
      &LlmModelOptions::default(),
    )
    .err()
    .map(|e| e.to_string())
    .unwrap_or_default();
    assert_eq!(missing, "LLM provider \"missing\" is not registered");
    // A registered-but-disabled provider is refused.
    let disabled = get_model_with_config(
      &registry,
      &config,
      "gpt",
      Some("disabled"),
      &LlmModelOptions::default(),
    )
    .err()
    .map(|e| e.to_string())
    .unwrap_or_default();
    assert_eq!(disabled, "LLM provider \"disabled\" is not configured.");
    // When OLLAMA_BASE_URL is set, the default provider becomes ollama.
    let mut ollama_config = base_config();
    ollama_config.ollama_base_url = Some("http://localhost:11434".into());
    let model = get_model_with_config(
      &registry,
      &ollama_config,
      "llama3",
      None,
      &LlmModelOptions::default(),
    );
    assert_eq!(
      model.ok().map(|m| (m.provider, m.model_id)),
      Some(("ollama".to_string(), "llama3".to_string()))
    );
    // Vertex appears twice in the query chain when enabled (leading + retry).
    let registry_with_vertex = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "mine".into(),
      llm_providers: vec![
        custom_provider("vertex", Arc::clone(&on), "v"),
        custom_provider("google", Arc::clone(&on), "g"),
        custom_provider("ollama", Arc::clone(&on), "o"),
        custom_provider("openai", Arc::clone(&on), "oa"),
      ],
    }])
    .ok();
    if let Some(registry_with_vertex) = registry_with_vertex {
      assert_eq!(
        query_providers(&registry_with_vertex),
        vec!["vertex", "ollama", "vertex"]
      );
    }
  }

  fn endpoint_provider(
    name: &'static str,
    enabled: Arc<AtomicBool>,
    endpoint: impl Into<String>,
    model_prefix: &'static str,
    headers: BTreeMap<String, String>,
  ) -> LlmProvider {
    let endpoint = endpoint.into();
    LlmProvider::new(
      name,
      move || enabled.load(Ordering::SeqCst),
      move |id, _options| {
        Ok(LlmModel {
          provider: name.to_string(),
          model_id: format!("{model_prefix}:{id}"),
          base_url: Some(endpoint.clone()),
          api_key: Some("custom-key".into()),
          headers: headers.clone(),
        })
      },
    )
  }

  #[test]
  fn model_resolver_selects_custom_provider_and_falls_back_to_ollama() {
    let on = Arc::new(AtomicBool::new(true));
    let off = Arc::new(AtomicBool::new(false));
    let config = base_config();
    let headers = BTreeMap::from([("x-acme".to_string(), "1".to_string())]);

    // Custom provider replacing the built-in OpenAI provider is selected by
    // extraction_provider and mapped into the LLM client endpoint.
    let registry = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "mine".into(),
      llm_providers: vec![endpoint_provider(
        "openai",
        Arc::clone(&on),
        "https://acme.test/v1",
        "acme",
        headers.clone(),
      )],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let resolver = model_resolver(registry);
    let resolved = resolver(&config, "gpt-4o-mini").ok();
    assert_eq!(
      resolved,
      Some(firecrawl_llm::ResolvedLlmEndpoint {
        provider: "openai".into(),
        model_id: "acme:gpt-4o-mini".into(),
        base_url: "https://acme.test/v1".into(),
        api_key: Some("custom-key".into()),
        headers: headers.clone(),
      })
    );

    // Unavailable OpenAI falls back to an enabled Ollama provider.
    let fallback = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "mine".into(),
      llm_providers: vec![
        endpoint_provider(
          "openai",
          Arc::clone(&off),
          "https://acme.test/v1",
          "acme",
          headers.clone(),
        ),
        endpoint_provider(
          "ollama",
          Arc::clone(&on),
          "http://ollama.test",
          "ollama-custom",
          BTreeMap::new(),
        ),
      ],
    }])
    .ok();
    let Some(fallback) = fallback else {
      return;
    };
    let resolver = model_resolver(fallback);
    let resolved = resolver(&config, "gpt-4o-mini").ok();
    assert_eq!(
      resolved.map(|model| (model.provider, model.model_id, model.base_url)),
      Some((
        "ollama".to_string(),
        "ollama-custom:gpt-4o-mini".to_string(),
        "http://ollama.test".to_string()
      ))
    );

    // All extraction providers disabled: the resolver reports the upstream
    // getModel refusal text through LlmError::Provider.
    let disabled = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "mine".into(),
      llm_providers: vec![endpoint_provider(
        "openai",
        Arc::clone(&off),
        "https://acme.test/v1",
        "acme",
        headers,
      )],
    }])
    .ok();
    let Some(disabled) = disabled else {
      return;
    };
    let resolver = model_resolver(disabled);
    let error = resolver(&config, "gpt-4o-mini")
      .err()
      .map(|error| error.to_string())
      .unwrap_or_default();
    assert_eq!(error, "LLM provider \"openai\" is not configured.");
  }

  struct LlmFixtureRequest {
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
  }

  struct LlmFixture {
    base_url: String,
    requests: Arc<std::sync::Mutex<Vec<LlmFixtureRequest>>>,
    handle: tokio::task::JoinHandle<()>,
  }

  impl Drop for LlmFixture {
    fn drop(&mut self) {
      self.handle.abort();
    }
  }

  impl LlmFixture {
    async fn start() -> Self {
      use tokio::io::{AsyncReadExt, AsyncWriteExt};
      let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind llm fixture");
      let base_url = format!("http://{}", listener.local_addr().expect("addr"));
      let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
      let seen = Arc::clone(&requests);
      let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
          let seen = Arc::clone(&seen);
          tokio::spawn(async move {
            let mut buffer = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
              let read = stream.read(&mut chunk).await.unwrap_or(0);
              if read == 0 {
                return;
              }
              buffer.extend_from_slice(&chunk[..read]);
              if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break position;
              }
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
            let mut lines = head.lines();
            let path = lines
              .next()
              .unwrap_or_default()
              .split_whitespace()
              .nth(1)
              .unwrap_or_default()
              .to_string();
            let mut headers = BTreeMap::new();
            for line in lines {
              if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
              }
            }
            let length: usize = headers
              .get("content-length")
              .and_then(|value| value.parse().ok())
              .unwrap_or(0);
            let body_start = header_end.saturating_add(4);
            while buffer.len() < body_start.saturating_add(length) {
              let read = stream.read(&mut chunk).await.unwrap_or(0);
              if read == 0 {
                break;
              }
              buffer.extend_from_slice(&chunk[..read]);
            }
            let body_bytes = buffer
              .get(body_start..body_start.saturating_add(length))
              .unwrap_or_default();
            let body: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
            seen
              .lock()
              .unwrap_or_else(|error| error.into_inner())
              .push(LlmFixtureRequest {
                path,
                headers,
                body,
              });
            let content = r#"{"answer":42}"#;
            let completion = serde_json::json!({
              "id": "chatcmpl-fixture",
              "object": "chat.completion",
              "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
              }],
              "usage": {"prompt_tokens": 3, "completion_tokens": 2}
            })
            .to_string();
            let reply = format!(
              "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{completion}",
              completion.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
          });
        }
      });
      Self {
        base_url,
        requests,
        handle,
      }
    }

    fn requests(&self) -> Vec<LlmFixtureRequest> {
      self
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|request| LlmFixtureRequest {
          path: request.path.clone(),
          headers: request.headers.clone(),
          body: request.body.clone(),
        })
        .collect()
    }
  }

  async fn scrape_json_with_service(
    service: &Service,
    config: &Config,
  ) -> Result<serde_json::Value, firecrawl_types::ScrapeFailure> {
    let options: firecrawl_types::ScrapeOptions = serde_json::from_value(serde_json::json!({
      "formats": [
        "markdown",
        {"type": "json", "schema": {
          "type": "object",
          "properties": {"answer": {"type": "number"}},
          "required": ["answer"]
        }}
      ]
    }))
    .expect("scrape options");
    let internal = firecrawl_scrape::internal::InternalOptions {
      team_id: "bypass".to_string(),
      is_parse: true,
      uploaded_file: Some(firecrawl_scrape::internal::UploadedFile {
        filename: "page.html".to_string(),
        content_type: Some("text/markdown".to_string()),
        kind: firecrawl_scrape::internal::UploadedFileKind::Html,
        data: b"# Title\n\nThe answer is 42.".to_vec(),
      }),
      ..Default::default()
    };
    let document = Box::pin(scope_llm(
      Some(service),
      firecrawl_scrape::scrape(
        "job-llm-bridge".to_string(),
        "https://parse.firecrawl.dev/uploads/page.html".to_string(),
        options,
        internal,
        config,
      ),
    ))
    .await?;
    Ok(document.json.unwrap_or(Value::Null))
  }

  #[tokio::test]
  async fn core_scrape_llm_extraction_uses_custom_service_provider_and_fallback() {
    let fixture = LlmFixture::start().await;
    let mut config = base_config();
    config.model_name = None;

    // 1. Custom provider replacing openai: extraction goes to its endpoint,
    // model id and custom header.
    let on = Arc::new(AtomicBool::new(true));
    let off = Arc::new(AtomicBool::new(false));
    let headers = BTreeMap::from([("x-acme".to_string(), "1".to_string())]);
    let custom = create_service(
      ServiceConfig::new().extension(Extension::new("custom").llm_provider(endpoint_provider(
        "openai",
        Arc::clone(&on),
        format!("{}/v1", fixture.base_url),
        "acme",
        headers,
      ))),
      CoreParts::new(Extension::new("core")),
    )
    .ok();
    let Some(custom) = custom else {
      return;
    };
    let value = Box::pin(scrape_json_with_service(&custom, &config))
      .await
      .expect("custom provider extraction");
    assert_eq!(value, serde_json::json!({"answer": 42}));
    let requests = fixture.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/chat/completions");
    assert_eq!(
      requests[0].body["model"],
      serde_json::json!("acme:gpt-4o-mini")
    );
    assert_eq!(
      requests[0].headers.get("x-acme").map(String::as_str),
      Some("1")
    );
    assert_eq!(
      requests[0].headers.get("authorization").map(String::as_str),
      Some("Bearer custom-key")
    );

    // 2. Unavailable openai falls back to the enabled ollama provider, whose
    // endpoint gets the /v1 suffix and the custom model id.
    let fallback = create_service(
      ServiceConfig::new().extension(
        Extension::new("custom")
          .llm_provider(endpoint_provider(
            "openai",
            Arc::clone(&off),
            format!("{}/v1", fixture.base_url),
            "acme",
            BTreeMap::new(),
          ))
          .llm_provider(endpoint_provider(
            "ollama",
            Arc::clone(&on),
            fixture.base_url.clone(),
            "ollama-custom",
            BTreeMap::new(),
          )),
      ),
      CoreParts::new(Extension::new("core")),
    )
    .ok();
    let Some(fallback) = fallback else {
      return;
    };
    let value = Box::pin(scrape_json_with_service(&fallback, &config))
      .await
      .expect("fallback provider extraction");
    assert_eq!(value, serde_json::json!({"answer": 42}));
    let requests = fixture.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].path, "/v1/chat/completions");
    assert_eq!(
      requests[1].body["model"],
      serde_json::json!("ollama-custom:gpt-4o-mini")
    );

    // 3. Admission accepts the custom provider without config credentials and
    // rejects a disabled registry.
    let options: firecrawl_types::ScrapeOptions = serde_json::from_value(serde_json::json!({
      "formats": [{"type": "json", "prompt": "Extract the answer"}]
    }))
    .expect("options");
    assert!(crate::controllers::check_model_with_service(&options, &config, Some(&custom)).is_ok());
    assert!(
      crate::controllers::check_model_with_service(&options, &config, Some(&fallback)).is_ok()
    );
    let disabled = create_service(
      ServiceConfig::new().extension(Extension::new("custom").llm_provider(endpoint_provider(
        "openai",
        Arc::clone(&off),
        format!("{}/v1", fixture.base_url),
        "acme",
        BTreeMap::new(),
      ))),
      CoreParts::new(Extension::new("core")),
    )
    .ok();
    if let Some(disabled) = disabled {
      assert!(
        crate::controllers::check_model_with_service(&options, &config, Some(&disabled)).is_err()
      );
    }
    // Without a service the existing config-only admission remains.
    assert!(crate::controllers::check_model_with_service(&options, &config, None).is_err());
  }

  #[test]
  fn core_providers_read_config_at_call_time_and_enforce_us_only() {
    let state = Arc::new(std::sync::Mutex::new(base_config()));
    let config_state = Arc::clone(&state);
    let providers = core_llm_providers_with(move || {
      config_state
        .lock()
        .map(|config| config.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    });
    let registry = LlmProviderRegistry::build(vec![LlmProviderSource {
      owner: "core".into(),
      llm_providers: providers,
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let names: Vec<String> = registry
      .all()
      .into_iter()
      .map(|p| p.name().to_string())
      .collect();
    assert_eq!(names, vec!["openai", "ollama"]);
    assert!(registry.enabled().is_empty());
    if let Ok(mut config) = state.lock() {
      config.openai_api_key = Some("sk-test".into());
      config.ollama_base_url = Some("http://localhost:11434".into());
    }
    assert_eq!(extraction_provider(&registry), Some("openai"));
    // Query providers prefer Ollama when both are enabled (upstream else-if).
    assert_eq!(query_providers(&registry), vec!["ollama"]);
    let openai = registry
      .get("openai")
      .and_then(|p| p.model("gpt-4o", &LlmModelOptions::default()).ok());
    assert_eq!(
      openai.as_ref().and_then(|m| m.base_url.clone()),
      Some(DEFAULT_OPENAI_BASE_URL.to_string())
    );
    let ollama = registry
      .get("ollama")
      .and_then(|p| p.model("llama3", &LlmModelOptions::default()).ok());
    assert_eq!(
      ollama.as_ref().and_then(|m| m.base_url.clone()),
      Some("http://localhost:11434/v1".to_string())
    );
    let ctx = RequestContext {
      data_policy: Some(DataPolicy {
        region: Some(Region::Us),
        allowed_vendors: None,
      }),
      ..RequestContext::default()
    };
    let options = LlmModelOptions::default()
      .with_ctx(ctx)
      .with_feature("The \"json\" format");
    let refused = registry
      .get("openai")
      .and_then(|p| p.model("gpt-4o", &options).err());
    assert_eq!(
      refused.map(|e| e.to_string()),
      Some(
        "The \"json\" format is not available for teams restricted to US-only processing."
          .to_string()
      )
    );
  }

  #[test]
  fn llm_model_debug_and_serialization_redact_credentials() {
    let model = LlmModel {
      provider: "acme".to_string(),
      model_id: "acme-1".to_string(),
      base_url: Some("https://user:pass@llm.example/v1?api_key=url-secret".to_string()),
      api_key: Some("sk-super-secret".to_string()),
      headers: BTreeMap::from([
        (
          "Authorization".to_string(),
          "Bearer header-secret".to_string(),
        ),
        ("X-Api-Key".to_string(), "header-key-secret".to_string()),
      ]),
    };
    let debug = format!("{model:?}");
    assert!(!debug.contains("sk-super-secret"), "{debug}");
    assert!(!debug.contains("header-secret"), "{debug}");
    assert!(!debug.contains("header-key-secret"), "{debug}");
    assert!(!debug.contains("pass@"), "{debug}");
    assert!(!debug.contains("url-secret"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
    assert!(debug.contains("Authorization"), "{debug}");

    let serialized = serde_json::to_value(&model).expect("serialize model");
    assert!(serialized.get("apiKey").is_none(), "{serialized}");
    assert!(serialized.get("headers").is_none(), "{serialized}");
    assert_eq!(serialized["provider"], serde_json::json!("acme"));
    assert_eq!(serialized["modelId"], serde_json::json!("acme-1"));
  }
}
