//! The web crawler, ported from `apps/api/src/scraper/WebScraper/crawler.ts`
//! (the `WebCrawler` class) and
//! `apps/api/src/scraper/WebScraper/utils/maxDepthUtils.ts`, plus
//! `extractBaseDomain` from `apps/api/src/lib/url-utils.ts`.
//!
//! Link filtering itself lives in `firecrawl_core::crawler::filter_links` /
//! `filter_url`; this module owns the crawl's state (base URL, robots.txt
//! cache, sitemap bookkeeping, the link budget) and the discovery flows:
//! `get_links` (fetch a page, extract links, filter them, sitemap on the
//! origin's first fetch) and `try_get_sitemap` (the sitemap source probe).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use firecrawl_core::crawler::{FilterLinksCall, FilterUrlCall, FilterUrlResult};
use firecrawl_types::{Config, ScrapeFailure, ScrapeOptions};
use url::Url;

use crate::lock;
use crate::markdown::is_markdown_content_type;
use crate::options::{CrawlerOptions, SitemapMode};
use firecrawl_types::net::{GuardedClient, GuardedSendError};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::robots::{RobotsTxtChecker, create_robots_checker, fetch_robots_txt};
use crate::scope::{describe_crawl_scope, get_crawl_scope};
use crate::sitemap::SITEMAP_TIMEOUT;

/// Ported from `SITEMAP_LIMIT` in `WebScraper/crawler.ts`.
pub const SITEMAP_LIMIT: usize = 25;

/// Ported from `SITEMAP_FETCH_CONCURRENCY` in `WebScraper/crawler.ts`.
pub const SITEMAP_FETCH_CONCURRENCY: usize = 3;

/// The default crawl depth when none was configured (`maxCrawledDepth ?? 10`
/// in `crawlToCrawler`).
const DEFAULT_MAX_DEPTH: u32 = 10;

/// Redirects allowed per fetch (the original crawler's axios agent allowed
/// 20).
const MAX_REDIRECTS: usize = 20;

/// Connections kept per host (the original crawler's axios agent pinned
/// `maxSockets: 2`); enforced as two concurrent fetches per crawler plus the
/// pool's idle cap.
const MAX_CONNECTIONS: usize = 2;

/// Page-fetch timeout (milliseconds) when the scrape options carry none.
const DEFAULT_PAGE_TIMEOUT_MS: u64 = 60_000;

/// The user agent crawls present themselves with; it is also the default
/// robots.txt agent upstream matches rules for.
pub const DEFAULT_USER_AGENT: &str = "FireCrawlAgent";

/// File extensions the crawler refuses to discover. Ported from
/// `WebCrawler.isFile` — `.pdf`, `.docx` and `.xml` are deliberately absent,
/// like upstream.
pub const FILE_EXTENSIONS: &[&str] = &[
  ".png", ".jpg", ".jpeg", ".gif", ".css", ".js", ".ico", ".svg", ".tiff", ".zip", ".exe", ".dmg",
  ".mp4", ".mp3", ".wav", ".pptx", ".xlsx", ".avi", ".flv", ".woff", ".ttf", ".woff2", ".webp",
  ".inc",
];

/// Ported from `getURLDepth` in `WebScraper/utils/maxDepthUtils.ts`: the
/// number of path segments, not counting `index.php`/`index.html`.
/// Unparseable URLs count as depth 0.
pub fn get_url_depth(url: &str) -> u32 {
  match Url::parse(url) {
    Ok(parsed) => u32::try_from(
      parsed
        .path()
        .split('/')
        .filter(|segment| {
          !segment.is_empty() && *segment != "index.php" && *segment != "index.html"
        })
        .count(),
    )
    .unwrap_or(u32::MAX),
    Err(_) => 0,
  }
}

/// Ported from `getAdjustedMaxDepth`: the configured maxDepth counts from the
/// seed URL's own depth, so a seed at `/pages/articles` with maxDepth 2
/// allows four levels below the root.
pub fn get_adjusted_max_depth(url: &str, max_crawl_depth: u32) -> u32 {
  let base_depth = get_url_depth(url);
  max_crawl_depth.saturating_add(base_depth)
}

/// Ported from `WebCrawler.isFile`: URLs pointing at non-document file types
/// are never crawled.
pub fn is_file(url: &str) -> bool {
  let url_without_query = url.split('?').next().unwrap_or_default();
  let lowered = url_without_query.to_ascii_lowercase();
  FILE_EXTENSIONS
    .iter()
    .any(|extension| lowered.ends_with(extension))
}

/// Ported from `extractBaseDomain` in `apps/api/src/lib/url-utils.ts`: the
/// registrable domain of the URL's host, or `None` when there is none. The
/// original resolves through tldts with private domains enabled; this uses
/// the same public suffix list data `firecrawl-core` uses.
pub fn extract_base_domain(url: &str) -> Option<String> {
  let parsed = Url::parse(url).ok()?;
  // An IP address has no registrable domain.
  let host = parsed.domain()?;
  psl::domain_str(host).map(str::to_string)
}

/// Ported from `normalizeSitemapUrl`: the dedupe key for sitemap links —
/// scheme and `www.` dropped, one trailing slash dropped.
pub fn normalize_sitemap_url(url: &str) -> String {
  let without_scheme = url
    .strip_prefix("https://")
    .or_else(|| url.strip_prefix("http://"))
    .unwrap_or(url);
  let without_www = without_scheme
    .strip_prefix("www.")
    .unwrap_or(without_scheme);
  without_www
    .strip_suffix('/')
    .unwrap_or(without_www)
    .to_string()
}

/// Every denial reason the link filter can produce. Ported from the
/// `DenialReason` enum; [`DenialReason::message`] carries the enum's value
/// (the static user-facing message) verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialReason {
  DepthLimit,
  ExcludePattern,
  IncludePattern,
  RobotsTxt,
  FileType,
  UrlParseError,
  BackwardCrawling,
  SocialMedia,
  ExternalLink,
  SectionLink,
  NonWebProtocol,
}

impl DenialReason {
  /// The core filter's denial key.
  pub const fn key(self) -> &'static str {
    match self {
      Self::DepthLimit => "DEPTH_LIMIT",
      Self::ExcludePattern => "EXCLUDE_PATTERN",
      Self::IncludePattern => "INCLUDE_PATTERN",
      Self::RobotsTxt => "ROBOTS_TXT",
      Self::FileType => "FILE_TYPE",
      Self::UrlParseError => "URL_PARSE_ERROR",
      Self::BackwardCrawling => "BACKWARD_CRAWLING",
      Self::SocialMedia => "SOCIAL_MEDIA",
      Self::ExternalLink => "EXTERNAL_LINK",
      Self::SectionLink => "SECTION_LINK",
      Self::NonWebProtocol => "NON_WEB_PROTOCOL",
    }
  }

  /// The static user-facing message, the enum's value in the original.
  pub const fn message(self) -> &'static str {
    match self {
      Self::DepthLimit => {
        "This URL exceeds the maximum crawl depth you configured. The URL's depth (number of path segments) is greater than the maxDepth parameter. To crawl this URL, increase the maxDepth value in your crawl request."
      }
      Self::ExcludePattern => {
        "This URL's path matches one of the regex patterns you provided in the excludePaths parameter. URLs matching excludePaths are intentionally skipped during crawling. If this URL should be crawled, adjust your excludePaths patterns."
      }
      Self::IncludePattern => {
        "This URL's path does not match any of the regex patterns you provided in the includePaths parameter. When includePaths is specified, only URLs matching at least one pattern are crawled. If this URL should be crawled, add a matching pattern to includePaths or remove the includePaths restriction."
      }
      Self::RobotsTxt => {
        "This URL is blocked by the website's robots.txt file, which instructs crawlers not to access this page. Firecrawl respects robots.txt by default. To crawl this URL anyway, set ignoreRobotsTxt: true in your crawl request (note: this may violate the website's crawling policies)."
      }
      Self::FileType => {
        "This URL points to a file type that Firecrawl does not crawl (e.g., images, videos, fonts, archives). Firecrawl automatically skips non-document file extensions like .png, .jpg, .mp4, .zip, .css, .js, etc."
      }
      Self::UrlParseError => {
        "This URL could not be parsed as a valid URL. The URL may be malformed, contain invalid characters, or use an unsupported format. Please verify the URL is correctly formatted."
      }
      Self::BackwardCrawling => {
        "This URL is outside the initial URL's path hierarchy, and backward crawling is disabled. By default, Firecrawl only crawls URLs that are 'below' or 'within' the starting URL path. To crawl this URL, either set allowBackwardCrawling: true or set crawlEntireDomain: true to crawl the entire domain."
      }
      Self::SocialMedia => {
        "This URL points to a social media platform or is an email link. Firecrawl automatically skips social media links and mailto: links during crawling."
      }
      Self::ExternalLink => {
        "This URL points to a different domain than the one being crawled, and external links are disabled. By default, Firecrawl only crawls URLs on the same domain as the starting URL. To crawl external links, set allowExternalLinks: true in your crawl request."
      }
      Self::SectionLink => {
        "This URL contains a section anchor (#) and points to a specific section of a page rather than a separate page. Firecrawl treats these as duplicates of the base URL and skips them to avoid crawling the same content multiple times."
      }
      Self::NonWebProtocol => {
        "This URL uses a non-web protocol (such as mailto:, tel:, ftp:, ssh:, file:, or telnet:) that Firecrawl cannot scrape. Firecrawl only supports HTTP and HTTPS protocols."
      }
    }
  }
}

