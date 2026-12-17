//! Crawler options, ported from the `crawlerOptions` zod schema in
//! `apps/api/src/controllers/v2/types.ts` plus the path-pattern caps from
//! `apps/api/src/lib/crawl-regex.ts`.
//!
//! The struct accepts both spellings the original API uses: the v2 request
//! form (`includePaths`, `excludePaths`, `crawlEntireDomain`,
//! `allowExternalLinks`, `sitemap: "include"|...`) and the stored/v0 form
//! (`includes`, `excludes`, `allowBackwardCrawling`,
//! `allowExternalContentLinks`, `ignoreSitemap`, `sitemapOnly`, …) that
//! `toV0CrawlerOptions` produces and the workers persist.

use serde::{Deserialize, Serialize};

use firecrawl_core::crawler::validate_regexes;

/// Per-field cap on includePaths/excludePaths pattern count. Ported from
/// `MAX_PATH_PATTERNS`.
pub const MAX_PATH_PATTERNS: usize = 1000;

/// Per-pattern length cap. Ported from `MAX_PATH_PATTERN_LENGTH`.
pub const MAX_PATH_PATTERN_LENGTH: usize = 2000;

/// Request-wide cap on the total number of patterns across both fields.
/// Ported from `MAX_TOTAL_PATH_PATTERNS`.
pub const MAX_TOTAL_PATH_PATTERNS: usize = 1000;

/// Request-wide cap on the total number of pattern characters across both
/// fields. Ported from `MAX_TOTAL_PATH_PATTERN_CHARS`.
pub const MAX_TOTAL_PATH_PATTERN_CHARS: usize = 100_000;

/// The `sitemap` enum of the v2 request schema: skip sitemap discovery
/// entirely, include it alongside page links, or use it exclusively.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SitemapMode {
  Skip,
  Include,
  Only,
}

impl SitemapMode {
  /// The wire spelling, matching `z.enum(["skip", "include", "only"])`.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Skip => "skip",
      Self::Include => "include",
      Self::Only => "only",
    }
  }
}

/// Crawler options for a crawl or map request. Defaults mirror the zod
/// `prefault`s exactly; unknown JSON fields are ignored (the original's
/// `z.strictObject` rejection happens in the server's request validation, and
/// the stored form carries extra fields like `maxCrawledLinks`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlerOptions {
  /// `includePaths` (stored spelling: `includes`).
  pub include_paths: Vec<String>,
  /// `excludePaths` (stored spelling: `excludes`).
  pub exclude_paths: Vec<String>,
  /// Stored/v0 `maxDepth`; the v2 request layer pins 9999 via
  /// `toV0CrawlerOptions`. `None` falls back to the crawl default of 10.
  pub max_depth: Option<u32>,
  /// `maxDiscoveryDepth`: how many hops from the start URL may be crawled.
  pub max_discovery_depth: Option<u32>,
  /// `limit` (stored spelling: `maxCrawledLinks`), default 10 000.
  pub limit: u32,
  /// `crawlEntireDomain` (stored spelling: `allowBackwardCrawling`).
  pub crawl_entire_domain: Option<bool>,
  /// `allowExternalLinks` (stored spelling: `allowExternalContentLinks`),
  /// default false.
  pub allow_external_links: bool,
  /// `allowSubdomains`, default false.
  pub allow_subdomains: bool,
  /// `ignoreRobotsTxt`, default false.
  pub ignore_robots_txt: bool,
  /// `robotsUserAgent`: the robots.txt token to match rules for.
  pub robots_user_agent: Option<String>,
  /// The sitemap mode, reconciled with the stored `ignoreSitemap` /
  /// `sitemapOnly` booleans on deserialization.
  pub sitemap: SitemapMode,
  /// Derived mirror of `sitemap == Skip`, kept for the stored spelling.
  pub ignore_sitemap: bool,
  /// Derived mirror of `sitemap == Only`, kept for the stored spelling.
  pub sitemap_only: bool,
  /// `deduplicateSimilarURLs`, default true.
  pub deduplicate_similar_urls: bool,
  /// `ignoreQueryParameters`, default false.
  pub ignore_query_parameters: bool,
  /// `regexOnFullURL`, default false.
  #[serde(rename = "regexOnFullURL")]
  pub regex_on_full_url: bool,
  /// Kept for API compatibility with the pinned contract; not part of the
  /// current upstream schema.
  pub max_cards: Option<u32>,
  /// `delay` in seconds — `z.number()`, so fractional seconds are valid.
  pub delay: Option<f64>,
  /// Stored `currentDiscoveryDepth`, bumped by 1 per discovered job.
  pub current_discovery_depth: u32,
}

