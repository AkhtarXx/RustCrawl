//! The self-hosted search path, ported from the v2 pipeline of the original:
//! `controllers/v2/search.ts` → `search/execute.ts` → `search/v2/index.ts`
//! (the provider dispatch) → `search/v2/searxng.ts` (the SearXNG backend)
//! and `search/v2/ddgsearch.ts` (the DuckDuckGo backend), with the query
//! building of `lib/search-query-builder.ts` and the operator enforcement
//! of `search/operators.ts`.
//!
//! The provider registry mirrors `service/search-providers.ts` and
//! `search/providers.ts` exactly: SearXNG (priority 50, enabled iff
//! `SEARXNG_ENDPOINT` is set) is preferred, and DuckDuckGo (priority 0,
//! enabled: () => true) is the always-on fallback — so search works with
//! no configuration at all, and a configured-but-empty SearXNG falls
//! through to DuckDuckGo like upstream.
//!
//! Per-result scraping (`search/scrape.ts`, run when the request carries
//! `scrapeOptions.formats`) is **not wired up**: this crate returns the plain
//! result list, which is exactly what the original returns when
//! `scrapeOptions` is absent. Billing, enterprise modes, US-only routing and
//! extension-service hooks are also out of scope for the self-hosted path.

use std::borrow::Cow;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use firecrawl_telemetry::{SearchOutcome, record_search_provider_call};
use firecrawl_types::{Config, ScrapeFailure};

mod ddg;
pub mod operators;
pub mod plan;
pub mod providers;
pub mod query;
pub mod request;
pub mod response;
mod searxng;

pub use operators::{
  OperatorPlan, QueryOperators, matches_domains, matches_query_operators, parse_query_operators,
  plan_operator_query, site_hostnames,
};
pub use query::{
  CategoryMap, CategoryOption, DEFAULT_RESEARCH_SITES, DomainFilterOptions, QueryBuilderResult,
  build_search_query, get_category_from_url, has_category,
};
pub use request::{SearchCategory, SearchRequest, SearchSource};
pub use response::{
  ImageSearchResult, NewsSearchResult, PaperSearchResult, SearchResponse, WebSearchResult,
};

use ddg::{DdgOptions, ddg_search};
pub use searxng::SearchKind;
use searxng::{
  SearxngOptions, SearxngQuery, in_date_range, result_key, searxng_search, searxng_search_legacy,
};

/// Runs one v2 search request through the provider chain.
///
/// Ported from the `searchController` → `executeSearch` chain. Returns the
/// `data` payload of the v2 response envelope: `{ web: [...] }` when a
/// backend answered, `{}` when none did, and an empty `web` array when
/// results came back but operator filtering dropped them all.
pub async fn search(
  config: &Config,
  request: &SearchRequest,
) -> Result<SearchResponse, ScrapeFailure> {
  let Some(request) = planned_search_request(request).await else {
    return Ok(SearchResponse::default());
  };
  Ok(
    execute_search(&request, |query| {
      provider_dispatch(config, query, &request.sources, None)
    })
    .await,
  )
}

/// Like [`search`], but consults `source_dispatch` for each requested source
/// before the built-in provider dispatch. Returning `Some(response)` serves
/// that source; returning `None` falls back to the built-in providers
/// (SearXNG, DuckDuckGo and `firecrawl_search::providers` contributions).
///
/// The embedding service uses this to route `/v2/search` through its installed
/// `SearchProviderRegistry` while keeping the built-in dispatch as fallback.
pub async fn search_with_source_dispatch<F, Fut>(
  config: &Config,
  request: &SearchRequest,
  source_dispatch: F,
) -> Result<SearchResponse, ScrapeFailure>
where
  F: Fn(SearchKind, SearchQuery) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = Option<SearchResponse>> + Send + 'static,
{
  let Some(request) = planned_search_request(request).await else {
    return Ok(SearchResponse::default());
  };
  let dispatcher_closure = move |kind: SearchKind, query: SearchQuery| -> SourceDispatchFuture {
    Box::pin(source_dispatch(kind, query))
  };
  let dispatcher: &SourceDispatcher = &dispatcher_closure;
  Ok(
    execute_search(&request, |query| {
      provider_dispatch(config, query, &request.sources, Some(dispatcher))
    })
    .await,
  )
}

/// Applies the search plan hook and the request timeout budget exactly as the
/// public search entry points do.
async fn planned_search_request(request: &SearchRequest) -> Option<Cow<'_, SearchRequest>> {
  let started = Instant::now();
  let budget = Duration::from_millis(request.timeout);
  let Ok(planned) = tokio::time::timeout(budget, plan::current(request)).await else {
    return None;
  };
  let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
  let remaining = request.timeout.saturating_sub(elapsed_ms);
  if remaining == 0 {
    return None;
  }
  let mut planned = planned;
  let request = if planned.is_some() || elapsed_ms > 0 {
    let mut next = planned.take().unwrap_or_else(|| request.clone());
    next.timeout = remaining;
    Cow::Owned(next)
  } else {
    Cow::Borrowed(request)
  };
  Some(request)
}

/// Applies the contributed-provider result filtering (`filterWebByDomains`,
/// local date bounds and the empty-result fallthrough) to a response returned
/// by an external provider dispatcher. `None` means the response produced no
/// eligible results for `kind` and dispatch should keep falling through.
pub fn filter_contributed_response(
  response: SearchResponse,
  query: &SearchQuery,
  kind: SearchKind,
) -> Option<SearchResponse> {
  contributed_result(response, query, kind)
}

