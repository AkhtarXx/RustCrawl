//! Search query builder, ported exactly from
//! `apps/api/src/lib/search-query-builder.ts`: `buildSearchQuery`,
//! `getCategoryFromUrl`, `hasCategory` and `getDefaultResearchSites`.
//!
//! The builder appends category site filters (`site:` groups), the
//! `filetype:pdf` marker and bare `site:`/`-site:` domain operators to the
//! user's query, and produces the site → category map used to stamp a
//! `category` on each returned result.

use serde::{Deserialize, Serialize};
use url::Url;

/// Default research sites, from `DEFAULT_RESEARCH_SITES`.
pub const DEFAULT_RESEARCH_SITES: &[&str] = &[
  "arxiv.org",
  "scholar.google.com",
  "pubmed.ncbi.nlm.nih.gov",
  "researchgate.net",
  "nature.com",
  "science.org",
  "ieee.org",
  "acm.org",
  "springer.com",
  "wiley.com",
  "sciencedirect.com",
  "plos.org",
  "biorxiv.org",
  "medrxiv.org",
];

/// A category entry: the plain string form or the object form with
/// `type` and optional `sites` (the TS `CategoryOption`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CategoryOption {
  Simple(String),
  WithSites {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sites: Option<Vec<String>>,
  },
}

/// Include/exclude domain filters, from `DomainFilterOptions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DomainFilterOptions<'a> {
  pub include_domains: Option<&'a [String]>,
  pub exclude_domains: Option<&'a [String]>,
}

/// Site → category map with `Map` semantics: `set` on an existing key
/// overwrites the value but keeps its insertion position, and iteration
/// follows insertion order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CategoryMap {
  entries: Vec<(String, String)>,
}

impl CategoryMap {
  pub fn new() -> Self {
    Self::default()
  }

  /// `Map.prototype.set`.
  pub fn set(&mut self, key: &str, value: &str) {
    if let Some(entry) = self.entries.iter_mut().find(|(site, _)| site == key) {
      entry.1 = value.to_string();
    } else {
      self.entries.push((key.to_string(), value.to_string()));
    }
  }

  /// `Map.prototype.get`.
  pub fn get(&self, key: &str) -> Option<&str> {
    self
      .entries
      .iter()
      .find(|(site, _)| site == key)
      .map(|(_, category)| category.as_str())
  }

  /// `Map.prototype.has`.
  pub fn has(&self, key: &str) -> bool {
    self.entries.iter().any(|(site, _)| site == key)
  }

  /// `Map.prototype.size`.
  pub fn len(&self) -> usize {
    self.entries.len()
  }

  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Insertion-ordered iteration over `(site, category)` pairs.
  pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
    self
      .entries
      .iter()
      .map(|(site, category)| (site.as_str(), category.as_str()))
  }
}

/// Result of [`build_search_query`], from `QueryBuilderResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryBuilderResult {
  pub query: String,
  pub category_map: CategoryMap,
}

