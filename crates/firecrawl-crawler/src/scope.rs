//! Crawl scope resolution, ported from `apps/api/src/lib/crawl-scope.ts`.
//!
//! The same rules also live in `firecrawl_core::crawler::crawl_scope` (the
//! core link filter applies them); this module re-exposes them for the
//! denial-message rendering and for callers outside a filter run.

use url::Url;

/// Directory every crawled path must sit under, plus the single canonical
/// path allowed alongside it. `prefix` always ends with "/".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrawlScope {
  /// Directory every crawled path must sit under. Always ends with "/".
  pub prefix: String,
  /// Single path allowed alongside the prefix, or `None`.
  pub exact: Option<String>,
}

/// Resolves the path a crawl is scoped to when backward crawling is disabled.
/// Port of `getCrawlScope`; `parseCrawlScope` failures degrade to the root
/// scope like the original's `catch`.
pub fn get_crawl_scope(initial_url: &str) -> CrawlScope {
  let Ok(parsed) = Url::parse(initial_url) else {
    return CrawlScope {
      prefix: "/".to_string(),
      exact: None,
    };
  };

  let mut pathname = parsed.path().to_string();
  if !pathname.starts_with('/') {
    pathname = format!("/{pathname}");
  }

  if pathname.ends_with('/') {
    // `replace(/\/+$/, "")`: every trailing slash collapses.
    let trimmed = pathname.trim_end_matches('/');
    if trimmed.is_empty() {
      return CrawlScope {
        prefix: "/".to_string(),
        exact: None,
      };
    }
    return CrawlScope {
      prefix: format!("{trimmed}/"),
      exact: Some(trimmed.to_string()),
    };
  }

  let last_slash = pathname.rfind('/');
  let is_document_segment = last_slash.is_some_and(|slash| {
    pathname
      .get(slash.saturating_add(1)..)
      .is_some_and(is_document_segment)
  });
  if is_document_segment {
    // A document seed scopes the crawl to its parent directory.
    let prefix = match last_slash {
      Some(slash) => pathname
        .get(..slash.saturating_add(1))
        .map(|dir| dir.to_string()),
      None => None,
    };
    return CrawlScope {
      prefix: prefix.unwrap_or_else(|| "/".to_string()),
      exact: None,
    };
  }

  CrawlScope {
    prefix: format!("{pathname}/"),
    exact: Some(pathname),
  }
}

/// Port of `isWithinCrawlScope`: the exact path or anything under the prefix.
pub fn is_within_crawl_scope(path: &str, scope: &CrawlScope) -> bool {
  scope.exact.as_deref() == Some(path) || path.starts_with(&scope.prefix)
}

/// Human-readable scope for denial messages. Port of `describeCrawlScope`.
pub fn describe_crawl_scope(scope: &CrawlScope) -> String {
  match scope.exact.as_deref() {
    Some(exact) => format!("{exact} or {}*", scope.prefix),
    None => format!("{}*", scope.prefix),
  }
}

/// Strips section anchor fragments while preserving hash-based SPA routes.
/// Port of `stripNonRouteHash`.
pub fn strip_non_route_hash(url: &str) -> String {
  if !url.contains('#') {
    return url.to_string();
  }
  let Ok(mut parsed) = Url::parse(url) else {
    return url.to_string();
  };
  // The original checks the raw hash (with its `#`): routes are longer than
  // two characters and start with `#/` or `#!/`.
  let route_hash = parsed.fragment().is_some_and(|fragment| {
    fragment.len() > 1 && (fragment.starts_with('/') || fragment.starts_with('!'))
  });
  if route_hash {
    return url.to_string();
  }
  parsed.set_fragment(None);
  parsed.to_string()
}

/// `DOCUMENT_SEGMENT` (`/\.[A-Za-z0-9]{2,}$/` on the last path segment):
/// a dot followed by at least two ASCII alphanumerics at the very end. Only
/// the last dot can start such a suffix, so `rfind('.')` is equivalent to the
/// regex without needing one.
fn is_document_segment(segment: &str) -> bool {
  let Some(dot) = segment.rfind('.') else {
    return false;
  };
  match segment.get(dot.saturating_add(1)..) {
    Some(extension) => {
      extension.len() >= 2 && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }
    None => false,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  // Ported from apps/api/src/lib/crawl-scope.test.ts.

  #[test]
  fn allows_canonical_non_trailing_slash_path_for_trailing_slash_subpath_seeds() {
    let scope = get_crawl_scope("https://example.com/docs/");
    assert_eq!(
      scope,
      CrawlScope {
        prefix: "/docs/".to_string(),
        exact: Some("/docs".to_string()),
      }
    );
    assert!(is_within_crawl_scope("/docs", &scope));
    assert!(is_within_crawl_scope("/docs/", &scope));
    assert!(is_within_crawl_scope("/docs/guide", &scope));
    assert!(!is_within_crawl_scope("/docsearch", &scope));
    assert!(!is_within_crawl_scope("/docsearch/page", &scope));
    assert_eq!(describe_crawl_scope(&scope), "/docs or /docs/*");
  }

  #[test]
  fn normalizes_multiple_trailing_slashes_without_matching_root_as_empty() {
    assert_eq!(
      get_crawl_scope("https://example.com/docs///"),
      CrawlScope {
        prefix: "/docs/".to_string(),
        exact: Some("/docs".to_string()),
      }
    );
    assert_eq!(
      get_crawl_scope("https://example.com/"),
      CrawlScope {
        prefix: "/".to_string(),
        exact: None,
      }
    );
    assert_eq!(
      get_crawl_scope("https://example.com"),
      CrawlScope {
        prefix: "/".to_string(),
        exact: None,
      }
    );
  }

  #[test]
  fn keeps_document_seed_scoping_to_its_parent_directory() {
    let scope = get_crawl_scope("https://example.com/docs/guide.html");
    assert_eq!(
      scope,
      CrawlScope {
        prefix: "/docs/".to_string(),
        exact: None,
      }
    );
    assert!(is_within_crawl_scope("/docs/other.html", &scope));
    assert!(!is_within_crawl_scope("/docs", &scope));
  }

  #[test]
  fn strips_section_anchors_and_bare_hashes_while_preserving_query_params() {
    assert_eq!(
      strip_non_route_hash("https://example.com/tutorial/commands/#decorator-details"),
      "https://example.com/tutorial/commands/"
    );
    assert_eq!(
      strip_non_route_hash("https://example.com/docs/page#"),
      "https://example.com/docs/page"
    );
    assert_eq!(
      strip_non_route_hash("https://example.com/docs?tab=cli#section"),
      "https://example.com/docs?tab=cli"
    );
  }

  #[test]
  fn preserves_spa_hash_routes_and_urls_without_hashes() {
    assert_eq!(
      strip_non_route_hash("https://example.com/app#/settings"),
      "https://example.com/app#/settings"
    );
    assert_eq!(
      strip_non_route_hash("https://example.com/app#!/settings"),
      "https://example.com/app#!/settings"
    );
    assert_eq!(
      strip_non_route_hash("https://example.com/docs/"),
      "https://example.com/docs/"
    );
  }

  #[test]
  fn unparseable_urls_degrade_to_root_scope() {
    assert_eq!(
      get_crawl_scope("not a url"),
      CrawlScope {
        prefix: "/".to_string(),
        exact: None,
      }
    );
    assert_eq!(
      strip_non_route_hash("no scheme http://x#a"),
      "no scheme http://x#a"
    );
  }
}