/// The query handed to the search dispatch, porting the fields of
/// `SearchQuery` from `service/search-providers.ts` that the self-hosted
/// path uses.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchQuery {
  pub query: String,
  pub num_results: u32,
  pub tbs: Option<String>,
  pub filter: Option<String>,
  pub lang: Option<String>,
  pub country: Option<String>,
  pub location: Option<String>,
  pub safe: Option<bool>,
  pub timeout: u64,
  pub include_domains: Vec<String>,
  pub exclude_domains: Vec<String>,
  /// `SearchQuery.legacy`: v0/v1 providers return the raw web result list.
  pub legacy: bool,
  /// `SearchQuery.page`: 1-based start page for providers that paginate.
  pub page: Option<u32>,
}

type SourceDispatchFuture = Pin<Box<dyn Future<Output = Option<SearchResponse>> + Send>>;
type SourceDispatcher = dyn Fn(SearchKind, SearchQuery) -> SourceDispatchFuture + Send + Sync;

/// Dispatches one source through the external dispatcher when it answers,
/// otherwise through the built-in provider dispatch.
async fn dispatch_source_with(
  config: &Config,
  query: &SearchQuery,
  kind: SearchKind,
  source_dispatch: Option<&SourceDispatcher>,
) -> SearchResponse {
  if let Some(dispatch) = source_dispatch
    && let Some(response) = dispatch(kind, query.clone()).await
  {
    return response;
  }
  dispatch_source(config, query, kind).await
}

/// The provider dispatch, ported from `search/v2/index.ts` with the two
/// built-in providers of `search/providers.ts` in `coreSearchProviderSpecs`
/// order: searxng (priority 50, enabled iff `SEARXNG_ENDPOINT`) before
/// duckduckgo (priority 0, `enabled: () => true`). A provider that yields
/// no results lets the next one run; backend errors never surface because
/// the original's try/catch answers with an empty response and both
/// backends already swallow their own errors the same way.
async fn provider_dispatch(
  config: &Config,
  query: SearchQuery,
  sources: &[SearchSource],
  source_dispatch: Option<&SourceDispatcher>,
) -> SearchResponse {
  let web = async {
    if !sources
      .iter()
      .any(|source| matches!(source, SearchSource::Web { .. }))
    {
      return None;
    }
    dispatch_source_with(config, &query, SearchKind::Web, source_dispatch)
      .await
      .web
  };
  let images = async {
    if !sources
      .iter()
      .any(|source| matches!(source, SearchSource::Images))
    {
      return None;
    }
    Some(
      dispatch_source_with(config, &query, SearchKind::Images, source_dispatch)
        .await
        .images
        .unwrap_or_default(),
    )
  };
  let news = async {
    if !sources
      .iter()
      .any(|source| matches!(source, SearchSource::News { .. }))
    {
      return None;
    }
    Some(
      dispatch_source_with(config, &query, SearchKind::News, source_dispatch)
        .await
        .news
        .unwrap_or_default(),
    )
  };
  let papers = async {
    if !sources
      .iter()
      .any(|source| matches!(source, SearchSource::Papers))
    {
      return None;
    }
    Some(
      dispatch_source_with(config, &query, SearchKind::Papers, source_dispatch)
        .await
        .papers
        .unwrap_or_default(),
    )
  };
  let (web, images, news, papers) = tokio::join!(web, images, news, papers);
  SearchResponse {
    web,
    images,
    news,
    papers,
    ..Default::default()
  }
}

/// The `outcomeOf` helper of `lib/search-metrics.ts`: `null` (a provider that
/// yielded nothing so the next one is tried) is `skipped`; a non-null answer
/// with any non-empty array group is `served`; otherwise `empty`.
fn provider_outcome(response: Option<&SearchResponse>) -> SearchOutcome {
  let Some(response) = response else {
    return SearchOutcome::Skipped;
  };
  let has_results = [
    response
      .tools
      .as_ref()
      .is_some_and(|items| !items.is_empty()),
    response
      .skills
      .as_ref()
      .is_some_and(|items| !items.is_empty()),
    response.web.as_ref().is_some_and(|items| !items.is_empty()),
    response
      .images
      .as_ref()
      .is_some_and(|items| !items.is_empty()),
    response
      .news
      .as_ref()
      .is_some_and(|items| !items.is_empty()),
    response
      .papers
      .as_ref()
      .is_some_and(|items| !items.is_empty()),
  ]
  .into_iter()
  .any(|group| group);
  if has_results {
    SearchOutcome::Served
  } else {
    SearchOutcome::Empty
  }
}

/// Public outcome mapping for provider attempts outside the built-in dispatch
/// (embedding service providers), matching `outcomeOf` in `search-metrics.ts`.
pub fn search_outcome(response: Option<&SearchResponse>) -> SearchOutcome {
  provider_outcome(response)
}

/// Counts one provider attempt under its registered name, like
/// `searchWithProvider` in `search-metrics.ts`. Fixed labels only — never the
/// query or request options.
fn record_provider_attempt(provider: &str, response: Option<&SearchResponse>) {
  record_search_provider_call(provider, provider_outcome(response));
}