/// Builds a search query with category filters, ported from
/// `buildSearchQuery`.
///
/// Category site filters are wrapped in a parenthesized `site:a OR site:b`
/// group, the pdf category adds a trailing `filetype:pdf`, and the request's
/// include/exclude domains are appended as *bare* `site:` operators (no
/// parentheses: some backends drop a parenthesized group and leak off-domain
/// results).
pub fn build_search_query(
  base_query: &str,
  categories: Option<&[CategoryOption]>,
  domain_options: &DomainFilterOptions<'_>,
) -> QueryBuilderResult {
  let mut category_map = CategoryMap::new();
  let mut site_filters: Vec<String> = Vec::new();
  let mut has_pdf_filter = false;

  for category in categories.unwrap_or_default() {
    let (kind, sites): (&str, Option<&Vec<String>>) = match category {
      CategoryOption::Simple(kind) => (kind.as_str(), None),
      CategoryOption::WithSites { kind, sites } => (kind.as_str(), sites.as_ref()),
    };
    match kind {
      "research" => match sites {
        // An explicit empty `sites` array is kept as-is in the original
        // (empty arrays are truthy in JavaScript).
        Some(list) => {
          for site in list {
            site_filters.push(format!("site:{site}"));
            category_map.set(site, "research");
          }
        }
        None => {
          for site in DEFAULT_RESEARCH_SITES {
            site_filters.push(format!("site:{site}"));
            category_map.set(site, "research");
          }
        }
      },
      "pdf" => {
        has_pdf_filter = true;
        category_map.set("__pdf__", "pdf");
      }
      _ => {}
    }
  }

  let mut category_filter = String::new();
  if !site_filters.is_empty() {
    category_filter = format!(" ({})", site_filters.join(" OR "));
  }
  if has_pdf_filter {
    category_filter.push_str(" filetype:pdf");
  }

  let include_domains = domain_options.include_domains.unwrap_or(&[]);
  let exclude_domains = domain_options.exclude_domains.unwrap_or(&[]);
  let include_filter = if include_domains.is_empty() {
    String::new()
  } else {
    let filters: Vec<String> = include_domains
      .iter()
      .map(|domain| format!("site:{domain}"))
      .collect();
    format!(" {}", filters.join(" OR "))
  };
  let exclude_filter = if exclude_domains.is_empty() {
    String::new()
  } else {
    let filters: Vec<String> = exclude_domains
      .iter()
      .map(|domain| format!("-site:{domain}"))
      .collect();
    format!(" {}", filters.join(" "))
  };

  QueryBuilderResult {
    query: format!("{base_query}{category_filter}{include_filter}{exclude_filter}"),
    category_map,
  }
}

/// Determines the category for a given URL, ported from `getCategoryFromUrl`.
///
/// PDF paths map to `"pdf"` when the pdf marker was requested, GitHub hosts
/// always map to `"github"`, and every other host is matched against the map
/// built by [`build_search_query`].
pub fn get_category_from_url(url: &str, category_map: &CategoryMap) -> Option<String> {
  let parsed = Url::parse(url).ok()?;
  let hostname = parsed.host_str().unwrap_or_default().to_lowercase();
  let pathname = parsed.path().to_lowercase();

  if pathname.ends_with(".pdf") && category_map.has("__pdf__") {
    return Some("pdf".to_string());
  }

  if hostname == "github.com" || hostname.ends_with(".github.com") {
    return Some("github".to_string());
  }

  for (site, category) in category_map.iter() {
    if site == "__pdf__" {
      continue;
    }
    let site = site.to_lowercase();
    if hostname == site || hostname.ends_with(&format!(".{site}")) {
      return Some(category.to_string());
    }
  }

  None
}

/// Whether any requested category entry has the given type, ported from
/// `hasCategory`.
pub fn has_category(categories: Option<&[CategoryOption]>, kind: &str) -> bool {
  categories.unwrap_or_default().iter().any(|category| {
    let entry_kind = match category {
      CategoryOption::Simple(kind) => kind.as_str(),
      CategoryOption::WithSites { kind, .. } => kind.as_str(),
    };
    entry_kind == kind
  })
}

