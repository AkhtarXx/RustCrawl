//! Integration tests for service composition: core parts and overrides,
//! default modules, engine/search/LLM provider registries and request
//! translation. These exercise the public `firecrawl_server::service` API.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use firecrawl_scrape::EngineScrapeResult;
use firecrawl_server::request_context::{RequestFacts, request_context};
use firecrawl_server::service::{
  CoreParts, Engine, EngineRequest, Extension, LlmModel, LlmModelOptions, LlmProvider,
  ModulesConfig, RequestContributions, RequestKind, SearchKind, SearchProvider, SearchQuery,
  ServiceConfig, TranslatedRequest, core_llm_providers_with, core_parts, create_service,
  extraction_provider, get_model_with_config, query_providers, translate_request,
};
use firecrawl_types::Config;

fn fixture_config() -> Config {
  let mut config = Config::from_env();
  config.openai_api_key = None;
  config.openai_base_url = None;
  config.ollama_base_url = None;
  config.model_name = None;
  config
}

fn fake_engine(name: &str, label: &str, enabled: Arc<AtomicBool>) -> Engine {
  let label = label.to_string();
  Engine::new(
    name,
    10,
    move || enabled.load(Ordering::SeqCst),
    move |request| {
      let label = label.clone();
      async move {
        Ok(EngineScrapeResult {
          url: request.url,
          html: label,
          ..EngineScrapeResult::default()
        })
      }
    },
  )
}

fn search_query() -> SearchQuery {
  SearchQuery {
    query: "rust".into(),
    num_results: 5,
    tbs: None,
    filter: None,
    lang: None,
    country: None,
    location: None,
    safe: None,
    timeout: 5_000,
    include_domains: Vec::new(),
    exclude_domains: Vec::new(),
    legacy: false,
    page: None,
  }
}

fn search_provider(
  name: &'static str,
  priority: i32,
  sources: Vec<SearchKind>,
  enabled: Arc<AtomicBool>,
  calls: Arc<Mutex<Vec<String>>>,
  answers: bool,
) -> SearchProvider {
  let label = name.to_string();
  SearchProvider::new(name, priority, sources, move |source, _query| {
    let calls = Arc::clone(&calls);
    let label = label.clone();
    async move {
      calls
        .lock()
        .map(|mut entries| entries.push(format!("{label}:{source:?}")))
        .ok();
      if answers {
        Some(firecrawl_server::service::search_providers::web_response(
          &format!("https://{label}.test"),
          &label,
        ))
      } else {
        None
      }
    }
  })
  .enabled(move || enabled.load(Ordering::SeqCst))
}