async fn dispatch_source(config: &Config, query: &SearchQuery, kind: SearchKind) -> SearchResponse {
  let started = Instant::now();
  let budget = Duration::from_millis(query.timeout);
  let mut contributed = providers::enabled(kind).into_iter().peekable();
  let dated = query
    .tbs
    .as_deref()
    .is_some_and(|value| value.starts_with("cdr:1,"));
  let mut searxng = !matches!(kind, SearchKind::Papers);
  let mut ddg = matches!(kind, SearchKind::Web) && !dated;

  loop {
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
      break;
    }
    let mut provider_query = query.clone();
    provider_query.timeout = u64::try_from(remaining.as_millis())
      .unwrap_or(u64::MAX)
      .max(1);
    let priority = contributed
      .peek()
      .map(|provider| provider.priority())
      .unwrap_or(i32::MIN);
    if searxng && priority <= 50 {
      searxng = false;
      // `enabled: () => Boolean(config.SEARXNG_ENDPOINT)`: a disabled provider
      // is not attempted and therefore records no call.
      if config.searxng_endpoint.is_some() {
        // SearXNG applies its deadline per page and returns the pages it
        // gathered before a later timeout. An outer timer at the same
        // deadline can discard that partial result as it becomes ready.
        let response = searxng_provider(config, &provider_query, kind).await;
        record_provider_attempt("searxng", response.as_ref());
        if let Some(response) = response {
          return response;
        }
      }
    } else if ddg && priority <= 0 {
      ddg = false;
      match tokio::time::timeout(remaining, duckduckgo_provider(config, &provider_query)).await {
        Ok(response) => {
          record_provider_attempt("duckduckgo", response.as_ref());
          if let Some(response) = response {
            return response;
          }
        }
        Err(_) => record_search_provider_call("duckduckgo", SearchOutcome::Error),
      }
    } else if let Some(provider) = contributed.next() {
      // Web and image results carry no publication date, so a calendar range
      // cannot be proven on a generic extension response. News and paper
      // results do carry dates and are filtered locally below.
      if dated && matches!(kind, SearchKind::Web | SearchKind::Images) {
        continue;
      }
      let name = provider.name().to_string();
      match tokio::time::timeout(remaining, provider.search(kind, provider_query)).await {
        Ok(response) => {
          record_provider_attempt(&name, response.as_ref());
          if let Some(response) = response
            && let Some(response) = contributed_result(response, query, kind)
          {
            return response;
          }
        }
        Err(_) => record_search_provider_call(&name, SearchOutcome::Error),
      }
    } else {
      break;
    }
  }
  if dated && matches!(kind, SearchKind::Web) {
    SearchResponse::with_web(Vec::new())
  } else {
    SearchResponse::default()
  }
}

fn contributed_result(
  response: SearchResponse,
  query: &SearchQuery,
  kind: SearchKind,
) -> Option<SearchResponse> {
  let permitted =
    |url: Option<&str>| matches_domains(url, &query.include_domains, &query.exclude_domains);
  let mut out = SearchResponse::default();
  match kind {
    SearchKind::Web => {
      let web = filter_web_by_domains(response.web?, query);
      if web.is_empty() {
        return None;
      }
      out.web = Some(web);
    }
    SearchKind::Images => {
      let mut images = response.images?;
      images.retain(|image| permitted(image.url.as_deref().or(image.image_url.as_deref())));
      if images.is_empty() {
        return None;
      }
      out.images = Some(images);
    }
    SearchKind::News => {
      let mut news = response.news?;
      news.retain(|item| {
        permitted(item.url.as_deref())
          && query
            .tbs
            .as_deref()
            .is_none_or(|tbs| in_date_range(tbs, item.date.as_deref()))
      });
      if news.is_empty() {
        return None;
      }
      out.news = Some(news);
    }
    SearchKind::Papers => {
      let mut papers = response.papers?;
      if let Some(tbs) = query.tbs.as_deref() {
        papers.retain(|paper| {
          let date = paper
            .created_date
            .as_deref()
            .or(paper.update_date.as_deref());
          in_date_range(tbs, date)
        });
      }
      if papers.is_empty() {
        return None;
      }
      out.papers = Some(papers);
    }
  }
  Some(out)
}

/// The searxng provider of `search/providers.ts`: `filterWebByDomains`
/// applies the include/exclude constraints SearXNG may not enforce, and a
/// provider with no results returns null so the dispatcher keeps trying.
/// The same endpoint setting accepts a SearXNG-compatible RustXNG service.
async fn searxng_provider(
  config: &Config,
  query: &SearchQuery,
  kind: SearchKind,
) -> Option<SearchResponse> {
  config.searxng_endpoint.as_ref()?;
  tracing::info!("Using searxng-compatible search backend");
  if query.legacy {
    if !matches!(kind, SearchKind::Web) {
      return None;
    }
    let results = searxng_search_legacy(
      config,
      SearxngQuery {
        query: query.query.clone(),
        options: SearxngOptions {
          kind: SearchKind::Web,
          num_results: query.num_results,
          tbs: query.tbs.clone(),
          filter: query.filter.clone(),
          lang: query.lang.clone(),
          country: query.country.clone(),
          location: query.location.clone(),
          safe: None,
          page: query.page,
          include_domains: query.include_domains.clone(),
          exclude_domains: query.exclude_domains.clone(),
          timeout: Some(query.timeout),
          legacy: true,
        },
      },
    )
    .await;
    return (!results.is_empty()).then(|| SearchResponse::with_web(results));
  }
  let answer = searxng_search(
    config,
    SearxngQuery {
      query: query.query.clone(),
      options: SearxngOptions {
        kind,
        num_results: query.num_results,
        tbs: query.tbs.clone(),
        filter: query.filter.clone(),
        lang: query.lang.clone(),
        country: query.country.clone(),
        location: query.location.clone(),
        safe: query.safe,
        page: query.page,
        include_domains: query.include_domains.clone(),
        exclude_domains: query.exclude_domains.clone(),
        timeout: Some(query.timeout),
        legacy: false,
      },
    },
  )
  .await;
  (answer.web.is_some() || answer.images.is_some() || answer.news.is_some()).then_some(answer)
}

