//! Search provider registry, ported from
//! `apps/api/src/service/search-providers.ts`, with per-source dispatch
//! matching `apps/api/src/search/v2/index.ts`.
//!
//! Extensions register search providers; a later provider of the same name
//! replaces an earlier one while keeping the replaced provider's registration
//! slot. `enabled()` is evaluated at call time and the enabled list is sorted
//! by priority descending with registration order breaking ties. The
//! built-in providers are SearXNG (priority 50, enabled when
//! `SEARXNG_ENDPOINT` is set) and DuckDuckGo (priority 0, always enabled).
//!
//! Each provider also declares which search sources (web, news, images) it
//! handles, so a query for an unsupported source skips that provider and
//! moves on to the next eligible one.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub use firecrawl_search::{SearchKind, SearchQuery};
use firecrawl_search::{SearchRequest, SearchResponse, SearchSource, WebSearchResult};
use firecrawl_types::Config;

/// Boxed future returned by a search provider.
pub type SearchFuture<'a> = Pin<Box<dyn Future<Output = Option<SearchResponse>> + Send + 'a>>;

type SearchFn = Arc<dyn Fn(SearchKind, SearchQuery) -> SearchFuture<'static> + Send + Sync>;
type EnabledFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// A search provider registered on the service.
#[derive(Clone)]
pub struct SearchProvider {
  name: String,
  priority: i32,
  supports_us_only: bool,
  supports_zdr: bool,
  supports_anon: bool,
  enabled: EnabledFn,
  sources: Vec<SearchKind>,
  search: SearchFn,
}

impl fmt::Debug for SearchProvider {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SearchProvider")
      .field("name", &self.name)
      .field("priority", &self.priority)
      .field("sources", &self.sources)
      .field("supports_us_only", &self.supports_us_only)
      .field("supports_zdr", &self.supports_zdr)
      .field("supports_anon", &self.supports_anon)
      .finish()
  }
}

impl SearchProvider {
  /// Builds a provider from closures. `sources` lists the search sources the
  /// provider handles.
  pub fn new<F, Fut>(
    name: impl Into<String>,
    priority: i32,
    sources: Vec<SearchKind>,
    search: F,
  ) -> Self
  where
    F: Fn(SearchKind, SearchQuery) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<SearchResponse>> + Send + 'static,
  {
    Self {
      name: name.into(),
      priority,
      supports_us_only: false,
      supports_zdr: false,
      supports_anon: false,
      enabled: Arc::new(|| true),
      sources,
      search: Arc::new(move |source, query| Box::pin(search(source, query))),
    }
  }

  /// Sets the deployment-enabled predicate, evaluated at call time.
  pub fn enabled(mut self, enabled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
    self.enabled = Arc::new(enabled);
    self
  }

  pub fn supports_us_only(mut self) -> Self {
    self.supports_us_only = true;
    self
  }

  pub fn supports_zdr(mut self) -> Self {
    self.supports_zdr = true;
    self
  }

  pub fn supports_anon(mut self) -> Self {
    self.supports_anon = true;
    self
  }

  pub fn name(&self) -> &str {
    &self.name
  }

  pub fn priority(&self) -> i32 {
    self.priority
  }

  pub fn supports_us_only_flag(&self) -> bool {
    self.supports_us_only
  }

  pub fn supports_zdr_flag(&self) -> bool {
    self.supports_zdr
  }

  pub fn supports_anon_flag(&self) -> bool {
    self.supports_anon
  }

  pub fn is_enabled(&self) -> bool {
    (self.enabled)()
  }

  /// Whether this provider handles `source`.
  pub fn supports_source(&self, source: SearchKind) -> bool {
    self.sources.contains(&source)
  }

  pub fn sources(&self) -> &[SearchKind] {
    &self.sources
  }

  /// Runs a query for `source`. `None` lets the dispatcher try the next
  /// enabled provider.
  pub async fn search(&self, source: SearchKind, query: SearchQuery) -> Option<SearchResponse> {
    (self.search)(source, query).await
  }

  /// The provider's search closure, boxed with a `'static` lifetime.
  pub fn search_future(&self, source: SearchKind, query: SearchQuery) -> SearchFuture<'static> {
    (self.search)(source, query)
  }
}