#[test]
fn core_parts_compose_default_service_and_override_one_component_without_changing_siblings()
-> Result<(), Box<dyn std::error::Error>> {
  let parts = core_parts();
  let minimal = create_service(ServiceConfig::default(), parts.clone())?;
  let minimal_description = minimal.describe();
  assert_eq!(minimal_description.extensions, vec!["core"]);
  assert_eq!(
    minimal_description.modules,
    vec![
      "auth",
      "billing",
      "blocklist",
      "idempotency",
      "jobStore",
      "limits",
      "messages",
      "policy",
      "uploads",
      "webhooks"
    ]
  );
  let engine_names: Vec<String> = minimal
    .engines
    .all()
    .into_iter()
    .map(|engine| engine.name)
    .collect();
  assert_eq!(
    engine_names,
    vec!["wikipedia", "playwright", "fetch", "pdf", "document"]
  );
  assert_eq!(minimal.engines.features().len(), 20);
  assert_eq!(minimal.search_providers.all().len(), 2);
  assert_eq!(minimal.llm_providers.all().len(), 2);
  assert_eq!(minimal.roles.names().len(), 7);

  let on = Arc::new(AtomicBool::new(true));
  let override_extension = Extension::new("mine")
    .engine(fake_engine("fetch", "custom fetch", Arc::clone(&on)))
    .worker(
      "api",
      firecrawl_server::service::worker(|_env| async { Ok(()) }),
    )
    .llm_provider(LlmProvider::new(
      "custom-llm",
      || true,
      |id, _| {
        Ok(LlmModel {
          provider: "custom-llm".into(),
          model_id: id.to_string(),
          base_url: Some("https://custom.test/v1".into()),
          api_key: None,
          headers: BTreeMap::new(),
        })
      },
    ));
  let custom = create_service(ServiceConfig::new().extension(override_extension), parts)?;
  let description = custom.describe();
  assert_eq!(description.extensions, vec!["core", "mine"]);
  assert_eq!(
    description.engines.get("fetch").map(String::as_str),
    Some("mine")
  );
  assert_eq!(
    description.engines.get("playwright").map(String::as_str),
    Some("core")
  );
  assert_eq!(description.engines.len(), 5);
  // Sibling metadata is unchanged.
  assert_eq!(
    description.engine_features,
    minimal_description.engine_features
  );
  assert_eq!(
    description.search_providers,
    minimal_description.search_providers
  );
  assert_eq!(description.modules, minimal_description.modules);
  assert_eq!(
    description.roles.get("api").map(String::as_str),
    Some("mine")
  );
  assert_eq!(
    description.roles.get("queue-worker").map(String::as_str),
    Some("core")
  );
  assert_eq!(description.llm_providers.len(), 3);
  assert_eq!(
    description
      .llm_providers
      .get("custom-llm")
      .map(String::as_str),
    Some("mine")
  );

  // The overridden engine's callback is the contributed one.
  let request = EngineRequest::new("id-1", "https://example.test", fixture_config());
  let runtime = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()?;
  let result = runtime.block_on(custom.engines.scrape("fetch", request))?;
  assert_eq!(result.html, "custom fetch");
  Ok(())
}

#[tokio::test]
async fn defaults_map_self_hosted_modules_and_queue_limits_request_behavior()
-> Result<(), Box<dyn std::error::Error>> {
  let service = create_service(ServiceConfig::default(), core_parts())?;
  let ctx = request_context(RequestFacts {
    team_id: "bypass".into(),
    ..RequestFacts::default()
  });
  // Queue defaults: no backend override, inline results, no usage tracking.
  assert_eq!(service.modules.limits.queue_backend(&ctx).await, None);
  assert!(!service.modules.job_store.stores_results_externally());
  assert_eq!(
    service
      .modules
      .job_store
      .usage("request-1")
      .await
      .map_err(|e| std::io::Error::other(e))?,
    None
  );
  // Limits defaults: unlimited concurrency, base priority.
  assert_eq!(service.modules.limits.concurrency(&ctx).await, None);
  assert_eq!(
    service.modules.limits.team_concurrency("bypass").await,
    None
  );
  assert_eq!(
    service
      .modules
      .limits
      .job_priority(&firecrawl_server::service::modules::JobPriorityInput {
        ctx: ctx.clone(),
        base: 5
      })
      .await,
    5
  );
  // Request defaults: open auth admits under bypass, unrestricted policy
  // admits with caller-requested terms, unmetered billing authorizes.
  let auth = service
    .modules
    .auth
    .authenticate(&firecrawl_server::service::AuthRequest::default())
    .await;
  assert_eq!(auth, firecrawl_server::service::AuthResult::allow("bypass"));
  let admitted = service
    .modules
    .policy
    .admit(&firecrawl_server::service::AdmitInput {
      kind: "scrape".into(),
      caller: firecrawl_server::request_context::Caller {
        team_id: "bypass".into(),
      },
      body: serde_json::json!({ "url": "https://example.test", "zeroDataRetention": true }),
      path: None,
      method: None,
      headers: BTreeMap::new(),
    })
    .await;
  assert!(admitted.is_ok());
  assert!(admitted.ctx.is_some_and(|ctx| ctx.zero_data_retention));
  let authorization = service
    .modules
    .billing
    .authorize(&firecrawl_server::service::modules::AuthorizeInput {
      caller: firecrawl_server::request_context::Caller {
        team_id: "bypass".into(),
      },
      operation: firecrawl_server::service::BillingOperation::Scrape,
      stage: Some("preflight".into()),
      requested_units: Some(1),
      ctx: Some(ctx.clone()),
      state: None,
    })
    .await;
  assert!(matches!(
    authorization,
    firecrawl_server::service::Authorization::Allowed { .. }
  ));

  // Replacing one module keeps every sibling default.
  struct CustomMessages;
  impl firecrawl_server::service::MessagesModule for CustomMessages {
    fn error_contact(&self, _error_id: Option<&str>) -> String {
      "custom".into()
    }
    fn restricted_country_contact(&self) -> String {
      "custom".into()
    }
    fn all_engines_failed_contact(&self) -> String {
      "custom".into()
    }
    fn file_fetch_proxy_error(
      &self,
      _kind: firecrawl_server::service::modules::FetchProxyFileKind,
    ) -> String {
      "custom".into()
    }
    fn file_prefetch_failed_contact(&self) -> String {
      "custom".into()
    }
  }
  let replaced = create_service(
    ServiceConfig::new().modules(ModulesConfig::new().messages(CustomMessages)),
    core_parts(),
  )?;
  assert_eq!(replaced.modules.messages.error_contact(None), "custom");
  assert_eq!(replaced.modules.limits.queue_backend(&ctx).await, None);
  assert_eq!(replaced.modules.uploads.driver().name(), "local");
  assert_eq!(
    replaced
      .modules
      .auth
      .authenticate(&firecrawl_server::service::AuthRequest::default())
      .await,
    firecrawl_server::service::AuthResult::allow("bypass")
  );
  Ok(())
}