// Test seam: the built-in DuckDuckGo provider normally targets the live
// `html.duckduckgo.com` endpoint. Unit tests install a local fixture endpoint
// on the current thread so provider outcome metrics can be asserted offline.
#[cfg(test)]
thread_local! {
  static DDG_TEST_ENDPOINT: std::cell::RefCell<Option<(String, Option<u64>)>> =
    const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn ddg_test_endpoint() -> Option<(String, Option<u64>)> {
  DDG_TEST_ENDPOINT.with(|endpoint| endpoint.borrow().clone())
}

#[cfg(not(test))]
fn ddg_test_endpoint() -> Option<(String, Option<u64>)> {
  None
}

/// The duckduckgo provider of `search/providers.ts`: always enabled, so
/// search works with no backend configured at all.
async fn duckduckgo_provider(config: &Config, query: &SearchQuery) -> Option<SearchResponse> {
  tracing::info!("Using DuckDuckGo search");
  let (endpoint, page_sleep_ms) = match ddg_test_endpoint() {
    Some((endpoint, page_sleep_ms)) => (Some(endpoint), page_sleep_ms),
    None => (None, None),
  };
  let answer = ddg_search(
    &query.query,
    &DdgOptions {
      num_results: query.num_results,
      tbs: query.tbs.clone(),
      lang: query.lang.clone(),
      country: query.country.clone(),
      // `providers.ts` does not forward `location` to `ddgSearch`.
      location: None,
      test_suite_self_hosted: config.test_suite_self_hosted,
      timeout: query.timeout,
      endpoint,
      page_sleep_ms,
    },
  )
  .await;
  let web = answer.web.unwrap_or_default();
  if query.legacy {
    return (!web.is_empty()).then(|| SearchResponse::with_web(web));
  }
  let web = filter_web_by_domains(web, query);
  (!web.is_empty()).then(|| SearchResponse::with_web(web))
}

/// `filterWebByDomains` from `search/providers.ts`: keep only results whose
/// URL matches the include/exclude domain constraints.
fn filter_web_by_domains(
  results: Vec<WebSearchResult>,
  query: &SearchQuery,
) -> Vec<WebSearchResult> {
  let mut seen = HashSet::new();
  results
    .into_iter()
    .filter(|result| {
      !result.title.trim().is_empty()
        && matches_domains(
          Some(&result.url),
          &query.include_domains,
          &query.exclude_domains,
        )
        && result_key(&result.url).is_some_and(|key| seen.insert(key))
    })
    .collect()
}

/// Ports the self-hosted slice of `executeSearch`: buffer 2× the limit, plan
/// operator enforcement, build the query with categories and domain filters,
/// dispatch, keep operator matches (renumbering positions when anything
/// drops), stamp result categories, and truncate every group to the limit.
async fn execute_search<F, Fut>(request: &SearchRequest, search_dispatch: F) -> SearchResponse
where
  F: Fn(SearchQuery) -> Fut,
  Fut: Future<Output = SearchResponse> + Send,
{
  let limit = request.limit;
  let num_results_buffer = limit.saturating_mul(2);
  // execute.ts only dispatches when a core search source (web/images/news)
  // was requested; papers is routed the same way for contributed providers.
  let has_core_sources = request.sources.iter().any(|source| {
    matches!(
      source,
      SearchSource::Web { .. }
        | SearchSource::Images
        | SearchSource::News { .. }
        | SearchSource::Papers
    )
  });
  tracing::info!("Searching for results");

  let operator_plan = plan_operator_query(&request.query);
  // execute.ts maps object categories onto the query builder's CategoryOption,
  // keeping research/pdf/developer/gov and dropping anything else. The HTTP
  // schema only admits the pdf category.
  let query_categories: Option<Vec<CategoryOption>> =
    request.categories.as_ref().map(|categories| {
      categories
        .iter()
        .filter_map(|category| match category.kind.as_str() {
          "research" | "pdf" | "developer" | "gov" => Some(CategoryOption::WithSites {
            kind: category.kind.clone(),
            sites: category.sites.clone(),
          }),
          _ => None,
        })
        .collect()
    });
  let built = build_search_query(
    &operator_plan.query,
    query_categories.as_deref(),
    &DomainFilterOptions {
      include_domains: request.include_domains.as_deref(),
      exclude_domains: request.exclude_domains.as_deref(),
    },
  );

  let mut response = if has_core_sources {
    let include_domains = match request.include_domains.as_deref() {
      Some(domains) if !domains.is_empty() => domains.to_vec(),
      _ => site_hostnames(&operator_plan.operators.sites),
    };
    let mut exclude_domains: Vec<String> = request.exclude_domains.clone().unwrap_or_default();
    exclude_domains.extend(
      operator_plan
        .operators
        .excluded_sites
        .iter()
        .filter(|site| !site.contains('/'))
        .cloned(),
    );
    // Relaxed queries ask for more results because the pipeline enforces
    // inurl:/intitle: itself: Math.max(2 * limit, Math.min(5 * limit, 100)).
    let num_results = if operator_plan.relaxed {
      num_results_buffer.max(limit.saturating_mul(5).min(100))
    } else {
      num_results_buffer
    };
    search_dispatch(SearchQuery {
      query: built.query.clone(),
      num_results,
      tbs: request.tbs.clone(),
      filter: request.filter.clone(),
      lang: Some(request.lang.clone()),
      country: request.country.clone(),
      location: request.location.clone(),
      safe: request.safe,
      timeout: request.timeout,
      include_domains,
      exclude_domains,
      legacy: false,
      page: None,
    })
    .await
  } else {
    SearchResponse::default()
  };

  response.web = keep_operator_matches(response.web.take(), &operator_plan);
  response.news = keep_operator_matches(response.news.take(), &operator_plan);
  response.images = keep_operator_matches(response.images.take(), &operator_plan);

  // Category stamping from execute.ts: web results always resolve, news
  // results only with a URL.
  if let Some(web) = response.web.as_mut()
    && !web.is_empty()
  {
    for result in web.iter_mut() {
      if result.category.is_none() {
        result.category = get_category_from_url(&result.url, &built.category_map);
      }
    }
  }
  if let Some(news) = response.news.as_mut()
    && !news.is_empty()
  {
    for result in news.iter_mut() {
      if result.category.is_none() {
        result.category = result
          .url
          .as_deref()
          .filter(|url| !url.is_empty())
          .and_then(|url| get_category_from_url(url, &built.category_map));
      }
    }
  }

  let limit = usize::try_from(limit).unwrap_or(usize::MAX);
  truncate_group(&mut response.web, limit);
  truncate_group(&mut response.news, limit);
  truncate_group(&mut response.images, limit);
  truncate_group(&mut response.papers, limit);

  response
}

/// Ports `keepOperatorMatches`: keep only results matching the query's
/// operators and, when anything was dropped, renumber positions 1-indexed.
/// When nothing drops, the original array is returned untouched (positions
/// stay unset for a backend that never set them).
fn keep_operator_matches<T: OperatorMatch>(
  results: Option<Vec<T>>,
  plan: &OperatorPlan,
) -> Option<Vec<T>> {
  let results = results?;
  let filter = |match_path| {
    results
      .iter()
      .filter(|result| {
        operators::matches_query_operators_with_path(
          result.operator_url(),
          result.operator_title(),
          plan,
          match_path,
        )
      })
      .cloned()
      .collect::<Vec<_>>()
  };
  let mut kept = filter(true);
  if kept.is_empty()
    && !results.is_empty()
    && plan.operators.sites.iter().any(|site| site.contains('/'))
  {
    kept = filter(false);
  }
  if kept.len() == results.len() {
    return Some(results);
  }
  Some(
    kept
      .into_iter()
      .enumerate()
      .map(|(index, result)| {
        result.with_position(u32::try_from(index).ok().and_then(|i| i.checked_add(1)))
      })
      .collect(),
  )
}

fn truncate_group<T>(group: &mut Option<Vec<T>>, limit: usize) {
  if let Some(items) = group
    && items.len() > limit
  {
    items.truncate(limit);
  }
}

/// Read access to the fields `matchesQueryOperators` reads (`{url, title}`),
/// plus position mutation for the renumbering in `keepOperatorMatches`.
trait OperatorMatch: Clone {
  fn operator_url(&self) -> Option<&str>;
  fn operator_title(&self) -> Option<&str>;
  fn with_position(self, position: Option<u32>) -> Self;
}

impl OperatorMatch for WebSearchResult {
  fn operator_url(&self) -> Option<&str> {
    Some(self.url.as_str())
  }

  fn operator_title(&self) -> Option<&str> {
    Some(self.title.as_str())
  }

  fn with_position(mut self, position: Option<u32>) -> Self {
    self.position = position;
    self
  }
}

impl OperatorMatch for NewsSearchResult {
  fn operator_url(&self) -> Option<&str> {
    self.url.as_deref()
  }

  fn operator_title(&self) -> Option<&str> {
    self.title.as_deref()
  }

  fn with_position(mut self, position: Option<u32>) -> Self {
    self.position = position;
    self
  }
}

impl OperatorMatch for ImageSearchResult {
  fn operator_url(&self) -> Option<&str> {
    self.url.as_deref()
  }

  fn operator_title(&self) -> Option<&str> {
    self.title.as_deref()
  }

  fn with_position(mut self, position: Option<u32>) -> Self {
    self.position = position;
    self
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  // Cases ported from search/execute.test.ts and search/v2/index.test.ts.
  // The backend closure stands in for the provider dispatch exactly the way
  // the original's tests mock search(); no network is involved.

  fn web_result(url: &str) -> WebSearchResult {
    WebSearchResult::new(url.to_string(), "Result".to_string(), String::new())
  }

  fn news_result(url: &str, title: &str) -> NewsSearchResult {
    NewsSearchResult {
      url: Some(url.to_string()),
      title: Some(title.to_string()),
      snippet: Some(String::new()),
      ..NewsSearchResult::default()
    }
  }

  fn image_result(url: &str, title: &str) -> ImageSearchResult {
    ImageSearchResult {
      url: Some(url.to_string()),
      title: Some(title.to_string()),
      ..ImageSearchResult::default()
    }
  }

  fn relaxed_query_request() -> SearchRequest {
    SearchRequest {
      query: "inurl:earnings Contoso site:finance.example".to_string(),
      ..SearchRequest::default()
    }
  }

  #[tokio::test]
  async fn relaxed_queries_send_plain_terms_and_enforce_inurl_on_results() {
    let response = execute_search(&relaxed_query_request(), |query: SearchQuery| async move {
      assert_eq!(query.query, "earnings Contoso site:finance.example");
      assert_eq!(query.include_domains, vec!["finance.example".to_string()]);
      assert_eq!(query.num_results, 50);
      SearchResponse::with_web(vec![
        web_result(
          "https://www.finance.example/2026/07/29/contoso-ctso-q4-earnings-report-2026.html",
        ),
        web_result("https://www.finance.example/quotes/CTSO"),
        web_result("https://www.stocks.example/stocks/xnas/ctso/earnings"),
        web_result(
          "https://www.finance.example/2026/04/29/contoso-ctso-q3-earnings-report-2026.html",
        ),
      ])
    })
    .await;
    assert_eq!(
      response.web,
      Some(vec![
        WebSearchResult {
          position: Some(1),
          ..web_result(
            "https://www.finance.example/2026/07/29/contoso-ctso-q4-earnings-report-2026.html"
          )
        },
        WebSearchResult {
          position: Some(2),
          ..web_result(
            "https://www.finance.example/2026/04/29/contoso-ctso-q3-earnings-report-2026.html"
          )
        },
      ])
    );
  }

  #[tokio::test]
  async fn leaves_an_empty_web_array_when_operators_filter_everything_out() {
    let response = execute_search(&relaxed_query_request(), |_query: SearchQuery| async move {
      SearchResponse::with_web(vec![web_result("https://www.finance.example/quotes/CTSO")])
    })
    .await;
    assert_eq!(response.web, Some(Vec::new()));
  }

  #[tokio::test]
  async fn applies_intitle_and_site_to_news_results() {
    let request = SearchRequest {
      query: "\"Acme\" intitle:Acme site:news.example".to_string(),
      tbs: Some("qdr:w".to_string()),
      sources: vec![SearchSource::News {
        tbs: None,
        lang: None,
        country: None,
        location: None,
      }],
      ..SearchRequest::default()
    };
    let response = execute_search(&request, |query: SearchQuery| async move {
      assert_eq!(query.query, "\"Acme\" Acme site:news.example");
      assert_eq!(query.include_domains, vec!["news.example".to_string()]);
      assert_eq!(query.tbs, Some("qdr:w".to_string()));
      SearchResponse {
        news: Some(vec![
          news_result(
            "https://www.news.example/aktuell/wirtschaft/a.html",
            "Acme: Quarterly results - News",
          ),
          news_result(
            "https://www.forum.example/r/insurance/comments/1/acme/",
            "Acme denied claim",
          ),
          news_result(
            "https://www.news.example/agenturmeldungen/dpa/b.html",
            "Local team wins again - News",
          ),
        ]),
        ..SearchResponse::default()
      }
    })
    .await;
    let urls = response
      .news
      .map(|items| {
        items
          .into_iter()
          .filter_map(|item| item.url)
          .collect::<Vec<_>>()
      })
      .unwrap_or_default();
    assert_eq!(
      urls,
      vec!["https://www.news.example/aktuell/wirtschaft/a.html".to_string()]
    );
  }

  #[tokio::test]
  async fn enforces_site_alone_on_news_results() {
    let request = SearchRequest {
      query: "Acme site:news.example".to_string(),
      sources: vec![SearchSource::News {
        tbs: None,
        lang: None,
        country: None,
        location: None,
      }],
      ..SearchRequest::default()
    };
    let response = execute_search(&request, |query: SearchQuery| async move {
      assert_eq!(query.query, "Acme site:news.example");
      SearchResponse {
        news: Some(vec![
          news_result("https://www.news.example/aktuell/a.html", "A"),
          news_result("https://www.acmecare.example/en/blog.html", "B"),
        ]),
        ..SearchResponse::default()
      }
    })
    .await;
    let urls = response
      .news
      .map(|items| {
        items
          .into_iter()
          .filter_map(|item| item.url)
          .collect::<Vec<_>>()
      })
      .unwrap_or_default();
    assert_eq!(
      urls,
      vec!["https://www.news.example/aktuell/a.html".to_string()]
    );
  }

  #[tokio::test]
  async fn enforces_site_on_image_results() {
    let request = SearchRequest {
      query: "Acme site:news.example".to_string(),
      sources: vec![SearchSource::Images],
      ..SearchRequest::default()
    };
    let response = execute_search(&request, |_query: SearchQuery| async move {
      SearchResponse {
        images: Some(vec![
          image_result("https://www.news.example/a.html", "A"),
          image_result("https://other.example/b.html", "B"),
        ]),
        ..SearchResponse::default()
      }
    })
    .await;
    let kept = response.images.unwrap_or_default();
    assert_eq!(kept.len(), 1);
    assert_eq!(
      kept.first().and_then(|item| item.url.as_deref()),
      Some("https://www.news.example/a.html")
    );
    assert_eq!(kept.first().and_then(|item| item.position), Some(1));
  }

  #[tokio::test]
  async fn passes_results_through_without_touching_positions() {
    let request = SearchRequest {
      query: "firecrawl".to_string(),
      ..SearchRequest::default()
    };
    let web = vec![
      web_result("https://example.com/"),
      web_result("https://firecrawl.dev/"),
    ];
    let response = execute_search(&request, |_query: SearchQuery| {
      let results = web.clone();
      async move { SearchResponse::with_web(results) }
    })
    .await;
    assert_eq!(response.web, Some(web));
  }

  #[tokio::test]
  async fn skips_the_search_backend_without_core_sources() {
    let request = SearchRequest {
      query: "firecrawl".to_string(),
      sources: Vec::new(),
      ..SearchRequest::default()
    };
    let response = execute_search(&request, |_query: SearchQuery| async move {
      SearchResponse::with_web(vec![web_result("https://example.com/")])
    })
    .await;
    assert_eq!(response, SearchResponse::default());
  }

  #[tokio::test]
  async fn stamps_categories_from_the_requested_pdf_category() -> Result<(), serde_json::Error> {
    let request: SearchRequest =
      serde_json::from_str(r#"{"query": "manual", "categories": ["pdf"]}"#)?;
    let response = execute_search(&request, |_query: SearchQuery| async move {
      SearchResponse::with_web(vec![
        web_result("https://example.com/paper.pdf"),
        web_result("https://example.com/page"),
      ])
    })
    .await;
    let web = response.web.unwrap_or_default();
    assert_eq!(
      web.first().and_then(|result| result.category.as_deref()),
      Some("pdf")
    );
    assert_eq!(
      web.get(1).and_then(|result| result.category.as_deref()),
      None
    );
    // The GitHub category is hardcoded in getCategoryFromUrl.
    assert_eq!(
      get_category_from_url("https://github.com/x/y", &query::CategoryMap::new()),
      Some("github".to_string())
    );
    Ok(())
  }

  #[test]
  fn site_path_fallback_excludes_other_hosts_and_strict_negative_paths() {
    let plan = plan_operator_query(
      "rust site:docs.example/reference?old#intro -site:docs.example/private inurl:guide",
    );
    let results = vec![
      web_result("https://outside.example/guide"),
      web_result("https://docs.example/private/guide"),
      web_result("https://docs.example/article"),
      web_result("https://docs.example/guide"),
    ];
    let fallback = keep_operator_matches(Some(results.clone()), &plan).unwrap_or_default();
    assert_eq!(fallback.len(), 1);
    assert_eq!(
      fallback.first().map(|hit| hit.url.as_str()),
      Some("https://docs.example/guide")
    );
    let mut with_exact = results;
    with_exact.push(web_result("https://docs.example/reference/guide"));
    let strict = keep_operator_matches(Some(with_exact), &plan).unwrap_or_default();
    assert_eq!(strict.len(), 1);
    assert_eq!(
      strict.first().map(|hit| hit.url.as_str()),
      Some("https://docs.example/reference/guide")
    );
  }

  #[tokio::test]
  async fn truncates_groups_to_the_request_limit() {
    let request = SearchRequest {
      query: "firecrawl".to_string(),
      limit: 1,
      ..SearchRequest::default()
    };
    let response = execute_search(&request, |_query: SearchQuery| async move {
      SearchResponse::with_web(vec![
        web_result("https://example.com/"),
        web_result("https://firecrawl.dev/"),
      ])
    })
    .await;
    let web = response.web.unwrap_or_default();
    assert_eq!(web.len(), 1);
    assert_eq!(
      web.first().map(|result| result.url.as_str()),
      Some("https://example.com/")
    );
  }

  /// A fully-populated query for provider tests.
  fn plain_query() -> SearchQuery {
    SearchQuery {
      query: "firecrawl".to_string(),
      num_results: 5,
      tbs: None,
      filter: None,
      lang: Some("en".to_string()),
      country: Some("us".to_string()),
      location: None,
      safe: None,
      timeout: 5_000,
      include_domains: Vec::new(),
      exclude_domains: Vec::new(),
      legacy: false,
      page: None,
    }
  }

  #[tokio::test]
  async fn searxng_is_skipped_without_an_endpoint_like_providers_ts() {
    // `enabled: () => Boolean(config.SEARXNG_ENDPOINT)`: the provider
    // returns null — the dispatcher's signal to keep trying.
    let mut config = Config::from_env();
    config.searxng_endpoint = None;
    let query = plain_query();
    assert!(
      searxng_provider(&config, &query, SearchKind::Web)
        .await
        .is_none()
    );
  }

  #[tokio::test]
  async fn searxng_provider_legacy_returns_the_web_list_or_null()
  -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
      let (mut stream, _) = listener.accept().await?;
      let mut buffer = [0_u8; 4096];
      let _ = stream.read(&mut buffer).await?;
      let body =
        r#"{"results":[{"url":"https://example.com/legacy","title":"Legacy","content":"Text"}]}"#;
      stream
        .write_all(
          format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
          )
          .as_bytes(),
        )
        .await?;
      Ok::<_, std::io::Error>(String::from_utf8_lossy(&buffer).to_string())
    });
    let mut config = Config::from_env();
    config.searxng_endpoint = Some(endpoint);
    config.searxng_engines = None;
    config.searxng_categories = None;
    let query = SearchQuery {
      legacy: true,
      page: Some(1),
      include_domains: vec!["excluded.example".to_string()],
      ..plain_query()
    };
    let response = searxng_provider(&config, &query, SearchKind::Web)
      .await
      .ok_or("legacy response")?;
    let web = response.web.ok_or("web group")?;
    assert_eq!(web.len(), 1);
    assert_eq!(web[0].url, "https://example.com/legacy");
    let request = server.await??;
    assert!(request.contains("pageno=1"), "{request}");
    assert!(!request.contains("safesearch"), "{request}");
    assert!(!request.contains("exclude_domains"), "{request}");
    assert!(
      searxng_provider(&config, &query, SearchKind::News)
        .await
        .is_none()
    );
    Ok(())
  }

  #[test]
  fn domain_filters_apply_to_provider_results() {
    // filterWebByDomains from search/providers.ts.
    let query = SearchQuery {
      include_domains: vec!["example.com".to_string()],
      exclude_domains: vec!["blocked.example".to_string()],
      ..plain_query()
    };
    let web = filter_web_by_domains(
      vec![
        web_result("https://example.com/"),
        web_result("https://firecrawl.dev/"),
        web_result("https://blocked.example/"),
      ],
      &query,
    );
    assert_eq!(web.len(), 1);
    assert_eq!(
      web.first().map(|result| result.url.as_str()),
      Some("https://example.com/")
    );
  }

  #[tokio::test]
  async fn the_query_carries_the_request_timeout() {
    // The SearchQuery handed to providers carries `timeout`, which
    // providers.ts forwards to ddgSearch.
    let request = SearchRequest {
      query: "firecrawl".to_string(),
      timeout: 7_500,
      ..SearchRequest::default()
    };
    let response = execute_search(&request, |query: SearchQuery| async move {
      assert_eq!(query.timeout, 7_500);
      SearchResponse::default()
    })
    .await;
    assert_eq!(response, SearchResponse::default());
  }

  fn metric_counter(text: &str, provider: &str, outcome: &str) -> f64 {
    let prefix =
      format!("firecrawl_search_provider_total{{provider=\"{provider}\",outcome=\"{outcome}\"}} ");
    text
      .lines()
      .find_map(|line| line.strip_prefix(&prefix))
      .and_then(|value| value.trim().parse::<f64>().ok())
      .unwrap_or(0.0)
  }

  async fn ddg_fixture_server(body: &'static str) -> std::io::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
      while let Ok((mut stream, _)) = listener.accept().await {
        let mut buffer = [0_u8; 4096];
        let _ = stream.read(&mut buffer).await;
        let reply = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
      }
    });
    Ok(endpoint)
  }

  #[tokio::test]
  async fn builtin_duckduckgo_provider_records_served_and_skipped_offline()
  -> Result<(), Box<dyn std::error::Error>> {
    const SERP: &str = include_str!("../tests/fixtures/ddg/normal.html");
    const EMPTY: &str = include_str!("../tests/fixtures/ddg/empty.html");
    let mut config = Config::from_env();
    config.searxng_endpoint = None;
    let request = SearchRequest {
      query: "fixture".to_string(),
      limit: 2,
      timeout: 2_000,
      ..SearchRequest::default()
    };

    let endpoint = ddg_fixture_server(SERP).await?;
    DDG_TEST_ENDPOINT.with(|seam| *seam.borrow_mut() = Some((endpoint, Some(0))));
    let before = firecrawl_telemetry::render_prometheus();
    let response = search(&config, &request).await?;
    let after_served = firecrawl_telemetry::render_prometheus();
    DDG_TEST_ENDPOINT.with(|seam| *seam.borrow_mut() = None);
    assert!(
      response.web.as_ref().is_some_and(|web| web.len() >= 2),
      "expected DuckDuckGo fixture results, got {response:?}"
    );
    assert_eq!(
      metric_counter(&after_served, "duckduckgo", "served")
        - metric_counter(&before, "duckduckgo", "served"),
      1.0
    );
    assert_eq!(
      metric_counter(&after_served, "duckduckgo", "skipped"),
      metric_counter(&before, "duckduckgo", "skipped")
    );

    let endpoint = ddg_fixture_server(EMPTY).await?;
    DDG_TEST_ENDPOINT.with(|seam| *seam.borrow_mut() = Some((endpoint, Some(0))));
    let response = search(&config, &request).await?;
    let after_skipped = firecrawl_telemetry::render_prometheus();
    DDG_TEST_ENDPOINT.with(|seam| *seam.borrow_mut() = None);
    assert!(
      response.web.is_none(),
      "expected no results, got {response:?}"
    );
    assert_eq!(
      metric_counter(&after_skipped, "duckduckgo", "skipped")
        - metric_counter(&after_served, "duckduckgo", "skipped"),
      1.0
    );
    assert_eq!(
      metric_counter(&after_skipped, "duckduckgo", "served"),
      metric_counter(&after_served, "duckduckgo", "served")
    );
    Ok(())
  }
}