/// Default research sites, ported from `getDefaultResearchSites` (returns a
/// fresh copy, like the original).
pub fn get_default_research_sites() -> Vec<&'static str> {
  DEFAULT_RESEARCH_SITES.to_vec()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn simple(kind: &str) -> CategoryOption {
    CategoryOption::Simple(kind.to_string())
  }

  fn custom(kind: &str, sites: &[&str]) -> CategoryOption {
    CategoryOption::WithSites {
      kind: kind.to_string(),
      sites: Some(sites.iter().map(|site| site.to_string()).collect()),
    }
  }

  #[test]
  fn returns_base_query_when_no_categories_provided() {
    let result = build_search_query("machine learning", None, &DomainFilterOptions::default());
    assert_eq!(result.query, "machine learning");
    assert_eq!(result.category_map.len(), 0);
  }

  #[test]
  fn returns_base_query_when_empty_categories_array_provided() {
    let result = build_search_query(
      "machine learning",
      Some(&[]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(result.query, "machine learning");
    assert_eq!(result.category_map.len(), 0);
  }

  #[test]
  fn adds_default_research_sites_for_simple_research_category() {
    let result = build_search_query(
      "neural networks",
      Some(&[simple("research")]),
      &DomainFilterOptions::default(),
    );
    assert!(result.query.contains("neural networks ("));
    assert!(result.query.contains("site:arxiv.org"));
    assert!(result.query.contains("site:nature.com"));
    assert!(result.query.contains("site:ieee.org"));
    assert!(result.query.contains(" OR "));
    assert_eq!(result.category_map.get("arxiv.org"), Some("research"));
    assert_eq!(result.category_map.get("nature.com"), Some("research"));
    assert_eq!(result.category_map.len(), 14);
  }

  #[test]
  fn handles_multiple_simple_categories() {
    let result = build_search_query(
      "firecrawl",
      Some(&[simple("pdf"), simple("research")]),
      &DomainFilterOptions::default(),
    );
    assert!(result.query.contains("firecrawl ("));
    assert!(result.query.contains("filetype:pdf"));
    assert!(result.query.contains("site:arxiv.org"));
    assert!(result.query.contains(" OR "));
    assert_eq!(result.category_map.get("__pdf__"), Some("pdf"));
    assert_eq!(result.category_map.get("arxiv.org"), Some("research"));
    assert_eq!(result.category_map.len(), 15);
  }

  #[test]
  fn uses_custom_research_sites_when_provided() {
    let result = build_search_query(
      "quantum computing",
      Some(&[custom("research", &["arxiv.org", "nature.com"])]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(
      result.query,
      "quantum computing (site:arxiv.org OR site:nature.com)"
    );
    assert_eq!(result.category_map.len(), 2);
    assert_eq!(result.category_map.get("arxiv.org"), Some("research"));
    assert_eq!(result.category_map.get("nature.com"), Some("research"));
  }

  #[test]
  fn handles_mixed_string_and_object_categories() {
    let result = build_search_query(
      "AI research",
      Some(&[simple("pdf"), custom("research", &["arxiv.org"])]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(result.query, "AI research (site:arxiv.org) filetype:pdf");
    assert_eq!(result.category_map.get("__pdf__"), Some("pdf"));
    assert_eq!(result.category_map.get("arxiv.org"), Some("research"));
    assert_eq!(result.category_map.len(), 2);
  }

  #[test]
  fn handles_special_characters_in_base_query() {
    let result = build_search_query(
      "C++ programming",
      Some(&[simple("pdf")]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(result.query, "C++ programming filetype:pdf");
  }

  #[test]
  fn handles_quotes_in_base_query() {
    let result = build_search_query(
      "\"exact phrase\" search",
      Some(&[simple("pdf")]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(result.query, "\"exact phrase\" search filetype:pdf");
  }

  #[test]
  fn ignores_invalid_category_types() {
    let result = build_search_query(
      "test",
      Some(&[simple("invalid")]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(result.query, "test");
    assert_eq!(result.category_map.len(), 0);
  }

  #[test]
  fn ignores_invalid_category_objects() {
    let result = build_search_query(
      "test",
      Some(&[custom("invalid", &[])]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(result.query, "test");
    assert_eq!(result.category_map.len(), 0);
  }

  fn domains(list: &[&str]) -> Vec<String> {
    list.iter().map(|d| d.to_string()).collect()
  }

  #[test]
  fn adds_include_domain_filters_without_a_parenthesized_group() {
    let include = domains(&["firecrawl.dev", "docs.firecrawl.dev"]);
    let result = build_search_query(
      "web scraping",
      None,
      &DomainFilterOptions {
        include_domains: Some(&include),
        exclude_domains: None,
      },
    );
    assert_eq!(
      result.query,
      "web scraping site:firecrawl.dev OR site:docs.firecrawl.dev"
    );
    assert!(!result.query.contains('('));
    assert_eq!(result.category_map.len(), 0);
  }

  #[test]
  fn adds_a_single_include_domain_filter_without_parens_or_or() {
    let include = domains(&["linkedin.com"]);
    let result = build_search_query(
      "web scraping",
      None,
      &DomainFilterOptions {
        include_domains: Some(&include),
        exclude_domains: None,
      },
    );
    assert_eq!(result.query, "web scraping site:linkedin.com");
    assert_eq!(result.category_map.len(), 0);
  }

  #[test]
  fn adds_exclude_domain_filters() {
    let exclude = domains(&["example.com", "spam.example.com"]);
    let result = build_search_query(
      "web scraping",
      None,
      &DomainFilterOptions {
        include_domains: None,
        exclude_domains: Some(&exclude),
      },
    );
    assert_eq!(
      result.query,
      "web scraping -site:example.com -site:spam.example.com"
    );
    assert_eq!(result.category_map.len(), 0);
  }

  #[test]
  fn ignores_empty_domain_filter_arrays() {
    let empty = domains(&[]);
    let result = build_search_query(
      "web scraping",
      None,
      &DomainFilterOptions {
        include_domains: Some(&empty),
        exclude_domains: Some(&empty),
      },
    );
    assert_eq!(result.query, "web scraping");
    assert_eq!(result.category_map.len(), 0);
  }

  #[test]
  fn combines_categories_with_domain_filters() {
    let include = domains(&["firecrawl.dev"]);
    let result = build_search_query(
      "web scraping",
      Some(&[simple("pdf")]),
      &DomainFilterOptions {
        include_domains: Some(&include),
        exclude_domains: None,
      },
    );
    assert_eq!(result.query, "web scraping filetype:pdf site:firecrawl.dev");
    assert_eq!(result.category_map.get("__pdf__"), Some("pdf"));
  }

  fn test_category_map() -> CategoryMap {
    let mut map = CategoryMap::new();
    map.set("github.com", "github");
    map.set("arxiv.org", "research");
    map.set("nature.com", "research");
    map.set("ieee.org", "research");
    map
  }

  #[test]
  fn identifies_github_urls() {
    let map = test_category_map();
    assert_eq!(
      get_category_from_url("https://github.com/user/repo", &map),
      Some("github".to_string())
    );
    assert_eq!(
      get_category_from_url("https://www.github.com/user/repo", &map),
      Some("github".to_string())
    );
    assert_eq!(
      get_category_from_url("http://github.com/user/repo", &map),
      Some("github".to_string())
    );
  }

  #[test]
  fn identifies_research_urls_from_category_map() {
    let map = test_category_map();
    assert_eq!(
      get_category_from_url("https://arxiv.org/abs/2024.12345", &map),
      Some("research".to_string())
    );
    assert_eq!(
      get_category_from_url("https://www.nature.com/articles/s12345", &map),
      Some("research".to_string())
    );
    assert_eq!(
      get_category_from_url("https://ieeexplore.ieee.org/document/12345", &map),
      Some("research".to_string())
    );
  }

  #[test]
  fn returns_none_for_unknown_urls() {
    let map = test_category_map();
    assert_eq!(get_category_from_url("https://example.com", &map), None);
    assert_eq!(get_category_from_url("https://google.com", &map), None);
  }

  #[test]
  fn handles_invalid_urls_gracefully() {
    let map = test_category_map();
    assert_eq!(get_category_from_url("not-a-url", &map), None);
    assert_eq!(get_category_from_url("", &map), None);
    assert_eq!(get_category_from_url("ftp://example.com", &map), None);
  }

  #[test]
  fn is_case_insensitive() {
    let map = test_category_map();
    assert_eq!(
      get_category_from_url("https://GitHub.com/user/repo", &map),
      Some("github".to_string())
    );
    assert_eq!(
      get_category_from_url("https://ArXiv.org/abs/2024.12345", &map),
      Some("research".to_string())
    );
  }

  #[test]
  fn works_with_subdomains() {
    let map = test_category_map();
    assert_eq!(
      get_category_from_url("https://api.github.com/user/repo", &map),
      Some("github".to_string())
    );
    assert_eq!(
      get_category_from_url("https://export.arxiv.org/abs/2024.12345", &map),
      Some("research".to_string())
    );
  }

  #[test]
  fn works_with_empty_category_map() {
    let map = CategoryMap::new();
    // GitHub is hardcoded, so it should still work
    assert_eq!(
      get_category_from_url("https://github.com/user/repo", &map),
      Some("github".to_string())
    );
    // Others should return undefined
    assert_eq!(
      get_category_from_url("https://arxiv.org/abs/2024.12345", &map),
      None
    );
  }

  #[test]
  fn returns_array_of_default_research_sites() {
    let sites = get_default_research_sites();
    assert!(!sites.is_empty());
    assert!(sites.contains(&"arxiv.org"));
    assert!(sites.contains(&"nature.com"));
    assert!(sites.contains(&"ieee.org"));
    assert!(sites.contains(&"scholar.google.com"));
    let again = get_default_research_sites();
    assert_eq!(sites, again);
  }

  #[test]
  fn handles_complex_real_world_query() {
    let result = build_search_query(
      "machine learning \"neural networks\" site:stackoverflow.com",
      Some(&[simple("research")]),
      &DomainFilterOptions::default(),
    );
    assert!(
      result
        .query
        .contains("machine learning \"neural networks\" site:stackoverflow.com")
    );
    assert!(result.query.contains("(site:arxiv.org OR "));

    let github_url = "https://github.com/tensorflow/tensorflow";
    let arxiv_url = "https://arxiv.org/abs/2024.12345";
    assert_eq!(
      get_category_from_url(github_url, &result.category_map),
      Some("github".to_string())
    );
    assert_eq!(
      get_category_from_url(arxiv_url, &result.category_map),
      Some("research".to_string())
    );
  }

  #[test]
  fn handles_empty_query_with_categories() {
    let result = build_search_query("", Some(&[simple("pdf")]), &DomainFilterOptions::default());
    assert_eq!(result.query, " filetype:pdf");
  }

  #[test]
  fn builds_correct_query_for_multiple_custom_research_sites() {
    let custom_sites = vec![
      "pubmed.ncbi.nlm.nih.gov".to_string(),
      "biorxiv.org".to_string(),
      "medrxiv.org".to_string(),
    ];
    let result = build_search_query(
      "COVID-19 research",
      Some(&[CategoryOption::WithSites {
        kind: "research".to_string(),
        sites: Some(custom_sites.clone()),
      }]),
      &DomainFilterOptions::default(),
    );
    assert_eq!(
      result.query,
      "COVID-19 research (site:pubmed.ncbi.nlm.nih.gov OR site:biorxiv.org OR site:medrxiv.org)"
    );
    for site in &custom_sites {
      assert_eq!(result.category_map.get(site), Some("research"));
    }
  }

  #[test]
  fn detects_categories_and_keeps_map_set_semantics() {
    assert!(has_category(Some(&[simple("pdf")]), "pdf"));
    assert!(has_category(
      Some(&[CategoryOption::WithSites {
        kind: "research".to_string(),
        sites: None,
      }]),
      "research"
    ));
    assert!(!has_category(Some(&[simple("pdf")]), "research"));
    assert!(!has_category(None, "github"));

    let mut map = CategoryMap::new();
    map.set("a.com", "research");
    map.set("a.com", "pdf");
    assert_eq!(map.get("a.com"), Some("pdf"));
    assert_eq!(map.len(), 1);
  }
}
