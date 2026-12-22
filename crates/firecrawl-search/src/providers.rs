//! Search providers contributed by the embedding service during startup.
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
  for provider in providers {
    entries.push(Entry {
      priority: provider.priority(),
      provider,
    });
  }
  entries.sort_by_key(|entry| std::cmp::Reverse(entry.priority));
  PROVIDERS
    .set(entries)
    .map_err(|_| InstallError::AlreadyInstalled)
}

pub(crate) fn contributed() -> impl Iterator<Item = (i32, &'static dyn SearchProvider)> {
  PROVIDERS
    .get()
    .into_iter()
    .flatten()
    .map(|entry| (entry.priority, entry.provider.as_ref()))
}