#[tokio::test]
async fn engines_register_enable_disable_order_and_replace_duplicates()
-> Result<(), Box<dyn std::error::Error>> {
  let on = Arc::new(AtomicBool::new(true));
  let beta_on = Arc::new(AtomicBool::new(true));
  let enabled_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
  let counter = Arc::clone(&enabled_calls);
  let flag = Arc::clone(&on);
  let counted = Engine::new(
    "alpha",
    10,
    move || {
      counter.fetch_add(1, Ordering::SeqCst);
      flag.load(Ordering::SeqCst)
    },
    |request| async move {
      Ok(EngineScrapeResult {
        url: request.url,
        html: "new-alpha".into(),
        ..EngineScrapeResult::default()
      })
    },
  );
  let service = create_service(
    ServiceConfig::new()
      .extension(
        Extension::new("first")
          .engine(fake_engine("alpha", "old-alpha", Arc::clone(&on)))
          .engine(fake_engine("beta", "beta", Arc::clone(&beta_on)))
          .engine_feature("customFeature", 15),
      )
      .extension(
        Extension::new("second")
          .engine(counted)
          .engine_feature("customFeature", 25),
      ),
    CoreParts::new(Extension::new("core")),
  )?;

  let names: Vec<String> = service
    .engines
    .all()
    .into_iter()
    .map(|engine| engine.name)
    .collect();
  // Duplicate registration keeps the original slot; order is registration order.
  assert_eq!(names, vec!["alpha", "beta"]);
  assert_eq!(
    service
      .engines
      .describe_engines()
      .get("alpha")
      .map(String::as_str),
    Some("second")
  );
  assert_eq!(
    service
      .engines
      .describe_engines()
      .get("beta")
      .map(String::as_str),
    Some("first")
  );
  assert_eq!(
    service.engines.feature("customFeature").map(|f| f.priority),
    Some(25)
  );
  assert_eq!(service.engines.features().len(), 1);
  // The replacement engine's callback is used.
  let request = EngineRequest::new("id", "https://example.test", fixture_config());
  let result = service.engines.scrape("alpha", request.clone()).await?;
  assert_eq!(result.html, "new-alpha");
  // all() did not evaluate enabled(); scrape() checked the engine's enabled
  // predicate once at call time.
  assert_eq!(enabled_calls.load(Ordering::SeqCst), 1);
  // Enabled is evaluated at call time.
  assert_eq!(service.engines.enabled().len(), 2);
  assert_eq!(enabled_calls.load(Ordering::SeqCst), 2);
  on.store(false, Ordering::SeqCst);
  let enabled_names: Vec<String> = service
    .engines
    .enabled()
    .into_iter()
    .map(|engine| engine.name)
    .collect();
  assert_eq!(enabled_names, vec!["beta"]);
  // get() returns disabled engines, scrape() refuses them.
  assert!(service.engines.get("alpha").is_some());
  assert!(service.engines.get("missing").is_none());
  assert!(service.engines.scrape("alpha", request).await.is_err());
  Ok(())
}

