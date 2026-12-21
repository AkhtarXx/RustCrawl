//! Trusted, process-local search planning before operator and domain filtering.
use crate::{SearchRequest, SearchSource};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
  Web,
  Images,
  News,
}
impl Source {
  fn of(source: &SearchSource) -> Self {
    match source {
      SearchSource::Web { .. } => Self::Web,
      SearchSource::Images => Self::Images,
      SearchSource::News { .. } => Self::News,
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
static PLANNER: OnceLock<Planner> = OnceLock::new();

pub fn install(planner: Planner) -> Result<(), Planner> {
  PLANNER.set(planner)
}

pub(crate) fn current(request: &SearchRequest) -> Option<SearchRequest> {
  apply(request, *PLANNER.get()?)
}

fn apply(request: &SearchRequest, planner: Planner) -> Option<SearchRequest> {
  let initial: Vec<_> = request.sources.iter().map(Source::of).collect();
  let plan = planner(SearchPlan {
    query: request.query.clone(),
    limit: request.limit,
    sources: initial.clone(),
  });
  if plan.query.trim().is_empty()
    || !(1..=100).contains(&plan.limit)
    || plan.sources.is_empty()
    || plan.sources.len() > 3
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
  #[test]
  fn preserves_existing_source_options_and_limits() -> Result<(), Box<dyn std::error::Error>> {
    let input: SearchRequest = serde_json::from_str(
      r#"{"query":"old","sources":[{"type":"web","lang":"fr"}],"includeDomains":["example.org"]}"#,
    )?;
    let next = apply(&input, |mut p| {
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
      apply(&input, |mut p| {
        p.limit = 101;
        p
      })
      .is_none()
    );
    assert_eq!(apply(&input, |p| p), Some(input));
    Ok(())
  }
}