/// Why a search dispatch could not run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SearchDispatchError {
  #[error("Search is not available for teams restricted to US-only processing on this deployment.")]
  UsOnlyUnavailable,
  #[error("Search is not available for the requested enterprise mode on this deployment.")]
  ModeUnavailable,
}

/// Options that filter providers by deployment mode, mirroring the checks in
/// `search/v2/index.ts`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchDispatchOptions {
  pub us_only: bool,
  pub zdr: bool,
  pub anon: bool,
}

/// Outcome of one provider dispatch: the answering provider and response,
/// the providers attempted, and a refusal when no eligible provider exists.
#[derive(Debug, Clone, Default)]
pub struct SearchDispatchOutcome {
  pub provider: Option<String>,
  pub response: Option<SearchResponse>,
  pub attempted: Vec<String>,
  pub error: Option<SearchDispatchError>,
}

/// Description of a registered search provider in `ServiceDescription`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedSearchProvider {
  pub owner: String,
  pub priority: i32,
}

/// One extension's search provider contributions.
#[derive(Debug, Clone, Default)]
pub struct SearchProviderSource {
  pub owner: String,
  pub search_providers: Vec<SearchProvider>,
}

#[derive(Clone)]
struct RegisteredProvider {
  owner: String,
  provider: SearchProvider,
}

/// The search providers registered on a service.
#[derive(Clone)]
pub struct SearchProviderRegistry {
  order: Arc<Vec<String>>,
  providers: Arc<BTreeMap<String, RegisteredProvider>>,
  described: Arc<BTreeMap<String, DescribedSearchProvider>>,
}