impl Default for CrawlerOptions {
  fn default() -> Self {
    Self {
      include_paths: Vec::new(),
      exclude_paths: Vec::new(),
      max_depth: None,
      max_discovery_depth: None,
      limit: 10_000,
      crawl_entire_domain: None,
      allow_external_links: false,
      allow_subdomains: false,
      ignore_robots_txt: false,
      robots_user_agent: None,
      sitemap: SitemapMode::Include,
      ignore_sitemap: false,
      sitemap_only: false,
      deduplicate_similar_urls: true,
      ignore_query_parameters: false,
      regex_on_full_url: false,
      max_cards: None,
      delay: None,
      current_discovery_depth: 0,
    }
  }
}

impl<'de> Deserialize<'de> for CrawlerOptions {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: serde::Deserializer<'de>,
  {
    // The raw form mirrors the public struct with every field optional so the
    // legacy `ignoreSitemap`/`sitemapOnly` booleans can be folded into the
    // canonical `sitemap` enum before construction.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Raw {
      #[serde(default, alias = "includes")]
      include_paths: Vec<String>,
      #[serde(default, alias = "excludes")]
      exclude_paths: Vec<String>,
      #[serde(default, deserialize_with = "firecrawl_types::jsnum::option_u32")]
      max_depth: Option<u32>,
      #[serde(default, deserialize_with = "firecrawl_types::jsnum::option_u32")]
      max_discovery_depth: Option<u32>,
      #[serde(
        default = "default_limit",
        deserialize_with = "firecrawl_types::jsnum::u32"
      )]
      limit: u32,
      #[serde(default, alias = "allowBackwardCrawling")]
      crawl_entire_domain: Option<bool>,
      #[serde(default, alias = "allowExternalContentLinks")]
      allow_external_links: bool,
      #[serde(default)]
      allow_subdomains: bool,
      #[serde(default)]
      ignore_robots_txt: bool,
      #[serde(default)]
      robots_user_agent: Option<String>,
      #[serde(default)]
      sitemap: Option<SitemapMode>,
      #[serde(default)]
      ignore_sitemap: bool,
      #[serde(default)]
      sitemap_only: bool,
      #[serde(default = "default_true")]
      deduplicate_similar_urls: bool,
      #[serde(default)]
      ignore_query_parameters: bool,
      #[serde(default)]
      #[serde(rename = "regexOnFullURL")]
      regex_on_full_url: bool,
      #[serde(default, deserialize_with = "firecrawl_types::jsnum::option_u32")]
      max_cards: Option<u32>,
      /// `delay` is `z.number()` in the schema: fractional seconds allowed.
      #[serde(default)]
      delay: Option<f64>,
      #[serde(default, deserialize_with = "firecrawl_types::jsnum::u32")]
      current_discovery_depth: u32,
    }

    fn default_limit() -> u32 {
      10_000
    }

    fn default_true() -> bool {
      true
    }

    let raw = Raw::deserialize(deserializer)?;
    let sitemap = if raw.sitemap_only {
      SitemapMode::Only
    } else if raw.ignore_sitemap {
      SitemapMode::Skip
    } else {
      raw.sitemap.unwrap_or(SitemapMode::Include)
    };

    Ok(Self {
      include_paths: raw.include_paths,
      exclude_paths: raw.exclude_paths,
      max_depth: raw.max_depth,
      max_discovery_depth: raw.max_discovery_depth,
      limit: raw.limit,
      crawl_entire_domain: raw.crawl_entire_domain,
      allow_external_links: raw.allow_external_links,
      allow_subdomains: raw.allow_subdomains,
      ignore_robots_txt: raw.ignore_robots_txt,
      robots_user_agent: raw.robots_user_agent,
      ignore_sitemap: sitemap == SitemapMode::Skip,
      sitemap_only: sitemap == SitemapMode::Only,
      sitemap,
      deduplicate_similar_urls: raw.deduplicate_similar_urls,
      ignore_query_parameters: raw.ignore_query_parameters,
      regex_on_full_url: raw.regex_on_full_url,
      max_cards: raw.max_cards,
      delay: raw.delay,
      current_discovery_depth: raw.current_discovery_depth,
    })
  }
}

