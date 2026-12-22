//! Live scrape metadata bound to a request's shared [`ScrapeState`],
//! ported from `apps/api/src/scraper/scrapeURL/metaContext.ts`.
//!
//! Hooks receive the scrape metadata; extensions that need the live pipeline
//! context after a retry or engine handoff can look it up from the state id.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::hooks::ScrapeState;
use crate::meta::{FeatureFlag, ScrapeMeta};

static META_BY_STATE: OnceLock<Mutex<HashMap<u64, Weak<ScrapeMeta>>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<u64, Weak<ScrapeMeta>>> {
  META_BY_STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `bindScrapeMeta`: associates `meta` with its request state. Re-binding the
/// same state after a retry or handoff replaces the previous entry.
pub fn bind_scrape_meta(meta: &Arc<ScrapeMeta>) {
  let state_id = meta.state.id();
  let mut guard = match registry().lock() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  };
  if guard.len() > 64 {
    guard.retain(|_, weak| weak.strong_count() > 0);
  }
  guard.insert(state_id, Arc::downgrade(meta));
}

/// `getScrapeMeta`: returns the live pipeline metadata associated with the
/// hook's state, if the scrape is still alive.
pub fn get_scrape_meta(meta: &ScrapeMeta) -> Option<Arc<ScrapeMeta>> {
  let state_id = meta.state.id();
  let guard = match registry().lock() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  };
  guard.get(&state_id).and_then(Weak::upgrade)
}

/// Removes a state binding explicitly (normally entries expire with the
/// `Arc<ScrapeMeta>` weak reference).
pub fn unbind_scrape_meta(state: &ScrapeState) {
  let mut guard = match registry().lock() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  };
  guard.remove(&state.id());
}

/// A comparable snapshot of the pipeline metadata an engine or hook observed.
#[derive(Debug, Clone, PartialEq)]
pub struct MetaContextSnapshot {
  pub id: String,
  pub url: String,
  pub rewritten_url: Option<String>,
  pub team_id: String,
  pub state_id: u64,
  pub feature_flags: BTreeSet<FeatureFlag>,
  pub formats: Vec<String>,
  pub profile: Option<String>,
}

/// Builds the same metadata description for every registered engine, retry
/// and handoff attempt.
pub fn snapshot(meta: &ScrapeMeta) -> MetaContextSnapshot {
  MetaContextSnapshot {
    id: meta.id.clone(),
    url: meta.url.clone(),
    rewritten_url: meta.rewritten_url.clone(),
    team_id: meta.internal.team_id.clone(),
    state_id: meta.state.id(),
    feature_flags: meta.feature_flags.clone(),
    formats: meta
      .options
      .formats
      .iter()
      .map(|format| format.kind().to_string())
      .collect(),
    profile: meta.internal.profile.clone(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::internal::InternalOptions;
  use firecrawl_types::options::ScrapeOptions;

  #[test]
  fn binding_returns_the_live_meta_after_rebinding() {
    let meta = Arc::new(ScrapeMeta::new(
      "job".to_string(),
      "https://example.com".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    ));
    bind_scrape_meta(&meta);
    let resolved = get_scrape_meta(&meta).expect("bound meta");
    assert_eq!(resolved.id, "job");
    assert_eq!(snapshot(&resolved), snapshot(&meta));
    unbind_scrape_meta(&meta.state);
    assert!(get_scrape_meta(&meta).is_none());
  }

  #[test]
  fn distinct_states_do_not_share_bindings() {
    let first = Arc::new(ScrapeMeta::new(
      "first".to_string(),
      "https://a.example".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    ));
    let second = Arc::new(ScrapeMeta::new(
      "second".to_string(),
      "https://b.example".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    ));
    bind_scrape_meta(&first);
    bind_scrape_meta(&second);
    assert_eq!(
      get_scrape_meta(&first).map(|m| m.id.clone()),
      Some("first".to_string())
    );
    assert_eq!(
      get_scrape_meta(&second).map(|m| m.id.clone()),
      Some("second".to_string())
    );
    unbind_scrape_meta(&first.state);
    unbind_scrape_meta(&second.state);
  }
}
