//! Trusted, process-local search planning before operator and domain filtering.
use crate::{SearchRequest, SearchSource};
use std::{future::Future, pin::Pin, sync::OnceLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
  Web,
  Images,
  News,
  Papers,
}
impl Source {
  fn of(source: &SearchSource) -> Self {
    match source {
      SearchSource::Web { .. } => Self::Web,
      SearchSource::Images => Self::Images,
      SearchSource::News { .. } => Self::News,
      SearchSource::Papers => Self::Papers,
    }
  }

  fn default_options(self) -> SearchSource {
    match self {
      Self::Web => SearchSource::Web {
        tbs: None,
        filter: None,
        lang: None,
        country: None,
        location: None,
      },
      Self::Images => SearchSource::Images,
      Self::News => SearchSource::News {
        tbs: None,
        lang: None,
        country: None,
        location: None,
      },
      Self::Papers => SearchSource::Papers,
    }
  }
}

#[derive(Debug)]
pub struct SearchPlan {
  pub query: String,
  pub limit: u32,
  pub sources: Vec<Source>,
}

/// Install once during service initialization. The hook cannot change
/// network policy, domain restrictions, credentials or the timeout.
pub type Planner = fn(SearchPlan) -> SearchPlan;
/// A trusted hook can inspect the validated request while changing only the plan.
pub type AsyncPlanner = for<'a> fn(
  SearchPlan,
  &'a SearchRequest,
)
  -> Pin<Box<dyn Future<Output = Option<SearchPlan>> + Send + 'a>>;

enum InstalledPlanner {
  Sync(Planner),
  Async(AsyncPlanner),
}

static PLANNER: OnceLock<InstalledPlanner> = OnceLock::new();

pub fn install(planner: Planner) -> Result<(), Planner> {
  PLANNER
    .set(InstalledPlanner::Sync(planner))
    .map_err(|_| planner)
}

/// Install an asynchronous hook during service startup. Returning None keeps
/// the original request. Only one planner may be installed in this process.
pub fn install_async(planner: AsyncPlanner) -> Result<(), AsyncPlanner> {
  PLANNER
    .set(InstalledPlanner::Async(planner))
    .map_err(|_| planner)
}

pub(crate) async fn current(request: &SearchRequest) -> Option<SearchRequest> {
  let planner = PLANNER.get()?;
  let initial = initial_plan(request);
  let plan = match planner {
    InstalledPlanner::Sync(run) => run(initial),
    InstalledPlanner::Async(run) => run(initial, request).await?,
  };
  apply(request, plan)
}

fn initial_plan(request: &SearchRequest) -> SearchPlan {
  SearchPlan {
    query: request.query.clone(),
    limit: request.limit,
    sources: request.sources.iter().map(Source::of).collect(),
  }
}

fn apply(request: &SearchRequest, plan: SearchPlan) -> Option<SearchRequest> {
  let initial: Vec<_> = request.sources.iter().map(Source::of).collect();
  if plan.query.trim().is_empty()
    || !(1..=100).contains(&plan.limit)
    || plan.sources.is_empty()
    || plan.sources.len() > 4
  {
    return None;
  }
  let mut result = request.clone();
  result.query = plan.query;
  result.limit = plan.limit;
  if plan.sources != initial {
    result.sources = plan
      .sources
      .into_iter()
      .map(|kind| {
        request
          .sources
          .iter()
          .rev()
          .find(|s| Source::of(s) == kind)
          .cloned()
          .unwrap_or_else(|| kind.default_options())
      })
      .collect();
  }
  Some(result)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn apply_hook(request: &SearchRequest, planner: Planner) -> Option<SearchRequest> {
    apply(request, planner(initial_plan(request)))
  }

  #[test]
  fn preserves_existing_source_options_and_limits() -> Result<(), Box<dyn std::error::Error>> {
    let input: SearchRequest = serde_json::from_str(
      r#"{"query":"old","sources":[{"type":"web","lang":"fr"}],"includeDomains":["example.org"]}"#,
    )?;
    let next = apply_hook(&input, |mut p| {
      p.query = "updated".into();
      p.limit = 3;
      p.sources.insert(0, Source::News);
      p
    })
    .ok_or("no plan")?;
    assert_eq!(next.sources.last(), input.sources.first());
    assert!(matches!(
      next.sources.first(),
      Some(SearchSource::News { .. })
    ));
    assert_eq!(next.limit, 3);
    assert_eq!(next.query, "updated");
    assert_eq!(next.include_domains, input.include_domains);
    assert!(
      apply_hook(&input, |mut p| {
        p.limit = 101;
        p
      })
      .is_none()
    );
    assert_eq!(apply_hook(&input, |p| p), Some(input));
    Ok(())
  }

  #[test]
  fn reorders_sources_and_preserves_each_types_options() -> Result<(), Box<dyn std::error::Error>> {
    let input: SearchRequest = serde_json::from_str(
      r#"{"query":"old","sources":[{"type":"web","tbs":"qdr:w","filter":"strict","lang":"de","country":"gb","location":"Berlin"},{"type":"news"}],"timeout":2000}"#,
    )?;
    let next = apply_hook(&input, |mut p| {
      p.sources = vec![Source::News, Source::Papers, Source::Web];
      p
    })
    .ok_or("no plan")?;
    assert_eq!(
      next.sources,
      vec![
        SearchSource::News {
          tbs: None,
          lang: None,
          country: None,
          location: None,
        },
        SearchSource::Papers,
        input.sources[0].clone(),
      ]
    );
    assert_eq!(next.timeout, input.timeout);
    Ok(())
  }
}