impl fmt::Debug for SearchProviderRegistry {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SearchProviderRegistry")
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

impl SearchProviderRegistry {
  /// Builds the registry from extension sources in registration order. A
  /// later registration of the same provider name replaces the earlier one
  /// while keeping its registration slot.
  pub fn build(sources: Vec<SearchProviderSource>) -> Result<Self, String> {
    let mut order: Vec<String> = Vec::new();
    let mut providers: BTreeMap<String, RegisteredProvider> = BTreeMap::new();
    for source in sources {
      for provider in source.search_providers {
        if provider.name.trim().is_empty() {
          return Err("Search provider name must be a non-empty string".to_string());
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
      .map(|(name, entry)| {
        (
          name.clone(),
          DescribedSearchProvider {
            owner: entry.owner.clone(),
            priority: entry.provider.priority,
          },
        )
      })
      .collect();
    Ok(Self {
      order: Arc::new(order),
      providers: Arc::new(providers),
      described: Arc::new(described),
    })
  }

  /// Every registered provider in registration order, without calling
  /// `enabled()`.
  pub fn all(&self) -> Vec<SearchProvider> {
    self
      .order
      .iter()
      .filter_map(|name| self.providers.get(name).map(|entry| entry.provider.clone()))
      .collect()
  }

  /// Providers whose `enabled()` returns true at call time, sorted by
  /// priority descending with registration order breaking ties.
  pub fn enabled(&self) -> Vec<SearchProvider> {
    let mut indexed: Vec<(usize, SearchProvider)> = self
      .all()
      .into_iter()
      .enumerate()
      .filter(|(_, provider)| provider.is_enabled())
      .collect();
    indexed.sort_by(|a, b| b.1.priority.cmp(&a.1.priority).then_with(|| a.0.cmp(&b.0)));
    indexed.into_iter().map(|(_, provider)| provider).collect()
  }

  /// The registered provider for `name`, whether currently enabled or not.
  pub fn get(&self, name: &str) -> Option<SearchProvider> {
    self.providers.get(name).map(|entry| entry.provider.clone())
  }

  pub fn describe(&self) -> BTreeMap<String, DescribedSearchProvider> {
    (*self.described).clone()
  }

  /// Dispatches a query for `source` through eligible providers in priority
  /// order. Providers that do not support `source` are skipped without being
  /// called; a provider returning `None` falls through to the next one.
  pub async fn dispatch(
    &self,
    source: SearchKind,
    query: SearchQuery,
    options: SearchDispatchOptions,
  ) -> SearchDispatchOutcome {
    let enabled = self.enabled();
    let us_providers: Vec<SearchProvider> = if options.us_only {
      enabled
        .into_iter()
        .filter(|provider| provider.supports_us_only)
        .collect()
    } else {
      enabled
    };
    if options.us_only && us_providers.is_empty() {
      return SearchDispatchOutcome {
        error: Some(SearchDispatchError::UsOnlyUnavailable),
        ..SearchDispatchOutcome::default()
      };
    }
    let providers: Vec<SearchProvider> = us_providers
      .into_iter()
      .filter(|provider| {
        (!options.zdr || provider.supports_zdr) && (!options.anon || provider.supports_anon)
      })
      .collect();
    if (options.zdr || options.anon) && providers.is_empty() {
      return SearchDispatchOutcome {
        error: Some(SearchDispatchError::ModeUnavailable),
        ..SearchDispatchOutcome::default()
      };
    }
    let mut outcome = SearchDispatchOutcome::default();
    for provider in providers {
      if !provider.supports_source(source) {
        continue;
      }
      outcome.attempted.push(provider.name.clone());
      if let Some(response) = provider.search(source, query.clone()).await {
        outcome.provider = Some(provider.name.clone());
        outcome.response = Some(response);
        return outcome;
      }
    }
    outcome
  }
}

fn builtin_search(source: SearchKind, query: SearchQuery) -> SearchFuture<'static> {
  Box::pin(async move {
    if matches!(source, SearchKind::Papers) {
      return Some(SearchResponse::default());
    }
    let config = Config::from_env();
    let source_entry = match source {
      SearchKind::Web => SearchSource::Web {
        tbs: query.tbs.clone(),
        filter: query.filter.clone(),
        lang: query.lang.clone(),
        country: query.country.clone(),
        location: query.location.clone(),
      },
      SearchKind::Images => SearchSource::Images,
      SearchKind::News => SearchSource::News {
        tbs: query.tbs.clone(),
        lang: query.lang.clone(),
        country: query.country.clone(),
        location: query.location.clone(),
      },
      SearchKind::Papers => unreachable!("papers returned above"),
    };
    let request = SearchRequest {
      query: query.query.clone(),
      limit: query.num_results,
      tbs: query.tbs.clone(),
      filter: query.filter.clone(),
      sources: vec![source_entry],
      lang: query.lang.clone().unwrap_or_else(|| "en".to_string()),
      safe: query.safe,
      country: query.country.clone(),
      location: query.location.clone(),
      timeout: query.timeout,
      include_domains: if query.include_domains.is_empty() {
        None
      } else {
        Some(query.include_domains.clone())
      },
      exclude_domains: if query.exclude_domains.is_empty() {
        None
      } else {
        Some(query.exclude_domains.clone())
      },
      ..SearchRequest::default()
    };
    firecrawl_search::search(&config, &request).await.ok()
  })
}

/// Built-in search providers registered by `core_parts()`, in default
/// priority order.
pub fn core_search_providers() -> Vec<SearchProvider> {
  let searxng = SearchProvider::new(
    "searxng",
    50,
    vec![SearchKind::Web, SearchKind::Images, SearchKind::News],
    builtin_search,
  )
  .enabled(|| {
    Config::from_env()
      .searxng_endpoint
      .as_deref()
      .is_some_and(|value| !value.trim().is_empty())
  });
  let duckduckgo = SearchProvider::new("duckduckgo", 0, vec![SearchKind::Web], builtin_search);
  vec![searxng, duckduckgo]
}

/// Builds a tiny search response with one web result, for provider fixtures.
pub fn web_response(url: &str, title: &str) -> SearchResponse {
  SearchResponse::with_web(vec![WebSearchResult {
    url: url.to_string(),
    title: title.to_string(),
    description: String::new(),
    position: None,
    category: None,
    markdown: None,
    html: None,
    raw_html: None,
    links: None,
    screenshot: None,
    metadata: None,
    answer: None,
    highlights: None,
  }])
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

  fn query() -> SearchQuery {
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

  fn provider(
    name: &'static str,
    priority: i32,
    sources: Vec<SearchKind>,
    enabled: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<String>>>,
    answer: bool,
  ) -> SearchProvider {
    let label = name.to_string();
    SearchProvider::new(name, priority, sources, move |source, _query| {
      let calls = Arc::clone(&calls);
      let label = label.clone();
      async move {
        calls
          .lock()
          .map(|mut v| v.push(format!("{label}:{source:?}")))
          .ok();
        if answer {
          Some(web_response(&format!("https://{label}.test"), &label))
        } else {
          None
        }
      }
    })
    .enabled(move || enabled.load(Ordering::SeqCst))
  }

  #[tokio::test]
  async fn enabled_sorts_by_priority_and_breaks_ties_by_registration_order() {
    let on = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = SearchProviderRegistry::build(vec![SearchProviderSource {
      owner: "core".into(),
      search_providers: vec![
        provider(
          "low",
          0,
          vec![SearchKind::Web],
          Arc::clone(&on),
          Arc::clone(&calls),
          true,
        ),
        provider(
          "high-a",
          50,
          vec![SearchKind::Web],
          Arc::clone(&on),
          Arc::clone(&calls),
          true,
        ),
        provider(
          "high-b",
          50,
          vec![SearchKind::Web],
          Arc::clone(&on),
          Arc::clone(&calls),
          true,
        ),
      ],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let all: Vec<String> = registry
      .all()
      .into_iter()
      .map(|p| p.name().to_string())
      .collect();
    assert_eq!(all, vec!["low", "high-a", "high-b"]);
    let enabled: Vec<String> = registry
      .enabled()
      .into_iter()
      .map(|p| p.name().to_string())
      .collect();
    assert_eq!(enabled, vec!["high-a", "high-b", "low"]);
    // enabled() does not invoke search.
    assert!(calls.lock().map(|v| v.is_empty()).unwrap_or(false));
    assert!(registry.get("low").is_some());
    assert!(registry.get("missing").is_none());
  }

  #[test]
  fn duplicate_replaces_in_place_and_keeps_slot_and_updates_owner() {
    let on = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = SearchProviderRegistry::build(vec![
      SearchProviderSource {
        owner: "core".into(),
        search_providers: vec![
          provider(
            "alpha",
            10,
            vec![SearchKind::Web],
            Arc::clone(&on),
            Arc::clone(&calls),
            true,
          ),
          provider(
            "beta",
            20,
            vec![SearchKind::Web],
            Arc::clone(&on),
            Arc::clone(&calls),
            true,
          ),
        ],
      },
      SearchProviderSource {
        owner: "mine".into(),
        search_providers: vec![provider(
          "alpha",
          30,
          vec![SearchKind::Web],
          Arc::clone(&on),
          Arc::clone(&calls),
          true,
        )],
      },
    ])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let all: Vec<String> = registry
      .all()
      .into_iter()
      .map(|p| p.name().to_string())
      .collect();
    assert_eq!(all, vec!["alpha", "beta"]);
    let enabled: Vec<String> = registry
      .enabled()
      .into_iter()
      .map(|p| p.name().to_string())
      .collect();
    assert_eq!(enabled, vec!["alpha", "beta"]);
    let described = registry.describe();
    assert_eq!(
      described.get("alpha"),
      Some(&DescribedSearchProvider {
        owner: "mine".into(),
        priority: 30
      })
    );
    assert_eq!(
      described.get("beta"),
      Some(&DescribedSearchProvider {
        owner: "core".into(),
        priority: 20
      })
    );
  }

  #[test]
  fn rejects_blank_provider_names() {
    let on = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let result = SearchProviderRegistry::build(vec![SearchProviderSource {
      owner: "bad".into(),
      search_providers: vec![provider("  ", 1, vec![SearchKind::Web], on, calls, true)],
    }]);
    assert!(result.is_err());
  }

  #[tokio::test]
  async fn dispatch_queries_supported_sources_and_skips_unsupported_ones_with_two_providers() {
    let on = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(Mutex::new(Vec::new()));
    // Provider A (higher priority) handles web only and answers. Provider B
    // handles web and news and answers; it is the only one for news. Neither
    // handles images.
    let registry = SearchProviderRegistry::build(vec![SearchProviderSource {
      owner: "mine".into(),
      search_providers: vec![
        provider(
          "a",
          20,
          vec![SearchKind::Web],
          Arc::clone(&on),
          Arc::clone(&calls),
          true,
        ),
        provider(
          "b",
          10,
          vec![SearchKind::Web, SearchKind::News],
          Arc::clone(&on),
          Arc::clone(&calls),
          true,
        ),
      ],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };

    let web = registry
      .dispatch(SearchKind::Web, query(), SearchDispatchOptions::default())
      .await;
    assert_eq!(web.provider.as_deref(), Some("a"));
    assert!(web.response.is_some());
    assert_eq!(web.attempted, vec!["a"]);

    calls.lock().map(|mut v| v.clear()).ok();
    let news = registry
      .dispatch(SearchKind::News, query(), SearchDispatchOptions::default())
      .await;
    assert_eq!(news.provider.as_deref(), Some("b"));
    assert_eq!(news.attempted, vec!["b"]);
    assert_eq!(
      calls.lock().map(|v| v.clone()).unwrap_or_default(),
      vec!["b:News"]
    );

    calls.lock().map(|mut v| v.clear()).ok();
    let images = registry
      .dispatch(
        SearchKind::Images,
        query(),
        SearchDispatchOptions::default(),
      )
      .await;
    assert!(images.response.is_none());
    assert!(images.provider.is_none());
    assert!(images.attempted.is_empty());
    assert!(calls.lock().map(|v| v.is_empty()).unwrap_or(false));
  }

  #[tokio::test]
  async fn dispatch_falls_through_when_provider_returns_none_and_respects_modes() {
    let on = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = SearchProviderRegistry::build(vec![SearchProviderSource {
      owner: "mine".into(),
      search_providers: vec![
        provider(
          "empty",
          20,
          vec![SearchKind::Web],
          Arc::clone(&on),
          Arc::clone(&calls),
          false,
        ),
        provider(
          "answer",
          10,
          vec![SearchKind::Web],
          Arc::clone(&on),
          Arc::clone(&calls),
          true,
        )
        .supports_us_only()
        .supports_zdr(),
      ],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let outcome = registry
      .dispatch(SearchKind::Web, query(), SearchDispatchOptions::default())
      .await;
    assert_eq!(outcome.provider.as_deref(), Some("answer"));
    assert_eq!(outcome.attempted, vec!["empty", "answer"]);

    let us = registry
      .dispatch(
        SearchKind::Web,
        query(),
        SearchDispatchOptions {
          us_only: true,
          ..SearchDispatchOptions::default()
        },
      )
      .await;
    assert_eq!(us.provider.as_deref(), Some("answer"));

    let zdr_missing = registry
      .dispatch(
        SearchKind::Web,
        query(),
        SearchDispatchOptions {
          zdr: true,
          anon: true,
          ..SearchDispatchOptions::default()
        },
      )
      .await;
    assert_eq!(
      zdr_missing.error,
      Some(SearchDispatchError::ModeUnavailable)
    );

    let disabled = Arc::new(AtomicBool::new(false));
    let only_disabled = SearchProviderRegistry::build(vec![SearchProviderSource {
      owner: "mine".into(),
      search_providers: vec![provider(
        "off",
        1,
        vec![SearchKind::Web],
        disabled,
        Arc::clone(&calls),
        true,
      )],
    }])
    .ok();
    if let Some(only_disabled) = only_disabled {
      let none = only_disabled
        .dispatch(
          SearchKind::Web,
          query(),
          SearchDispatchOptions {
            us_only: true,
            ..SearchDispatchOptions::default()
          },
        )
        .await;
      assert_eq!(none.error, Some(SearchDispatchError::UsOnlyUnavailable));
    }
  }

  #[test]
  fn core_search_providers_match_upstream_metadata() {
    let providers = core_search_providers();
    let names: Vec<&str> = providers.iter().map(|p| p.name()).collect();
    assert_eq!(names, vec!["searxng", "duckduckgo"]);
    assert_eq!(providers.first().map(|p| p.priority()), Some(50));
    assert!(
      providers
        .last()
        .is_some_and(|p| p.priority() == 0 && p.is_enabled())
    );
    assert!(
      providers
        .last()
        .is_some_and(|p| p.supports_source(SearchKind::Web))
    );
    assert!(
      providers
        .first()
        .is_some_and(|p| p.supports_source(SearchKind::News))
    );
    let _ = AtomicUsize::new(0);
  }
}
