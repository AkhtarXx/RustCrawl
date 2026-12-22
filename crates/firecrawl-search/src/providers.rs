//! Search providers contributed by the embedding service during startup.
//!
//! Mirrors the registry portion of `service/search-providers.ts` and the
//! built-in contract of `search/providers.ts`: every registered provider is
//! kept in registration order for [`all`] and [`get`], while [`enabled`]
//! filters by the provider's `enabled(source)` at call time and sorts by
//! priority descending with registration order breaking ties.
use crate::{SearchKind, SearchQuery, SearchResponse};
use std::{future::Future, pin::Pin, sync::OnceLock};

pub type ProviderFuture<'a> = Pin<Box<dyn Future<Output = Option<SearchResponse>> + Send + 'a>>;

pub trait SearchProvider: Send + Sync {
  fn name(&self) -> &str;
  fn priority(&self) -> i32;
  fn enabled(&self, source: SearchKind) -> bool;
  fn search(&self, source: SearchKind, query: SearchQuery) -> ProviderFuture<'_>;
}

struct Entry {
  priority: i32,
  order: usize,
  provider: Box<dyn SearchProvider>,
}

static PROVIDERS: OnceLock<Vec<Entry>> = OnceLock::new();

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
  #[error("invalid or duplicate search provider name: {0}")]
  Name(String),
  #[error("search providers have already been installed")]
  AlreadyInstalled,
}

/// Install the contributed provider set once. Equal priorities preserve
/// registration order, with built-in providers taking precedence on ties.
pub fn install(providers: Vec<Box<dyn SearchProvider>>) -> Result<(), InstallError> {
  let mut entries = Vec::with_capacity(providers.len());
  {
    let mut names = std::collections::HashSet::from(["searxng", "duckduckgo"]);
    for provider in &providers {
      let name = provider.name();
      if name.trim().is_empty() || !names.insert(name) {
        return Err(InstallError::Name(name.into()));
      }
    }
  }
  for (order, provider) in providers.into_iter().enumerate() {
    entries.push(Entry {
      priority: provider.priority(),
      order,
      provider,
    });
  }
  entries.sort_by(|a, b| {
    b.priority
      .cmp(&a.priority)
      .then_with(|| a.order.cmp(&b.order))
  });
  PROVIDERS
    .set(entries)
    .map_err(|_| InstallError::AlreadyInstalled)
}

/// Every registered contributed provider in registration order, without
/// evaluating `enabled()`.
pub fn all() -> Vec<&'static dyn SearchProvider> {
  let mut entries: Vec<&Entry> = PROVIDERS.get().into_iter().flatten().collect();
  entries.sort_by_key(|entry| entry.order);
  entries
    .into_iter()
    .map(|entry| entry.provider.as_ref())
    .collect()
}

/// Registered providers whose `enabled(source)` is true at call time, sorted
/// by priority descending with registration order breaking ties.
pub fn enabled(source: SearchKind) -> Vec<&'static dyn SearchProvider> {
  PROVIDERS
    .get()
    .into_iter()
    .flatten()
    .filter(|entry| entry.provider.enabled(source))
    .map(|entry| entry.provider.as_ref())
    .collect()
}

/// The registered provider for `name`, whether currently enabled or not.
pub fn get(name: &str) -> Option<&'static dyn SearchProvider> {
  PROVIDERS
    .get()?
    .iter()
    .find(|entry| entry.provider.name() == name)
    .map(|entry| entry.provider.as_ref())
}