#[tokio::test]
async fn search_providers_query_supported_and_unsupported_sources_with_two_providers()
-> Result<(), Box<dyn std::error::Error>> {
  let on = Arc::new(AtomicBool::new(true));
  let calls = Arc::new(Mutex::new(Vec::new()));
  let service = create_service(
    ServiceConfig::new()
      .extension(
        Extension::new("first")
          .search_provider(search_provider(
            "web-only",
            20,
            vec![SearchKind::Web],
            Arc::clone(&on),
            Arc::clone(&calls),
            true,
          ))
          .search_provider(search_provider(
            "web-news",
            10,
            vec![SearchKind::Web, SearchKind::News],
            Arc::clone(&on),
            Arc::clone(&calls),
            true,
          )),
      )
      .extension(Extension::new("second").search_provider(search_provider(
        "web-only",
        30,
        vec![SearchKind::Web],
        Arc::clone(&on),
        Arc::clone(&calls),
        true,
      ))),
    CoreParts::new(Extension::new("core")),
  )?;
  // Duplicate provider replaced in place, priority re-sorts enabled().
  let all: Vec<String> = service
    .search_providers
    .all()
    .into_iter()
    .map(|provider| provider.name().to_string())
    .collect();
  assert_eq!(all, vec!["web-only", "web-news"]);
  let enabled: Vec<String> = service
    .search_providers
    .enabled()
    .into_iter()
    .map(|provider| provider.name().to_string())
    .collect();
  assert_eq!(enabled, vec!["web-only", "web-news"]);
  assert_eq!(
    service
      .search_providers
      .describe()
      .get("web-only")
      .map(|entry| entry.owner.as_str()),
    Some("second")
  );

  let options = firecrawl_server::service::SearchDispatchOptions::default();
  let web = service
    .search_providers
    .dispatch(SearchKind::Web, search_query(), options)
    .await;
  assert_eq!(web.provider.as_deref(), Some("web-only"));
  assert!(web.response.is_some());
  assert_eq!(web.attempted, vec!["web-only"]);

  calls.lock().map(|mut v| v.clear()).ok();
  let news = service
    .search_providers
    .dispatch(SearchKind::News, search_query(), options)
    .await;
  assert_eq!(news.provider.as_deref(), Some("web-news"));
  assert_eq!(news.attempted, vec!["web-news"]);
  assert_eq!(
    calls.lock().map(|v| v.clone()).unwrap_or_default(),
    vec!["web-news:News"]
  );

  calls.lock().map(|mut v| v.clear()).ok();
  let images = service
    .search_providers
    .dispatch(SearchKind::Images, search_query(), options)
    .await;
  assert!(images.response.is_none());
  assert!(images.attempted.is_empty());
  assert!(calls.lock().map(|v| v.is_empty()).unwrap_or(false));

  // Disabled providers are skipped; get() still returns them.
  on.store(false, Ordering::SeqCst);
  assert!(service.search_providers.enabled().is_empty());
  assert!(service.search_providers.get("web-only").is_some());
  let none = service
    .search_providers
    .dispatch(SearchKind::Web, search_query(), options)
    .await;
  assert!(none.response.is_none());
  Ok(())
}