impl CrawlerOptions {
  /// `allowBackwardCrawling`: the stored spelling of `crawlEntireDomain`.
  pub fn allow_backward_crawling(&self) -> bool {
    self.crawl_entire_domain.unwrap_or(false)
  }

  /// `allowExternalContentLinks`: the stored spelling of `allowExternalLinks`.
  pub fn allow_external_content_links(&self) -> bool {
    self.allow_external_links
  }

  /// The stored spelling of `includePaths`.
  pub fn includes(&self) -> &[String] {
    &self.include_paths
  }

  /// The stored spelling of `excludePaths`.
  pub fn excludes(&self) -> &[String] {
    &self.exclude_paths
  }

  /// Updates the sitemap mode, keeping the derived booleans consistent.
  pub fn set_sitemap(&mut self, mode: SitemapMode) {
    self.sitemap = mode;
    self.ignore_sitemap = mode == SitemapMode::Skip;
    self.sitemap_only = mode == SitemapMode::Only;
  }

  /// The zod refinements the schema applies to a crawler request: the
  /// path-pattern caps and regex syntax from `lib/crawl-regex.ts`, and the
  /// `delay` bounds from the schema itself. Returns the first issue's
  /// message, matching how the controllers surface them.
  pub fn validate(&self) -> Result<(), String> {
    let issues = validate_path_patterns(&self.include_paths, &self.exclude_paths);
    if let Some(issue) = issues.first() {
      return Err(issue.clone());
    }
    if let Some(delay) = self.delay {
      if delay <= 0.0 {
        return Err("delay must be a positive number".to_string());
      }
      if delay > 60.0 {
        return Err(
          "The delay parameter is measured in seconds and cannot exceed 60 seconds.".to_string(),
        );
      }
    }
    Ok(())
  }
}

/// Validates includePaths/excludePaths as a unit: the per-field caps, the
/// request-wide budget, then each pattern against the engine's regex flavor.
/// Ported from `collectPathPatternIssues` (shape and count caps) and
/// `fieldRegexIssues` (messages).
pub fn validate_path_patterns(include_paths: &[String], exclude_paths: &[String]) -> Vec<String> {
  let fields: [(&str, &[String]); 2] = [
    ("includePaths", include_paths),
    ("excludePaths", exclude_paths),
  ];

  let mut issues = Vec::new();
  for (_, patterns) in fields {
    if patterns.len() > MAX_PATH_PATTERNS {
      issues.push(format!(
        "includePaths and excludePaths each accept at most {MAX_PATH_PATTERNS} patterns."
      ));
    }
    if patterns
      .iter()
      .any(|pattern| pattern.len() > MAX_PATH_PATTERN_LENGTH)
    {
      issues.push(format!(
        "Each includePaths/excludePaths pattern must be at most {MAX_PATH_PATTERN_LENGTH} characters."
      ));
    }
  }
  if !issues.is_empty() {
    return issues;
  }

  let total_count = include_paths.len().saturating_add(exclude_paths.len());
  if total_count > MAX_TOTAL_PATH_PATTERNS {
    return vec![format!(
      "includePaths and excludePaths together accept at most {MAX_TOTAL_PATH_PATTERNS} patterns (got {total_count})."
    )];
  }
  let total_chars = include_paths
    .iter()
    .chain(exclude_paths.iter())
    .fold(0usize, |sum, pattern| sum.saturating_add(pattern.len()));
  if total_chars > MAX_TOTAL_PATH_PATTERN_CHARS {
    return vec![format!(
      "includePaths and excludePaths together accept at most {MAX_TOTAL_PATH_PATTERN_CHARS} characters of patterns (got {total_chars})."
    )];
  }

  for (field, patterns) in fields {
    for error in validate_regexes(patterns.to_vec()) {
      let summary = summarize_regex_error(&error.error);
      issues.push(format!(
        "Invalid {field} pattern {}: {summary}. {field} patterns use Rust regex (RE2-style) syntax.{}",
        serde_json::to_string(&error.pattern).unwrap_or_else(|_| error.pattern.clone()),
        regex_error_hint(&summary),
      ));
    }
  }
  issues
}