/// `DENIAL_REASON_BY_KEY.get(value) ?? value`: the static message for a
/// known denial key, or the key itself.
pub fn static_denial_message(value: &str) -> String {
  let message = match value {
    "DEPTH_LIMIT" => DenialReason::DepthLimit.message(),
    "EXCLUDE_PATTERN" => DenialReason::ExcludePattern.message(),
    "INCLUDE_PATTERN" => DenialReason::IncludePattern.message(),
    "ROBOTS_TXT" => DenialReason::RobotsTxt.message(),
    "FILE_TYPE" => DenialReason::FileType.message(),
    "URL_PARSE_ERROR" => DenialReason::UrlParseError.message(),
    "BACKWARD_CRAWLING" => DenialReason::BackwardCrawling.message(),
    "SOCIAL_MEDIA" => DenialReason::SocialMedia.message(),
    "EXTERNAL_LINK" => DenialReason::ExternalLink.message(),
    "SECTION_LINK" => DenialReason::SectionLink.message(),
    "NON_WEB_PROTOCOL" => DenialReason::NonWebProtocol.message(),
    other => return other.to_string(),
  };
  message.to_string()
}

fn discovery_depth_message(max_discovery_depth: u32) -> String {
  format!(
    "This URL was not crawled because the maximum discovery depth ({max_discovery_depth}) has been reached. Discovery depth counts how many 'hops' from the starting URL a page is. To crawl more pages, increase the maxDiscoveryDepth value in your crawl request."
  )
}

fn depth_limit_message(link: &str, max_depth: u32) -> String {
  let depth = get_url_depth(link);
  format!(
    "This URL exceeds the maximum crawl depth you configured. The URL's depth is {depth}, but maxDepth is set to {max_depth}. To crawl this URL, increase the maxDepth value in your crawl request."
  )
}

fn exclude_pattern_message(exclude_target: &str, pattern: Option<&str>) -> String {
  format!(
    "This URL's path (\"{exclude_target}\") matches the exclude pattern \"{}\" you provided in the excludePaths parameter. URLs matching excludePaths are intentionally skipped during crawling. If this URL should be crawled, adjust your excludePaths patterns.",
    pattern.unwrap_or("(unknown)")
  )
}

fn include_pattern_message(include_target: &str, includes: &[String]) -> String {
  let patterns = includes
    .iter()
    .map(|pattern| format!("\"{pattern}\""))
    .collect::<Vec<_>>()
    .join(", ");
  format!(
    "This URL's path (\"{include_target}\") does not match any of the regex patterns you provided in the includePaths parameter: [{patterns}]. When includePaths is specified, only URLs matching at least one pattern are crawled. If this URL should be crawled, add a matching pattern to includePaths or remove the includePaths restriction."
  )
}

fn backward_crawling_message(url_path: &str, scope_description: &str) -> String {
  format!(
    "This URL's path (\"{url_path}\") is outside the initial URL's path hierarchy (\"{scope_description}\"), and backward crawling is disabled. By default, Firecrawl only crawls URLs that are 'below' or 'within' the starting URL path. To crawl this URL, either set allowBackwardCrawling: true or set crawlEntireDomain: true to crawl the entire domain."
  )
}

fn file_type_message(link: &str) -> String {
  // key.split("?")[0].split(".").pop()?.toLowerCase()
  let extension = link
    .split('?')
    .next()
    .unwrap_or_default()
    .rsplit('.')
    .next()
    .unwrap_or_default()
    .to_ascii_lowercase();
  format!(
    "This URL points to a file with extension \".{extension}\" that Firecrawl does not crawl. Firecrawl automatically skips non-document file extensions like .png, .jpg, .mp4, .zip, .css, .js, etc. to focus on web pages with textual content."
  )
}

/// The result of filtering a batch of links: the survivors, every denial with
/// its user-facing reason, and the links robots.txt blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterLinksResult {
  pub links: Vec<String>,
  pub denial_reasons: HashMap<String, String>,
  /// The links robots.txt disallows.
  pub robots_blocked: Vec<String>,
}