#[test]
fn llm_providers_select_custom_model_and_fallback_when_provider_unavailable()
-> Result<(), Box<dyn std::error::Error>> {
  let state = Arc::new(Mutex::new(fixture_config()));
  if let Ok(mut config) = state.lock() {
    config.openai_api_key = Some("sk-test".into());
  }
  let state_for_providers = Arc::clone(&state);
  let core_providers = core_llm_providers_with(move || {
    state_for_providers
      .lock()
      .map(|config| config.clone())
      .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
  });
  let mut core_extension = Extension::new("core");
  for provider in core_providers {
    core_extension = core_extension.llm_provider(provider);
  }
  let service = create_service(
    ServiceConfig::new().extension(Extension::new("mine").llm_provider(LlmProvider::new(
      "acme",
      || true,
      |id, _| {
        Ok(LlmModel {
          provider: "acme".into(),
          model_id: format!("acme-{id}"),
          base_url: Some("https://acme.test/v1".into()),
          api_key: None,
          headers: BTreeMap::new(),
        })
      },
    ))),
    CoreParts::new(core_extension),
  )?;
  let names: Vec<String> = service
    .llm_providers
    .all()
    .into_iter()
    .map(|provider| provider.name().to_string())
    .collect();
  assert_eq!(names, vec!["openai", "ollama", "acme"]);
  assert_eq!(
    service
      .llm_providers
      .describe()
      .get("acme")
      .map(String::as_str),
    Some("mine")
  );
  assert_eq!(extraction_provider(&service.llm_providers), Some("openai"));
  assert_eq!(query_providers(&service.llm_providers), vec!["openai"]);

  // Custom provider selected explicitly, MODEL_NAME override applied.
  let mut config = fixture_config();
  config.model_name = Some("override".into());
  let model = get_model_with_config(
    &service.llm_providers,
    &config,
    "base",
    Some("acme"),
    &LlmModelOptions::default(),
  )?;
  assert_eq!(model.provider, "acme");
  assert_eq!(model.model_id, "acme-override");
  // Default provider follows config (openai when OLLAMA_BASE_URL unset).
  let default_model = get_model_with_config(
    &service.llm_providers,
    &config,
    "gpt-4o",
    None,
    &LlmModelOptions::default(),
  )?;
  assert_eq!(default_model.provider, "openai");

  // Unavailable provider: openai gets disabled at call time, ollama enabled;
  // fallback helpers pick ollama and selecting openai is refused.
  if let Ok(mut config) = state.lock() {
    config.openai_api_key = None;
    config.openai_base_url = None;
    config.ollama_base_url = Some("http://localhost:11434".into());
  }
  assert_eq!(extraction_provider(&service.llm_providers), Some("ollama"));
  assert_eq!(query_providers(&service.llm_providers), vec!["ollama"]);
  let mut config = fixture_config();
  config.ollama_base_url = Some("http://localhost:11434".into());
  let fallback_model = get_model_with_config(
    &service.llm_providers,
    &config,
    "llama3",
    None,
    &LlmModelOptions::default(),
  )?;
  assert_eq!(fallback_model.provider, "ollama");
  let refused = get_model_with_config(
    &service.llm_providers,
    &config,
    "gpt-4o",
    Some("openai"),
    &LlmModelOptions::default(),
  )
  .err()
  .map(|error| error.to_string())
  .unwrap_or_default();
  assert_eq!(refused, "LLM provider \"openai\" is not configured.");
  let missing = get_model_with_config(
    &service.llm_providers,
    &config,
    "m",
    Some("missing"),
    &LlmModelOptions::default(),
  )
  .err()
  .map(|error| error.to_string())
  .unwrap_or_default();
  assert_eq!(missing, "LLM provider \"missing\" is not registered");
  Ok(())
}