/// Ported from `summarizeRegexError`: the last `error:` line, or the first
/// line, with the prefix stripped.
fn summarize_regex_error(error: &str) -> String {
  let line = error
    .lines()
    .map(str::trim)
    .rev()
    .find(|line| line.starts_with("error:"))
    .or_else(|| error.lines().next());
  match line {
    Some(line) => line
      .strip_prefix("error:")
      .map(str::trim)
      .unwrap_or(line.trim())
      .to_string(),
    None => error.to_string(),
  }
}

/// Ported from `regexErrorHint`: an actionable hint for the errors where the
/// fix is not obvious from the engine's own message.
fn regex_error_hint(summary: &str) -> String {
  let lowered = summary.to_ascii_lowercase();
  if lowered.contains("look-around")
    || lowered.contains("look-ahead")
    || lowered.contains("look-behind")
    || lowered.contains("backreference")
  {
    return " Rewrite the pattern using only constructs the engine supports, for example by listing the paths to keep in includePaths instead.".to_string();
  }
  if lowered.contains("exceeds size limit") {
    return " The pattern expands to too many states when compiled, usually because of large or stacked counted repetitions such as {1000} or {5}{5}{5}. Lower the counts or use unbounded quantifiers like + and * instead.".to_string();
  }
  if lowered.contains("unicode not allowed") {
    return r" Patterns are matched against percent-encoded ASCII URLs, so Unicode-only constructs such as \p{..} classes or non-ASCII characters inside [...] can never match. Remove them or match the percent-encoded form instead.".to_string();
  }
  String::new()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn defaults_match_the_zod_schema() {
    let options = CrawlerOptions::default();
    assert!(options.include_paths.is_empty());
    assert!(options.exclude_paths.is_empty());
    assert_eq!(options.limit, 10_000);
    assert_eq!(options.sitemap, SitemapMode::Include);
    assert!(!options.allow_external_links);
    assert!(!options.allow_subdomains);
    assert!(!options.ignore_robots_txt);
    assert!(!options.ignore_sitemap);
    assert!(!options.sitemap_only);
    assert!(options.deduplicate_similar_urls);
    assert!(!options.ignore_query_parameters);
    assert!(!options.regex_on_full_url);
    assert_eq!(options.current_discovery_depth, 0);
    assert!(options.validate().is_ok());
  }

  #[test]
  fn parses_the_v2_request_spelling() {
    let json = r#"{
      "includePaths": ["^/docs"],
      "excludePaths": ["^/private"],
      "limit": 500,
      "crawlEntireDomain": true,
      "allowExternalLinks": true,
      "allowSubdomains": true,
      "ignoreRobotsTxt": true,
      "sitemap": "only",
      "maxDiscoveryDepth": 3,
      "regexOnFullURL": true
    }"#;
    let parsed = serde_json::from_str::<CrawlerOptions>(json);
    assert!(parsed.is_ok());
    let options = parsed.unwrap_or_default();
    assert_eq!(options.include_paths, vec!["^/docs"]);
    assert_eq!(options.exclude_paths, vec!["^/private"]);
    assert_eq!(options.limit, 500);
    assert!(options.allow_backward_crawling());
    assert!(options.allow_external_links);
    assert!(options.allow_subdomains);
    assert!(options.ignore_robots_txt);
    assert_eq!(options.sitemap, SitemapMode::Only);
    assert!(options.sitemap_only);
    assert!(!options.ignore_sitemap);
    assert_eq!(options.max_discovery_depth, Some(3));
    assert!(options.regex_on_full_url);
  }

  #[test]
  fn parses_the_stored_v0_spelling() {
    // The shape `toV0CrawlerOptions` writes and the workers read back,
    // including fields this struct ignores.
    let json = r#"{
      "includes": ["^/blog"],
      "excludes": [],
      "maxDepth": 9999,
      "limit": 100,
      "allowBackwardCrawling": true,
      "allowExternalContentLinks": false,
      "allowSubdomains": false,
      "ignoreRobotsTxt": false,
      "ignoreSitemap": true,
      "sitemapOnly": false,
      "currentDiscoveryDepth": 2,
      "maxCrawledLinks": 7,
      "timeout": 30000
    }"#;
    let parsed = serde_json::from_str::<CrawlerOptions>(json);
    assert!(parsed.is_ok());
    let options = parsed.unwrap_or_default();
    assert_eq!(options.include_paths, vec!["^/blog"]);
    assert_eq!(options.max_depth, Some(9999));
    assert_eq!(options.limit, 100);
    assert!(options.allow_backward_crawling());
    assert_eq!(options.sitemap, SitemapMode::Skip);
    assert!(options.ignore_sitemap);
    assert!(!options.sitemap_only);
    assert_eq!(options.current_discovery_depth, 2);
  }

  #[test]
  fn sitemap_only_wins_over_ignore_sitemap_when_both_spellings_present() {
    let json = r#"{ "ignoreSitemap": true, "sitemapOnly": true }"#;
    let options = serde_json::from_str::<CrawlerOptions>(json).unwrap_or_default();
    assert_eq!(options.sitemap, SitemapMode::Only);
  }

  #[test]
  fn serializes_camel_case_and_round_trips() {
    let options = CrawlerOptions {
      include_paths: vec!["^/a".to_string()],
      limit: 5,
      sitemap: SitemapMode::Skip,
      // Derived mirror of `sitemap == Skip`, kept consistent like the
      // deserializer and `set_sitemap` keep it.
      ignore_sitemap: true,
      ..CrawlerOptions::default()
    };
    let serialized = serde_json::to_string(&options);
    assert!(serialized.is_ok());
    let serialized = serialized.unwrap_or_default();
    assert!(serialized.contains("\"includePaths\":[\"^/a\"]"));
    assert!(serialized.contains("\"limit\":5"));
    assert!(serialized.contains("\"sitemap\":\"skip\""));
    assert!(serialized.contains("\"ignoreSitemap\":true"));
    let round: Result<CrawlerOptions, _> = serde_json::from_str(&serialized);
    assert!(round.is_ok());
    assert_eq!(round.unwrap_or_default(), options);
  }

  #[test]
  fn delay_must_be_positive_and_at_most_sixty() {
    let mut options = CrawlerOptions {
      delay: Some(0.0),
      ..Default::default()
    };
    assert!(options.validate().is_err());
    options.delay = Some(61.0);
    assert!(
      options
        .validate()
        .is_err_and(|message| message.contains("cannot exceed 60 seconds"))
    );
    options.delay = Some(60.0);
    assert!(options.validate().is_ok());
  }

  #[test]
  fn path_pattern_caps_are_enforced() {
    let many: Vec<String> = (0..1001).map(|i| format!("/p{i}")).collect();
    let over_count = validate_path_patterns(&many, &[]);
    assert!(
      over_count
        .first()
        .is_some_and(|message| message.contains("at most 1000 patterns"))
    );

    let long = vec![format!("/{}", "a".repeat(2001))];
    let over_length = validate_path_patterns(&long, &[]);
    assert!(
      over_length
        .first()
        .is_some_and(|message| message.contains("at most 2000 characters"))
    );

    let one: Vec<String> = (0..1000).map(|i| format!("/p{i}")).collect();
    let both: Vec<String> = (0..2).map(|i| format!("/q{i}")).collect();
    let over_total = validate_path_patterns(&one, &both);
    assert!(
      over_total
        .first()
        .is_some_and(|message| message.contains("together accept at most 1000 patterns"))
    );

    // 60 patterns of exactly 2000 characters stay under every per-field cap
    // (count, per-pattern length, total count) but exceed the request-wide
    // 100k characters-of-patterns budget.
    let wide = vec!["a".repeat(2_000); 60];
    let over_chars = validate_path_patterns(&wide, &[]);
    assert!(
      over_chars
        .first()
        .is_some_and(|message| message.contains("characters of patterns"))
    );
  }

  #[test]
  fn invalid_regex_syntax_is_rejected_with_a_hint() {
    let issues = validate_path_patterns(&[], &[r"(?=x)".to_string()]);
    assert_eq!(issues.len(), 1);
    let message = issues.first().map(String::as_str).unwrap_or_default();
    assert!(message.contains(r#"Invalid excludePaths pattern "(?=x)""#));
    assert!(message.contains("look-around"));
    assert!(message.contains("listing the paths to keep in includePaths instead"));

    // Stacked counted repetitions expand past the engine's compiled-size
    // bound; whatever the engine's exact wording, the pattern is rejected.
    let size = validate_path_patterns(&[r"a{1000}{1000}{1000}".to_string()], &[]);
    assert!(
      size
        .first()
        .is_some_and(|message| message.contains("Invalid includePaths pattern"))
    );

    assert!(validate_path_patterns(&["^/docs".to_string()], &[]).is_empty());
  }
}