fn read_lock<T>(rwlock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
  rwlock
    .read()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_lock<T>(rwlock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
  rwlock
    .write()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn dedupe_ordered(urls: Vec<String>) -> Vec<String> {
  let mut seen = HashSet::new();
  urls
    .into_iter()
    .filter(|url| seen.insert(url.clone()))
    .collect()
}

/// The web crawler for one crawl. Ported from the `WebCrawler` class; the
/// per-crawl state (base URL, robots.txt cache, sitemap bookkeeping, budget)
/// lives here while the link rules run in `firecrawl-core`.
#[derive(Debug)]
pub struct Crawler {
  config: Config,
  initial_url: String,
  base_url: RwLock<String>,
  includes: Vec<String>,
  excludes: Vec<String>,
  max_crawled_depth: u32,
  limit: usize,
  allow_backward_crawling: bool,
  allow_external_content_links: bool,
  allow_subdomains: bool,
  ignore_robots_txt: bool,
  regex_on_full_url: bool,
  max_discovery_depth: Option<u32>,
  current_discovery_depth: u32,
  robots_user_agent: Option<String>,
  sitemap_mode: SitemapMode,
  /// Visited URLs, kept as crawl state like the original class.
  visited: Mutex<HashSet<String>>,
  /// The origin's robots.txt, fetched once and cached (fail-open "").
  robots_txt: Mutex<Option<String>>,
  /// Sitemap files already fetched, shared with [`crate::sitemap`].
  sitemaps_hit: Mutex<HashSet<String>>,
  /// Normalized sitemap links already delivered (the Redis
  /// `sitemap:...:links` set of the original).
  sitemap_links: Mutex<HashSet<String>>,
  /// Whether the origin's sitemap sources were already fanned out.
  sitemap_attempted: AtomicBool,
  /// Two concurrent fetches per crawler, like the original's axios agent.
  fetch_permits: tokio::sync::Semaphore,
  client: GuardedClient,
}

fn build_client(config: &Config, headers: HeaderMap) -> GuardedClient {
  GuardedClient::new(config, MAX_REDIRECTS, false, |builder| {
    builder
      .user_agent(DEFAULT_USER_AGENT)
      .default_headers(headers)
      .gzip(true)
      .pool_max_idle_per_host(MAX_CONNECTIONS)
  })
}

/// `resolveRedirects` from `lib/validateUrl.ts`: where a URL ends up, or the
/// URL itself when it cannot be reached.
pub async fn resolve_redirects(config: &Config, url: &str) -> String {
  let client = GuardedClient::new(config, MAX_REDIRECTS, false, |builder| {
    builder.user_agent(DEFAULT_USER_AGENT)
  });
  let Ok(request) = client.get(url).await else {
    return url.to_string();
  };
  match request.timeout(RESOLVE_REDIRECTS_TIMEOUT).send().await {
    Ok(response) => response.url().to_string(),
    Err(error) => {
      tracing::debug!(url, %error, "Failed to resolve redirects");
      url.to_string()
    }
  }
}

const RESOLVE_REDIRECTS_TIMEOUT: Duration = Duration::from_secs(10);

impl Crawler {
  /// Builds the crawler for a crawl of `origin_url`. The base URL is the
  /// origin's, include/exclude patterns are trimmed like `crawlToCrawler`,
  /// and `maxDepth` counts from the seed's own depth
  /// (`getAdjustedMaxDepth`).
  pub fn new(config: Config, origin_url: String, options: CrawlerOptions) -> Self {
    let base_url = Url::parse(&origin_url)
      .map(|parsed| parsed.origin().ascii_serialization())
      .unwrap_or_else(|_| origin_url.clone());

    let includes = options
      .include_paths
      .iter()
      .filter(|pattern| !pattern.trim().is_empty())
      .cloned()
      .collect();
    let excludes = options
      .exclude_paths
      .iter()
      .filter(|pattern| !pattern.trim().is_empty())
      .cloned()
      .collect();

    let client = build_client(&config, HeaderMap::new());

    Self {
      max_crawled_depth: get_adjusted_max_depth(
        &origin_url,
        options.max_depth.unwrap_or(DEFAULT_MAX_DEPTH),
      ),
      limit: usize::try_from(options.limit).unwrap_or(usize::MAX),
      allow_backward_crawling: options.allow_backward_crawling(),
      allow_external_content_links: options.allow_external_content_links(),
      allow_subdomains: options.allow_subdomains,
      ignore_robots_txt: options.ignore_robots_txt,
      regex_on_full_url: options.regex_on_full_url,
      max_discovery_depth: options.max_discovery_depth,
      current_discovery_depth: options.current_discovery_depth,
      robots_user_agent: options.robots_user_agent.clone(),
      sitemap_mode: options.sitemap,
      config,
      initial_url: origin_url,
      base_url: RwLock::new(base_url),
      includes,
      excludes,
      visited: Mutex::new(HashSet::new()),
      robots_txt: Mutex::new(None),
      sitemaps_hit: Mutex::new(HashSet::new()),
      sitemap_links: Mutex::new(HashSet::new()),
      sitemap_attempted: AtomicBool::new(false),
      fetch_permits: tokio::sync::Semaphore::new(MAX_CONNECTIONS),
      client,
    }
  }

  /// Sends these headers with every sitemap and robots.txt request, like the
  /// original's `headers` option. Names or values HTTP does not allow are
  /// skipped.
  pub fn with_headers(mut self, headers: &BTreeMap<String, String>) -> Self {
    let headers: HeaderMap = headers
      .iter()
      .filter_map(|(name, value)| {
        Some((
          HeaderName::from_str(name).ok()?,
          HeaderValue::from_str(value).ok()?,
        ))
      })
      .collect();
    if !headers.is_empty() {
      self.client = build_client(&self.config, headers);
    }
    self
  }

  /// The crawl's origin URL.
  pub fn initial_url(&self) -> &str {
    &self.initial_url
  }

  /// The current base URL (`WebCrawler.baseUrl`).
  pub fn base_url(&self) -> String {
    read_lock(&self.base_url).clone()
  }

  /// The crawl's link budget (`WebCrawler.limit`).
  pub fn limit(&self) -> usize {
    self.limit
  }

  /// The effective crawl depth (`getAdjustedMaxDepth` applied).
  pub fn max_crawled_depth(&self) -> u32 {
    self.max_crawled_depth
  }

  /// The configured sitemap mode.
  pub fn sitemap_mode(&self) -> SitemapMode {
    self.sitemap_mode
  }

  /// `WebCrawler.setBaseUrl`: retargets the base URL mid-crawl (the original
  /// also repoints robotsTxtUrl; robots stay cached per crawl here, matching
  /// the original's imported robots).
  pub fn set_base_url(&self, new_base: &str) {
    *write_lock(&self.base_url) = new_base.to_string();
  }

  /// Records URLs as visited. The original class carried this set as crawl
  /// state; crawls dedupe through their own URL locks, so nothing in this
  /// crate reads it during filtering.
  pub fn mark_visited(&self, urls: impl IntoIterator<Item = String>) {
    lock(&self.visited).extend(urls);
  }

  /// Whether a URL has been recorded as visited.
  pub fn is_visited(&self, url: &str) -> bool {
    lock(&self.visited).contains(url)
  }

  fn cached_robots_txt(&self) -> String {
    lock(&self.robots_txt).clone().unwrap_or_default()
  }

  async fn ensure_robots_txt(&self) -> String {
    if let Some(cached) = lock(&self.robots_txt).clone() {
      return cached;
    }
    let fetched = fetch_robots_txt(
      &self.client,
      &self.initial_url,
      self.robots_user_agent.as_deref(),
    )
    .await;
    *lock(&self.robots_txt) = Some(fetched.clone());
    fetched
  }

  /// `WebCrawler.getRobotsTxt`: fetches the origin's robots.txt once and
  /// caches it. The original rethrows fetch errors for its caller to
  /// swallow; every failed fetch here yields "" instead, which its callers
  /// already treat the same (fail-open, no robots stored).
  pub async fn get_robots_txt(&self) -> String {
    self.ensure_robots_txt().await
  }

  /// `WebCrawler.importRobotsTxt`: installs a pre-fetched robots.txt.
  pub fn import_robots_txt(&self, txt: &str) {
    *lock(&self.robots_txt) = Some(txt.to_string());
    let checker = create_robots_checker(&self.initial_url, txt, self.robots_user_agent.as_deref());
    let sitemaps = checker.sitemaps();
    tracing::debug!(
      method = "importRobotsTxt",
      robots_txt_url = %checker.robots_txt_url,
      robots_txt_length = txt.len(),
      sitemaps_found = sitemaps.len(),
      sitemaps = ?sitemaps,
      "Imported robots.txt"
    );
  }

  fn robots_checker(&self) -> RobotsTxtChecker {
    create_robots_checker(
      &self.initial_url,
      &self.cached_robots_txt(),
      self.robots_user_agent.as_deref(),
    )
  }

  /// `WebCrawler.isRobotsAllowed`: checks the crawl's robots.txt, honoring
  /// `ignoreRobotsTxt`.
  pub fn is_robots_allowed(&self, url: &str) -> bool {
    self.ignore_robots_txt || self.robots_checker().is_allowed(url)
  }

  /// `crawler.robots.getSitemaps()`: the sitemaps the robots.txt declares.
  pub fn robots_sitemaps(&self) -> Vec<String> {
    self.robots_checker().sitemaps()
  }

  /// `WebCrawler.filterURL`: filters a single href found on `url`.
  pub fn filter_url(&self, href: &str, url: &str, skip_robots: bool) -> FilterUrlResult {
    let call = FilterUrlCall {
      href: href.to_string(),
      url: url.to_string(),
      base_url: self.base_url(),
      excludes: self.excludes.clone(),
      ignore_robots_txt: self.ignore_robots_txt || skip_robots,
      robots_txt: self.cached_robots_txt(),
      robots_user_agent: self.robots_user_agent.clone(),
      allow_external_content_links: self.allow_external_content_links,
      allow_subdomains: self.allow_subdomains,
    };
    match firecrawl_core::crawler::filter_url(call) {
      Ok(result) => result,
      Err(error) => {
        tracing::debug!(
          method = "filterURL",
          error = %error,
          href,
          "Error filtering a single URL"
        );
        FilterUrlResult {
          allowed: false,
          url: None,
          denial_reason: Some("URL_PARSE_ERROR".to_string()),
        }
      }
    }
  }

  /// The pinned contract's link filter: the original `filterLinks` with its
  /// denial-reason log cleared — only the links come back. `limit` of
  /// [`usize::MAX`] is the original's `Infinity`.
  pub fn filter_links(
    &self,
    unfiltered_links: Vec<String>,
    limit: usize,
    max_depth: usize,
  ) -> Vec<String> {
    let max_depth = u32::try_from(max_depth).unwrap_or(u32::MAX);
    self
      .filter_links_detailed(unfiltered_links, limit, max_depth, false, false, false)
      .links
  }

  /// Port of `WebCrawler.filterLinks(sitemapLinks, limit, maxDepth, fromMap,
  /// skipRobots, ignoreDiscoveryDepth)`: core's link filter plus the
  /// user-facing denial messages.
  pub fn filter_links_detailed(
    &self,
    sitemap_links: Vec<String>,
    limit: usize,
    max_depth: u32,
    from_map: bool,
    skip_robots: bool,
    ignore_discovery_depth: bool,
  ) -> FilterLinksResult {
    let mut denial_reasons = HashMap::new();

    if !ignore_discovery_depth && self.max_discovery_depth == Some(self.current_discovery_depth) {
      tracing::debug!(
        method = "filterLinks",
        current_discovery_depth = self.current_discovery_depth,
        max_discovery_depth = ?self.max_discovery_depth,
        "Max discovery depth hit, filtering off all links"
      );
      for link in &sitemap_links {
        denial_reasons.insert(
          link.clone(),
          discovery_depth_message(self.current_discovery_depth),
        );
      }
      return FilterLinksResult {
        links: Vec::new(),
        denial_reasons,
        robots_blocked: Vec::new(),
      };
    }

    // If the initial URL is a sitemap.xml, skip filtering.
    if self.initial_url.ends_with("sitemap.xml") && from_map {
      return FilterLinksResult {
        links: sitemap_links.into_iter().take(limit).collect(),
        denial_reasons,
        robots_blocked: Vec::new(),
      };
    }

    // `Number.isFinite(limit) ? limit : undefined` — usize::MAX, which does
    // not fit an i64, means unlimited.
    let call = FilterLinksCall {
      links: sitemap_links,
      limit: i64::try_from(limit).ok(),
      max_depth,
      base_url: self.base_url(),
      initial_url: self.initial_url.clone(),
      regex_on_full_url: self.regex_on_full_url,
      excludes: self.excludes.clone(),
      includes: self.includes.clone(),
      allow_backward_crawling: self.allow_backward_crawling,
      ignore_robots_txt: self.ignore_robots_txt || skip_robots,
      robots_txt: self.cached_robots_txt(),
      robots_user_agent: self.robots_user_agent.clone(),
      allow_external_content_links: self.allow_external_content_links,
      allow_subdomains: self.allow_subdomains,
    };
    let result = match firecrawl_core::crawler::filter_links(call) {
      Ok(result) => result,
      Err(error) => {
        // The original fell back to a JS filter when the NAPI call failed;
        // with the filter in-process the only failure left is an unparseable
        // base URL, which Crawler::new already rejects. Log and return
        // nothing rather than re-implementing the filter.
        tracing::error!(
          method = "filterLinks",
          error = %error,
          "Error filtering links"
        );
        return FilterLinksResult {
          links: Vec::new(),
          denial_reasons,
          robots_blocked: Vec::new(),
        };
      }
    };

    // Generate dynamic context for specific denial reasons.
    let scope_description = describe_crawl_scope(&get_crawl_scope(&self.initial_url));
    let mut fancy_denial_reasons = HashMap::new();
    for (key, value) in &result.denial_reasons {
      let url_path = Url::parse(key)
        .map(|parsed| parsed.path().to_string())
        .unwrap_or_else(|_| key.clone());
      let excinc_path = if self.regex_on_full_url {
        key.clone()
      } else {
        url_path.clone()
      };
      let message = match value.as_str() {
        "DEPTH_LIMIT" => depth_limit_message(key, max_depth),
        "EXCLUDE_PATTERN" => {
          let matched_index = result
            .matched_exclude_indices
            .get(key)
            .and_then(|index| usize::try_from(*index).ok())
            .and_then(|index| self.excludes.get(index))
            .map(String::as_str);
          exclude_pattern_message(&excinc_path, matched_index)
        }
        "INCLUDE_PATTERN" => include_pattern_message(&excinc_path, &self.includes),
        "BACKWARD_CRAWLING" => backward_crawling_message(&url_path, &scope_description),
        "FILE_TYPE" => file_type_message(key),
        _ => static_denial_message(value),
      };
      fancy_denial_reasons.insert(key.clone(), message);
    }

    for link in &result.links {
      tracing::debug!(method = "filterLinks", link, "OK");
    }
    for (link, reason) in &fancy_denial_reasons {
      tracing::debug!(method = "filterLinks", link, reason, "denied");
    }

    let robots_blocked = result
      .denial_reasons
      .iter()
      .filter(|(_, reason)| reason.as_str() == DenialReason::RobotsTxt.key())
      .map(|(link, _)| link.clone())
      .collect();

    FilterLinksResult {
      links: result.links,
      denial_reasons: fancy_denial_reasons,
      robots_blocked,
    }
  }

  /// `WebCrawler.extractLinksFromContent`: links from a fetched page body —
  /// HTML via `firecrawl-core`'s extractor, markdown bodies via the
  /// markdown extractor. Each link is filtered per-URL with robots skipped,
  /// so robots-blocked links survive for `filter_links` to report.
  pub fn extract_links_from_content(
    &self,
    html: &str,
    url: &str,
    content_type: Option<&str>,
  ) -> Vec<String> {
    if is_markdown_content_type(content_type) {
      let mut links = Vec::new();
      for link in crate::markdown::extract_links_from_markdown(html, url) {
        let result = self.filter_url(&link, url, true);
        if result.allowed
          && let Some(resolved) = result.url
        {
          links.push(resolved);
        }
      }
      return links;
    }

    let hrefs = match firecrawl_core::html::extract_links(html) {
      Ok(hrefs) => hrefs,
      Err(error) => {
        // The original fell back to a cheerio pass when the NAPI extractor
        // failed; core's extractor is that same DOM walk in-process, so
        // there is nothing left to fall back to.
        tracing::warn!(
          method = "extractLinksFromContent",
          error = %error,
          "HTML link extraction failed"
        );
        return Vec::new();
      }
    };

    let mut links: Vec<String> = Vec::new();
    for href in hrefs {
      let result = self.filter_url(&href, url, true);
      if !result.allowed {
        continue;
      }
      let Some(resolved) = result.url else {
        continue;
      };
      // The original re-resolves every survivor with `new URL(x, url).href`;
      // failures there drop the link.
      let normalized = match Url::parse(&resolved) {
        Ok(parsed) => parsed.to_string(),
        Err(_) => match Url::parse(url).and_then(|base| base.join(&resolved)) {
          Ok(parsed) => parsed.to_string(),
          Err(_) => continue,
        },
      };
      if !links.contains(&normalized) {
        links.push(normalized);
      }
    }
    links
  }

  async fn fetch_page(
    &self,
    url: &str,
    scrape_options: &ScrapeOptions,
  ) -> Result<(Option<String>, String), ScrapeFailure> {
    // Two fetches in flight per crawler; the permit returns itself when
    // dropped, even on early returns.
    let _permit = self.fetch_permits.acquire().await.ok();

    let timeout = Duration::from_millis(scrape_options.timeout.unwrap_or(DEFAULT_PAGE_TIMEOUT_MS));
    let mut request = self
      .client
      .get(url)
      .await
      .map_err(|inner| ScrapeFailure::Unknown { inner })?
      .timeout(timeout);
    if let Some(headers) = scrape_options.headers.as_ref() {
      for (name, value) in headers {
        if reqwest::header::HeaderName::from_str(name).is_ok() {
          request = request.header(name.as_str(), value.as_str());
        }
      }
    }
    if let Some(agent) = self.robots_user_agent.as_deref() {
      request = request.header(reqwest::header::USER_AGENT, agent);
    }

    let response = match request.send().await {
      Ok(response) => response,
      Err(error) => {
        tracing::debug!(method = "getLinks", url, error = %error, "Page fetch failed");
        return Err(page_fetch_failure(error));
      }
    };
    let status = response.status();
    if !status.is_success() {
      tracing::debug!(
        method = "getLinks",
        url,
        status = status.as_u16(),
        "Page fetch returned an error status"
      );
      return Err(ScrapeFailure::NoEnginesLeft {
        engines: "fetch".to_string(),
      });
    }
    let content_type = response
      .headers()
      .get(reqwest::header::CONTENT_TYPE)
      .and_then(|value| value.to_str().ok())
      .map(str::to_string);
    let body = match response.text().await {
      Ok(body) => body,
      Err(error) => {
        tracing::debug!(method = "getLinks", url, error = %error, "Page body read failed");
        return Err(page_fetch_failure(GuardedSendError::from(error)));
      }
    };
    Ok((content_type, body))
  }

  /// The pinned contract's page discovery: `WebCrawler.getLinks` — fetch a
  /// page, extract its links and filter them. The origin URL's first fetch
  /// also fans out to the sitemap sources (unless skipped or sitemap-only),
  /// like the original crawl kickoff. Robots enforcement happens before the
  /// fetch: a robots-blocked page is denied with
  /// [`ScrapeFailure::CrawlDenial`].
  pub async fn get_links(
    &self,
    url: &str,
    scrape_options: &ScrapeOptions,
    logger_prefix: &str,
  ) -> Result<Vec<String>, ScrapeFailure> {
    tracing::debug!(
      target: "firecrawl_crawler",
      prefix = logger_prefix,
      url,
      "getLinks: fetching page for link discovery"
    );

    if self.sitemap_mode == SitemapMode::Only {
      // Sitemap-only crawls never extract page links; discovery runs through
      // get_links_from_sitemap.
      return Ok(Vec::new());
    }

    if !self.ignore_robots_txt {
      self.ensure_robots_txt().await;
      if !self.is_robots_allowed(url) {
        return Err(ScrapeFailure::CrawlDenial {
          reason: DenialReason::RobotsTxt.message().to_string(),
          robots_blocked_url: Some(url.to_string()),
        });
      }
    }

    let (content_type, body) = self.fetch_page(url, scrape_options).await?;
    let extracted = self.extract_links_from_content(&body, url, content_type.as_deref());
    let mut links = self.filter_links(extracted, usize::MAX, self.max_crawled_depth as usize);

    // Sitemap on the origin's first fetch.
    if url == self.initial_url
      && self.sitemap_mode != SitemapMode::Skip
      && !self.sitemap_attempted.swap(true, Ordering::SeqCst)
    {
      let sitemap_links = self.try_get_sitemap(false, false, false).await;
      let mut seen: HashSet<String> = links.iter().cloned().collect();
      for link in sitemap_links {
        if seen.insert(link.clone()) {
          links.push(link);
        }
      }
    }

    Ok(links)
  }

  /// The pinned contract's sitemap discovery: `tryGetSitemap` for the origin
  /// URL — every sitemap source (the origin URL itself, the robots.txt
  /// sitemaps, and the per-source fallbacks of `tryFetchSitemapLinks`) —
  /// returning the filtered, deduped links. `force_engine` mirrors the
  /// original's `mode: "fire-engine"` selector; both modes fetch directly in
  /// this port, so it only labels the logs.
  pub async fn get_links_from_sitemap(&self, force_engine: bool) -> Vec<String> {
    self.try_get_sitemap(false, false, force_engine).await
  }

  /// Fetches one specific sitemap URL — a sitemap job's `sitemapUrl` — through
  /// this crawler's client and dedupe set, returning its raw page URLs (the
  /// original's standalone `scrapeSitemap({ url: sitemapUrl })` call).
  pub async fn get_links_from_sitemap_url(&self, sitemap_url: &str) -> Vec<String> {
    crate::sitemap::get_links_from_sitemap(
      &self.client,
      sitemap_url,
      &self.sitemaps_hit,
      SITEMAP_TIMEOUT,
    )
    .await
  }

  /// Port of `tryGetSitemap` (with `tryFetchSitemapLinks`): fetches sitemap
  /// sources in [`SITEMAP_FETCH_CONCURRENCY`] batches under a total
  /// [`SITEMAP_TIMEOUT`] budget, filters what comes back through the crawl
  /// filters, dedupes like the original's Redis `sitemap:...:links` set, and
  /// finally dispatches the initial URL when anything was found.
  pub async fn try_get_sitemap(
    &self,
    from_map: bool,
    only_sitemap: bool,
    force_engine: bool,
  ) -> Vec<String> {
    tracing::debug!(
      method = "tryGetSitemap",
      initial_url = %self.initial_url,
      "Fetching sitemap links"
    );

    if self.sitemap_mode == SitemapMode::Skip {
      return Vec::new();
    }

    self.ensure_robots_txt().await;
    let robots_sitemaps = self.robots_checker().sitemaps();

    // Fetched in batches so children of early sitemap indexes claim
    // SITEMAP_LIMIT slots before later top-level sitemaps do.
    let mut sources = vec![self.initial_url.clone()];
    sources.extend(robots_sitemaps);

    let run = SitemapRun::new(self.limit);

    let mut found_total = 0usize;
    let fetch_sources = async {
      for chunk in sources.chunks(SITEMAP_FETCH_CONCURRENCY) {
        let fetches = chunk.iter().map(|source| {
          self.try_fetch_sitemap_links(source, from_map, only_sitemap, force_engine, &run)
        });
        for count in futures::future::join_all(fetches).await {
          found_total = found_total.saturating_add(count);
        }
      }
    };
    if tokio::time::timeout(SITEMAP_TIMEOUT, fetch_sources)
      .await
      .is_err()
    {
      tracing::warn!(method = "tryGetSitemap", "Sitemap fetch timed out");
      // The original counts whatever was delivered when the fetch is cut
      // short.
      found_total = lock(&run.delivered).len();
    }

    let mut delivered = lock(&run.delivered).clone();
    if found_total > 0 {
      // Dispatch the initial URL when it is new to the sitemap-link set,
      // like the original's closing sadd.
      let normalized = normalize_sitemap_url(&self.initial_url);
      if lock(&self.sitemap_links).insert(normalized) {
        delivered.push(self.initial_url.clone());
      }
    }

    delivered
  }

  /// The `_urlsHandler` of `tryGetSitemap`: map flows deliver raw in
  /// only-sitemap mode; otherwise the links are filtered, the budget is
  /// spent, and only newly-seen (normalized) URLs are delivered.
  fn handle_sitemap_urls(
    &self,
    urls: Vec<String>,
    from_map: bool,
    only_sitemap: bool,
    run: &SitemapRun,
  ) {
    if from_map && only_sitemap {
      lock(&run.delivered).extend(urls);
      return;
    }

    let left_of_limit = *lock(&run.left_of_limit);
    let deduped = dedupe_ordered(urls);
    let filtered = self.filter_links_detailed(
      deduped,
      left_of_limit,
      self.max_crawled_depth,
      from_map,
      from_map,
      false,
    );
    {
      let mut left = lock(&run.left_of_limit);
      *left = left.saturating_sub(filtered.links.len());
    }

    let mut unique = Vec::new();
    {
      let mut sitemap_links = lock(&self.sitemap_links);
      for link in filtered.links {
        if sitemap_links.insert(normalize_sitemap_url(&link)) {
          unique.push(link);
        }
      }
    }
    if !unique.is_empty() {
      lock(&run.delivered).extend(unique);
    }
  }

  /// Port of `tryFetchSitemapLinks` for one source URL, wired to the real
  /// sitemap fetcher. See [`Self::try_fetch_sitemap_links_with`] for the
  /// probe sequence.
  async fn try_fetch_sitemap_links(
    &self,
    url: &str,
    from_map: bool,
    only_sitemap: bool,
    force_engine: bool,
    run: &SitemapRun,
  ) -> usize {
    let fetch = |sitemap_url: &str| {
      let sitemap_url = sitemap_url.to_string();
      let client = self.client.clone();
      let sitemaps_hit = &self.sitemaps_hit;
      async move {
        crate::sitemap::get_links_from_sitemap(&client, &sitemap_url, sitemaps_hit, SITEMAP_TIMEOUT)
          .await
      }
    };
    self
      .try_fetch_sitemap_links_with(url, from_map, only_sitemap, force_engine, &fetch, run)
      .await
  }

  /// The `tryFetchSitemapLinks` probe sequence for one source URL, with the
  /// fetcher injected so tests can trace the probe order offline:
  ///
  /// - the source's own `/sitemap.xml` (explicit `.xml`/`.xml.gz` URLs are
  ///   used as-is),
  /// - the origin's `/sitemap.xml`, then `/sitemap-index.xml` when nothing
  ///   was found yet,
  /// - the registrable domain's `/sitemap.xml`, keeping only links on the
  ///   source host (skipped for `www` and for the domain itself),
  /// - the base URL's origin as a last resort.
  ///
  /// Returns the number of URLs found (pre-filter), like the original.
  async fn try_fetch_sitemap_links_with<F, Fut>(
    &self,
    url: &str,
    from_map: bool,
    only_sitemap: bool,
    force_engine: bool,
    fetch: &F,
    run: &SitemapRun,
  ) -> usize
  where
    F: Fn(&str) -> Fut,
    Fut: std::future::Future<Output = Vec<String>>,
  {
    let mode = if force_engine { "fire-engine" } else { "axios" };
    let lowered = url.to_ascii_lowercase();
    let is_explicit_sitemap = lowered.ends_with(".xml") || lowered.ends_with(".xml.gz");
    let sitemap_url = if is_explicit_sitemap {
      url.to_string()
    } else {
      let separator = if url.ends_with('/') { "" } else { "/" };
      format!("{url}{separator}sitemap.xml")
    };

    tracing::debug!(
      method = "tryFetchSitemapLinks",
      mode,
      original_url = url,
      sitemap_url = %sitemap_url,
      "Trying to fetch sitemap links"
    );

    let mut sitemap_count = self
      .fetch_sitemap_through(&sitemap_url, None, from_map, only_sitemap, fetch, run)
      .await;

    let url_obj = Url::parse(url).ok();

    if let (Some(parsed), false) = (url_obj.as_ref(), is_explicit_sitemap) {
      let origin = parsed.origin().ascii_serialization();
      let origin_sitemap_url = format!("{origin}/sitemap.xml");
      if origin_sitemap_url != sitemap_url {
        sitemap_count = sitemap_count.saturating_add(
          self
            .fetch_sitemap_through(
              &origin_sitemap_url,
              None,
              from_map,
              only_sitemap,
              fetch,
              run,
            )
            .await,
        );
      }
      if sitemap_count == 0 {
        sitemap_count = sitemap_count.saturating_add(
          self
            .fetch_sitemap_through(
              &format!("{origin}/sitemap-index.xml"),
              None,
              from_map,
              only_sitemap,
              fetch,
              run,
            )
            .await,
        );
      }
    }

    // If this is a subdomain, also try the sitemap of the registrable
    // domain, resolved through the public suffix list; `www` serves the same
    // sitemap. IPs have no registrable domain.
    if let Some(parsed) = url_obj.as_ref() {
      let hostname = parsed.host_str().unwrap_or_default();
      let is_ip = hostname.parse::<std::net::Ipv4Addr>().is_ok() || hostname.contains(':');
      if !is_ip
        && let Some(main_domain) = extract_base_domain(url)
        && main_domain != hostname
        && hostname != format!("www.{main_domain}")
      {
        let main_domain_sitemap_url = format!("{}://{main_domain}/sitemap.xml", parsed.scheme());
        sitemap_count = sitemap_count.saturating_add(
          self
            .fetch_sitemap_through(
              &main_domain_sitemap_url,
              Some(hostname),
              from_map,
              only_sitemap,
              fetch,
              run,
            )
            .await,
        );
      }
    }

    // If nothing was found yet, try the base URL's origin as a last resort.
    if sitemap_count == 0 && !is_explicit_sitemap {
      let base_origin = self.base_url().trim_end_matches('/').to_string();
      let origin_differs = match url_obj.as_ref() {
        Some(parsed) => parsed.origin().ascii_serialization() != base_origin,
        None => true,
      };
      let base_url_sitemap = format!("{base_origin}/sitemap.xml");
      if base_url_sitemap != sitemap_url && origin_differs {
        sitemap_count = sitemap_count.saturating_add(
          self
            .fetch_sitemap_through(&base_url_sitemap, None, from_map, only_sitemap, fetch, run)
            .await,
        );
      }
      if sitemap_count == 0 && origin_differs {
        sitemap_count = sitemap_count.saturating_add(
          self
            .fetch_sitemap_through(
              &format!("{base_origin}/sitemap-index.xml"),
              None,
              from_map,
              only_sitemap,
              fetch,
              run,
            )
            .await,
        );
      }
    }

    let total_hit = lock(&self.sitemaps_hit).len();
    if total_hit >= SITEMAP_LIMIT {
      tracing::warn!(
        method = "tryFetchSitemapLinks",
        url = %self.base_url(),
        "Sitemap limit hit!"
      );
    }
    tracing::debug!(
      method = "tryFetchSitemapLinks",
      original_url = url,
      sitemap_url = %sitemap_url,
      links_found = sitemap_count,
      total_sitemaps_hit = total_hit,
      "Finished trying to fetch sitemap links"
    );

    sitemap_count
  }

  /// One `fetchSitemap` call: fetch a sitemap through `fetch`, apply the
  /// optional subdomain filter, and hand the found URLs to the run's
  /// handler. Returns the number of URLs found (pre-filter).
  async fn fetch_sitemap_through<F, Fut>(
    &self,
    sitemap_url: &str,
    host_filter: Option<&str>,
    from_map: bool,
    only_sitemap: bool,
    fetch: &F,
    run: &SitemapRun,
  ) -> usize
  where
    F: Fn(&str) -> Fut,
    Fut: std::future::Future<Output = Vec<String>>,
  {
    let urls = fetch(sitemap_url).await;
    let count = urls.len();
    let urls = match host_filter {
      Some(hostname) => urls
        .into_iter()
        .filter(|link| link_host_is(link, hostname))
        .collect(),
      None => urls,
    };
    if !urls.is_empty() {
      self.handle_sitemap_urls(urls, from_map, only_sitemap, run);
    }
    count
  }

  /// The crawl's configuration, kept for callers that need it alongside the
  /// crawler (proxy settings are applied to the shared client).
  pub fn config(&self) -> &Config {
    &self.config
  }
}

/// Per-run state shared by the concurrent sitemap fetches: the remaining
/// link budget (`leftOfLimit`) and the delivered links. The original held
/// this in a method closure plus a Redis set.
#[derive(Debug)]
struct SitemapRun {
  left_of_limit: Mutex<usize>,
  delivered: Mutex<Vec<String>>,
}

impl SitemapRun {
  fn new(limit: usize) -> Self {
    Self {
      left_of_limit: Mutex::new(limit),
      delivered: Mutex::new(Vec::new()),
    }
  }
}

/// Match on a DNS-label boundary: sibling hosts sharing a suffix of the final
/// label stay out, real child subdomains pass.
fn link_host_is(link: &str, hostname: &str) -> bool {
  match Url::parse(link) {
    Ok(parsed) => match parsed.host_str() {
      Some(link_host) => link_host == hostname || link_host.ends_with(&format!(".{hostname}")),
      None => false,
    },
    Err(_) => false,
  }
}

/// Maps a page-fetch failure to the scrape taxonomy: timeouts surface as
/// scrape timeouts, everything else as the fetch engine failing.
fn page_fetch_failure(error: GuardedSendError) -> ScrapeFailure {
  if error.is_timeout() {
    ScrapeFailure::Timeout { processing: None }
  } else {
    ScrapeFailure::NoEnginesLeft {
      engines: "fetch".to_string(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn crawler_for(initial_url: &str, options: CrawlerOptions) -> Crawler {
    Crawler::new(Config::from_env(), initial_url.to_string(), options)
  }

  // Ported from
  // apps/api/src/scraper/WebScraper/__tests__/crawler.test.ts.

  #[test]
  fn respects_the_limit_parameter() {
    let options = CrawlerOptions {
      limit: 2,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("http://example.com", options);
    let result = crawler.filter_links_detailed(
      vec![
        "http://example.com".to_string(),
        "http://example.com/page1".to_string(),
        "http://example.com/page2".to_string(),
        "http://example.com/page3".to_string(),
      ],
      2,
      10,
      false,
      false,
      false,
    );
    assert_eq!(result.links.len(), 2);
    assert_eq!(
      result.links,
      vec![
        "http://example.com".to_string(),
        "http://example.com/page1".to_string()
      ]
    );
  }

  #[test]
  fn filters_subdomain_urls_with_include_paths_when_allow_subdomains() {
    let options = CrawlerOptions {
      include_paths: vec!["^/pricing$".to_string()],
      allow_subdomains: true,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com", options);
    let result = crawler.filter_links_detailed(
      vec![
        "https://example.com/pricing".to_string(),
        "https://example.com/blog".to_string(),
        "https://sub.example.com/pricing".to_string(),
        "https://sub.example.com/about".to_string(),
        "https://other.example.com/pricing".to_string(),
        "https://other.example.com/contact".to_string(),
      ],
      10,
      10,
      false,
      false,
      false,
    );
    assert_eq!(result.links.len(), 3);
    assert!(
      result
        .links
        .contains(&"https://example.com/pricing".to_string())
    );
    assert!(
      result
        .links
        .contains(&"https://sub.example.com/pricing".to_string())
    );
    assert!(
      result
        .links
        .contains(&"https://other.example.com/pricing".to_string())
    );
    assert!(
      result
        .denial_reasons
        .contains_key("https://example.com/blog")
    );
    assert!(
      result
        .denial_reasons
        .contains_key("https://sub.example.com/about")
    );
    assert!(
      result
        .denial_reasons
        .contains_key("https://other.example.com/contact")
    );
  }

  #[test]
  fn filters_subdomain_urls_with_include_paths_using_regex_on_full_url() {
    let options = CrawlerOptions {
      include_paths: vec![r"^https://([a-z0-9-]+\.)?example\.com/pricing$".to_string()],
      allow_subdomains: true,
      regex_on_full_url: true,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com", options);
    let result = crawler.filter_links_detailed(
      vec![
        "https://example.com/pricing".to_string(),
        "https://example.com/pricing/details".to_string(),
        "https://sub.example.com/pricing".to_string(),
        "https://api.example.com/pricing".to_string(),
        "https://sub.example.com/blog".to_string(),
      ],
      10,
      10,
      false,
      false,
      false,
    );
    assert_eq!(result.links.len(), 3);
    assert!(
      result
        .links
        .contains(&"https://example.com/pricing".to_string())
    );
    assert!(
      result
        .links
        .contains(&"https://sub.example.com/pricing".to_string())
    );
    assert!(
      result
        .links
        .contains(&"https://api.example.com/pricing".to_string())
    );
    assert!(
      result
        .denial_reasons
        .contains_key("https://example.com/pricing/details")
    );
    assert!(
      result
        .denial_reasons
        .contains_key("https://sub.example.com/blog")
    );
  }

  #[test]
  fn validates_the_source_url_without_applying_max_discovery_depth() {
    let options = CrawlerOptions {
      include_paths: vec!["^/blog".to_string()],
      max_discovery_depth: Some(0),
      current_discovery_depth: 0,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com/blog", options);
    let denied = crawler.filter_links_detailed(
      vec!["https://example.com/blog".to_string()],
      1,
      10,
      false,
      false,
      false,
    );
    assert!(denied.links.is_empty());
    assert!(
      denied
        .denial_reasons
        .get("https://example.com/blog")
        .is_some_and(|reason| reason.contains("maximum discovery depth (0)"))
    );

    let allowed = crawler.filter_links_detailed(
      vec!["https://example.com/blog".to_string()],
      1,
      10,
      false,
      false,
      true,
    );
    assert_eq!(allowed.links, vec!["https://example.com/blog".to_string()]);
  }

  #[test]
  fn reports_the_matching_exclude_pattern() {
    let options = CrawlerOptions {
      exclude_paths: vec!["^/(a+)+b$".to_string(), "^/a+!".to_string()],
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com", options);
    let long_path_url = format!("https://example.com/{}!", "a".repeat(35));
    let result = crawler.filter_links_detailed(
      vec!["https://example.com/ok".to_string(), long_path_url.clone()],
      10,
      10,
      false,
      false,
      false,
    );
    assert_eq!(result.links, vec!["https://example.com/ok".to_string()]);
    assert!(
      result
        .denial_reasons
        .get(&long_path_url)
        .is_some_and(|reason| reason.contains(r#"matches the exclude pattern "^/a+!""#))
    );
  }

  #[test]
  fn reports_the_matching_exclude_pattern_for_external_links() {
    let options = CrawlerOptions {
      exclude_paths: vec![r"blocked\.example\.org".to_string()],
      allow_external_links: true,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com", options);
    let external_url = "https://blocked.example.org/article".to_string();
    let result = crawler.filter_links_detailed(
      vec!["https://example.com/ok".to_string(), external_url.clone()],
      10,
      10,
      false,
      false,
      false,
    );
    assert_eq!(result.links, vec!["https://example.com/ok".to_string()]);
    assert!(
      result
        .denial_reasons
        .get(&external_url)
        .is_some_and(|reason| {
          reason.contains(r#"matches the exclude pattern "blocked\.example\.org""#)
        })
    );
  }

  #[test]
  fn allows_canonical_seed_path_for_trailing_slash_subpath_crawls() {
    let crawler = crawler_for("https://example.com/docs/", CrawlerOptions::default());
    let result = crawler.filter_links_detailed(
      vec![
        "https://example.com/docs".to_string(),
        "https://example.com/docs/".to_string(),
        "https://example.com/docs/guide".to_string(),
        "https://example.com/docsearch".to_string(),
      ],
      10,
      10,
      false,
      false,
      false,
    );
    assert_eq!(
      result.links,
      vec![
        "https://example.com/docs".to_string(),
        "https://example.com/docs/".to_string(),
        "https://example.com/docs/guide".to_string(),
      ]
    );
    assert!(
      result
        .denial_reasons
        .get("https://example.com/docsearch")
        .is_some_and(|reason| reason.contains("outside the initial URL's path hierarchy"))
    );
  }

  // Ported from
  // apps/api/src/scraper/WebScraper/__tests__/robots-denial.test.ts.

  fn robots_denial_crawler(ignore_robots_txt: bool) -> Crawler {
    let options = CrawlerOptions {
      exclude_paths: vec!["^/excluded".to_string()],
      ignore_robots_txt,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com/", options);
    crawler.import_robots_txt("User-agent: *\nDisallow: /blocked\nAllow: /\n");
    crawler
  }

  #[test]
  fn lists_only_the_robots_txt_denials() {
    let crawler = robots_denial_crawler(false);
    let result = crawler.filter_links_detailed(
      vec![
        "https://example.com/ok".to_string(),
        "https://example.com/blocked/page".to_string(),
        "https://example.com/excluded/page".to_string(),
      ],
      10,
      10,
      false,
      false,
      false,
    );
    assert_eq!(result.links, vec!["https://example.com/ok".to_string()]);
    assert_eq!(
      result.robots_blocked,
      vec!["https://example.com/blocked/page".to_string()]
    );
    assert!(
      result
        .denial_reasons
        .get("https://example.com/blocked/page")
        .is_some_and(|reason| reason == DenialReason::RobotsTxt.message())
    );
    assert!(
      result
        .denial_reasons
        .contains_key("https://example.com/excluded/page")
    );
  }

  #[test]
  fn lists_no_robots_txt_denials_when_robots_is_ignored() {
    let crawler = robots_denial_crawler(true);
    let result = crawler.filter_links_detailed(
      vec![
        "https://example.com/ok".to_string(),
        "https://example.com/blocked/page".to_string(),
      ],
      10,
      10,
      false,
      false,
      false,
    );
    assert_eq!(
      result.links,
      vec![
        "https://example.com/ok".to_string(),
        "https://example.com/blocked/page".to_string(),
      ]
    );
    assert!(result.robots_blocked.is_empty());
  }

  #[test]
  fn checks_a_single_url_against_robots_txt() {
    assert!(robots_denial_crawler(false).is_robots_allowed("https://example.com/ok"));
    assert!(!robots_denial_crawler(false).is_robots_allowed("https://example.com/blocked/page"));
    assert!(robots_denial_crawler(true).is_robots_allowed("https://example.com/blocked/page"));
  }

  #[test]
  fn keeps_robots_blocked_links_during_extraction() {
    let crawler = robots_denial_crawler(false);
    let html = r#"<a href="/ok">ok</a><a href="/blocked/page">blocked</a>"#;
    let extracted = crawler.extract_links_from_content(html, "https://example.com/", None);
    assert!(extracted.contains(&"https://example.com/blocked/page".to_string()));
    assert!(extracted.contains(&"https://example.com/ok".to_string()));
  }

  #[tokio::test]
  async fn get_links_denies_robots_blocked_pages() {
    let crawler = robots_denial_crawler(false);
    let result = crawler
      .get_links(
        "https://example.com/blocked/page",
        &ScrapeOptions::default(),
        "test-prefix",
      )
      .await;
    assert!(matches!(
      result,
      Err(ScrapeFailure::CrawlDenial {
        robots_blocked_url: Some(ref url),
        ..
      }) if url == "https://example.com/blocked/page"
    ));
  }

  // Ported from apps/api/src/scraper/WebScraper/__tests__/utils.test.ts.

  #[test]
  fn section_links_in_filter_url() {
    let crawler = crawler_for("https://example.com", CrawlerOptions::default());
    let no_sections = |href: &str| {
      let result = crawler.filter_url(href, "https://example.com", false);
      if result.allowed {
        assert!(result.denial_reason.is_none());
      } else {
        assert_eq!(result.denial_reason.as_deref(), Some("SECTION_LINK"));
      }
      result.allowed
    };

    assert!(no_sections("https://example.com/page"));
    assert!(no_sections("https://example.com/blog/post"));
    assert!(no_sections("https://example.com"));

    assert!(!no_sections("https://example.com/page#section"));
    assert!(!no_sections("https://example.com/page#top"));
    assert!(!no_sections("https://example.com/page#"));
    assert!(!no_sections("https://example.com/page#a"));

    assert!(no_sections("https://example.com/app#/dashboard"));
    assert!(no_sections("https://example.com/spa#/user/profile"));
    assert!(no_sections("https://example.com/page#/settings/account"));

    assert!(!no_sections("https://example.com/page#/"));

    assert!(!no_sections("https://example.com/page#ab"));
    assert!(no_sections("https://example.com/page#abc/def"));
  }

  // Ported from
  // apps/api/src/scraper/WebScraper/utils/__tests__/maxDepthUtils.test.ts.

  #[test]
  fn url_depth_counts_path_segments() {
    assert_eq!(get_url_depth("https://www.mendable.ai/"), 0);
    assert_eq!(get_url_depth("https://scrapethissite.com/"), 0);
    assert_eq!(get_url_depth("https://scrapethissite.com/pages"), 1);
    assert_eq!(
      get_url_depth("https://scrapethissite.com/pages/articles"),
      2
    );
    assert_eq!(
      get_url_depth("https://scrapethissite.com/index.php/pages"),
      1
    );
    assert_eq!(get_url_depth("not a url"), 0);
  }

  #[test]
  fn adjusted_max_depth_counts_from_the_seed() {
    assert_eq!(get_adjusted_max_depth("https://scrapethissite.com", 1), 1);
    assert_eq!(get_adjusted_max_depth("https://scrapethissite.com", 0), 0);
    assert_eq!(get_adjusted_max_depth("https://mendable.ai", 0), 0);
    assert_eq!(
      get_adjusted_max_depth("https://scrapethissite.com/pages/articles", 2),
      4
    );
  }

  #[test]
  fn crawler_applies_adjusted_max_depth_and_limit() {
    let options = CrawlerOptions {
      max_depth: Some(5),
      limit: 42,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://scrapethissite.com/pages/articles", options);
    assert_eq!(crawler.max_crawled_depth(), 7);
    assert_eq!(crawler.limit(), 42);
    assert_eq!(
      crawler.initial_url(),
      "https://scrapethissite.com/pages/articles"
    );
    assert_eq!(crawler.base_url(), "https://scrapethissite.com");
    assert_eq!(crawler.sitemap_mode(), SitemapMode::Include);
  }

  // Ported from
  // apps/api/src/scraper/WebScraper/__tests__/crawler-sitemap.test.ts; the
  // fetcher is injected so the probe order is observable offline.

  #[tokio::test]
  async fn probes_host_root_sitemap_xml_and_sitemap_index_for_subpath_urls() {
    let options = CrawlerOptions {
      limit: 100,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://docs.example.com/it/guides/backend/", options);
    let probed: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let fetch = |sitemap_url: &str| {
      lock(&probed).push(sitemap_url.to_string());
      let count = if sitemap_url == "https://docs.example.com/sitemap-index.xml" {
        5
      } else {
        0
      };
      async move {
        (0..count)
          .map(|i| format!("https://docs.example.com/it/guides/backend/link{i}"))
          .collect::<Vec<String>>()
      }
    };
    let run = SitemapRun::new(100);
    let count = crawler
      .try_fetch_sitemap_links_with(
        "https://docs.example.com/it/guides/backend/",
        false,
        false,
        false,
        &fetch,
        &run,
      )
      .await;
    assert_eq!(count, 5);
    let probed = lock(&probed).clone();
    assert!(probed.contains(&"https://docs.example.com/it/guides/backend/sitemap.xml".to_string()));
    assert!(probed.contains(&"https://docs.example.com/sitemap.xml".to_string()));
    assert!(probed.contains(&"https://docs.example.com/sitemap-index.xml".to_string()));
    // The links were filtered and delivered through the run.
    assert_eq!(lock(&run.delivered).len(), 5);
  }

  #[tokio::test]
  async fn skips_sitemap_index_when_host_root_sitemap_returns_links() {
    let options = CrawlerOptions {
      limit: 100,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://docs.example.com/advanced/", options);
    let probed: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let fetch = |sitemap_url: &str| {
      lock(&probed).push(sitemap_url.to_string());
      let count = if sitemap_url == "https://docs.example.com/sitemap.xml" {
        4
      } else {
        0
      };
      async move {
        (0..count)
          .map(|i| format!("https://docs.example.com/advanced/link{i}"))
          .collect::<Vec<String>>()
      }
    };
    let run = SitemapRun::new(100);
    let count = crawler
      .try_fetch_sitemap_links_with(
        "https://docs.example.com/advanced/",
        false,
        false,
        false,
        &fetch,
        &run,
      )
      .await;
    assert_eq!(count, 4);
    let probed = lock(&probed).clone();
    assert!(probed.contains(&"https://docs.example.com/advanced/sitemap.xml".to_string()));
    assert!(probed.contains(&"https://docs.example.com/sitemap.xml".to_string()));
    assert!(!probed.contains(&"https://docs.example.com/sitemap-index.xml".to_string()));
  }

  #[tokio::test]
  async fn explicit_xml_sitemap_urls_probe_no_fallbacks() {
    let options = CrawlerOptions {
      limit: 100,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com/", options);
    let probed: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let fetch = |sitemap_url: &str| {
      lock(&probed).push(sitemap_url.to_string());
      async move { Vec::<String>::new() }
    };
    let run = SitemapRun::new(100);
    let count = crawler
      .try_fetch_sitemap_links_with(
        "https://example.com/custom-sitemap.xml",
        false,
        false,
        false,
        &fetch,
        &run,
      )
      .await;
    assert_eq!(count, 0);
    assert_eq!(
      lock(&probed).clone(),
      vec!["https://example.com/custom-sitemap.xml".to_string()]
    );
  }

  #[tokio::test]
  async fn sitemap_discovery_is_skipped_when_configured() {
    let options = CrawlerOptions {
      sitemap: SitemapMode::Skip,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com", options);
    assert!(crawler.get_links_from_sitemap(false).await.is_empty());
  }

  #[tokio::test]
  async fn sitemap_only_crawls_do_not_extract_page_links() {
    let options = CrawlerOptions {
      sitemap: SitemapMode::Only,
      ..CrawlerOptions::default()
    };
    let crawler = crawler_for("https://example.com", options);
    let links = crawler
      .get_links(
        "https://example.com/page",
        &ScrapeOptions::default(),
        "test",
      )
      .await;
    assert!(links.unwrap_or_default().is_empty());
  }

  #[test]
  fn set_base_url_retargets_filtering() {
    let crawler = crawler_for("https://example.com/docs/", CrawlerOptions::default());
    let link = "https://other.example.org/docs/page".to_string();
    assert!(crawler.filter_links(vec![link.clone()], 10, 10).is_empty());
    crawler.set_base_url("https://other.example.org");
    assert_eq!(
      crawler.filter_links(vec![link], 10, 10),
      vec!["https://other.example.org/docs/page".to_string()]
    );
  }

  #[test]
  fn visited_urls_are_recorded() {
    let crawler = crawler_for("https://example.com", CrawlerOptions::default());
    assert!(!crawler.is_visited("https://example.com/a"));
    crawler.mark_visited(["https://example.com/a".to_string()]);
    assert!(crawler.is_visited("https://example.com/a"));
  }

  #[test]
  fn normalize_sitemap_url_drops_scheme_www_and_one_trailing_slash() {
    assert_eq!(
      normalize_sitemap_url("https://www.example.com/"),
      "example.com"
    );
    assert_eq!(
      normalize_sitemap_url("http://example.com/page/"),
      "example.com/page"
    );
    assert_eq!(normalize_sitemap_url("https://example.com"), "example.com");
  }

  #[test]
  fn is_file_matches_the_original_extension_list() {
    assert!(is_file("https://example.com/logo.PNG?x=1"));
    assert!(is_file("script.js"));
    assert!(is_file("https://example.com/a/b/c.mp4"));
    assert!(!is_file("https://example.com/page"));
    assert!(!is_file("https://example.com/doc.pdf"));
    assert!(!is_file("https://example.com/sitemap.xml"));
    assert!(!is_file("https://example.com/index.html"));
  }

  #[test]
  fn extract_base_domain_uses_the_public_suffix_list() {
    assert_eq!(
      extract_base_domain("https://blog.example.co.uk/page"),
      Some("example.co.uk".to_string())
    );
    assert_eq!(
      extract_base_domain("https://www.example.com"),
      Some("example.com".to_string())
    );
    assert_eq!(extract_base_domain("http://127.0.0.1:8080/"), None);
    assert_eq!(extract_base_domain("not a url"), None);
  }
}