#[test]
fn request_translation_compares_omitted_and_explicit_scrape_and_search_options()
-> Result<(), Box<dyn std::error::Error>> {
  let service = create_service(
    ServiceConfig::new().extension(
      Extension::new("mine").request(
        RequestContributions::new()
          .field("search", "customSearchFlag")
          .field("scrape", "customScrapeFlag")
          .rule("implied-mobile", |body, kind| {
            if kind == RequestKind::Scrape
              && body
                .get("customScrapeFlag")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
              && let Some(map) = body.as_object_mut()
            {
              map.insert("mobile".into(), serde_json::json!(true));
            }
            Ok(())
          }),
      ),
    ),
    core_parts(),
  )?;

  // Omitted scrape options resolve to defaults.
  let omitted_scrape = translate_request(
    RequestKind::Scrape,
    &serde_json::json!({ "url": "https://example.test" }),
    &service.requests,
  )?;
  let TranslatedRequest::Scrape(omitted) = omitted_scrape else {
    return Err("expected scrape translation".into());
  };
  assert_eq!(omitted.url, "https://example.test");
  assert_eq!(omitted.options.formats.len(), 1);
  assert_eq!(
    omitted.options.formats.first().map(|format| format.kind()),
    Some("markdown")
  );
  assert!(omitted.options.only_main_content);
  assert!(!omitted.options.mobile);
  assert!(!omitted.zero_data_retention);
  assert!(omitted.explicit_keys.contains("url"));
  assert!(!omitted.explicit_keys.contains("formats"));
  assert!(!omitted.explicit_keys.contains("onlyMainContent"));

  // Explicit scrape options are kept and the rule contributes an implied
  // default plus the contributed field is preserved.
  let explicit_scrape = translate_request(
    RequestKind::Scrape,
    &serde_json::json!({
      "url": "https://example.test",
      "formats": ["html"],
      "onlyMainContent": false,
      "zeroDataRetention": true,
      "customScrapeFlag": true
    }),
    &service.requests,
  )?;
  let TranslatedRequest::Scrape(explicit) = explicit_scrape else {
    return Err("expected scrape translation".into());
  };
  assert_eq!(
    explicit.options.formats.first().map(|format| format.kind()),
    Some("html")
  );
  assert!(!explicit.options.only_main_content);
  assert!(explicit.options.mobile);
  assert!(explicit.zero_data_retention);
  assert_eq!(
    explicit.extra.get("customScrapeFlag"),
    Some(&serde_json::json!(true))
  );
  assert!(explicit.explicit_keys.contains("formats"));
  assert!(explicit.explicit_keys.contains("customScrapeFlag"));
  // The rule's implied default is not reported as caller-explicit.
  assert!(!explicit.explicit_keys.contains("mobile"));

  // Omitted search options resolve to the canonical service-level defaults.
  let omitted_search = translate_request(
    RequestKind::Search,
    &serde_json::json!({ "query": "rust" }),
    &service.requests,
  )?;
  let TranslatedRequest::Search(omitted) = omitted_search else {
    return Err("expected search translation".into());
  };
  assert_eq!(omitted.request.query, "rust");
  assert_eq!(omitted.request.limit, 10);
  assert_eq!(omitted.request.sources.len(), 1);
  assert!(matches!(
    omitted.request.sources.first(),
    Some(firecrawl_search::SearchSource::Web { .. })
  ));
  assert_eq!(omitted.request.lang, "en");
  assert_eq!(omitted.request.timeout, 60_000);
  assert!(omitted.request.scrape_options.is_none());
  assert!(!omitted.explicit_keys.contains("limit"));

  let explicit_search = translate_request(
    RequestKind::Search,
    &serde_json::json!({
      "query": "rust",
      "limit": 3,
      "sources": ["web", "news"],
      "timeout": 12000,
      "customSearchFlag": "kept",
      "scrapeOptions": { "formats": ["markdown"], "onlyMainContent": false }
    }),
    &service.requests,
  )?;
  let TranslatedRequest::Search(explicit) = explicit_search else {
    return Err("expected search translation".into());
  };
  assert_eq!(explicit.request.limit, 3);
  assert_eq!(explicit.request.sources.len(), 2);
  assert_eq!(explicit.request.timeout, 12_000);
  assert!(
    explicit
      .request
      .scrape_options
      .as_ref()
      .is_some_and(|options| !options.only_main_content)
  );
  assert_eq!(
    explicit.extra.get("customSearchFlag"),
    Some(&serde_json::json!("kept"))
  );
  assert!(explicit.explicit_keys.contains("limit"));
  assert!(explicit.explicit_keys.contains("scrapeOptions"));

  // Unknown keys and missing required fields are rejected.
  let unknown = translate_request(
    RequestKind::Scrape,
    &serde_json::json!({ "url": "https://example.test", "bogus": 1 }),
    &service.requests,
  );
  assert!(unknown.is_err());
  let missing = translate_request(
    RequestKind::Scrape,
    &serde_json::json!({}),
    &service.requests,
  );
  assert!(missing.is_err());
  Ok(())
}
