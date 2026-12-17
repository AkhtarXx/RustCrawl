//! The crawl side of Firecrawl: link discovery, crawl scoping, sitemap
//! fetching and robots.txt enforcement.
//!
//! Ports `apps/api/src/scraper/WebScraper/crawler.ts` (the `WebCrawler`
//! class), `apps/api/src/scraper/WebScraper/sitemap.ts` and
//! `apps/api/src/scraper/crawler/sitemap.ts`, `apps/api/src/lib/crawl-scope.ts`
//! and `apps/api/src/lib/robots-txt.ts`, plus the `crawlerOptions` schema from
//! `apps/api/src/controllers/v2/types.ts`. The heavy lifting — HTML link
//! extraction, the link filter, sitemap XML parsing and robots rule matching —
//! lives in `firecrawl-core` and is called from here rather than reimplemented.

pub mod crawler;
pub mod markdown;
pub mod options;
pub mod robots;
pub mod scope;
pub mod sitemap;

pub use crawler::{
  Crawler, DEFAULT_USER_AGENT, DenialReason, FILE_EXTENSIONS, FilterLinksResult,
  SITEMAP_FETCH_CONCURRENCY, SITEMAP_LIMIT, extract_base_domain, get_adjusted_max_depth,
  get_url_depth, is_file, normalize_sitemap_url, resolve_redirects,
};
pub use options::{CrawlerOptions, SitemapMode};
pub use robots::{DEFAULT_ROBOTS_USER_AGENTS, RobotsTxtChecker};
pub use scope::{
  CrawlScope, describe_crawl_scope, get_crawl_scope, is_within_crawl_scope, strip_non_route_hash,
};
pub use sitemap::{SITEMAP_TIMEOUT, SitemapData};

/// Locks a `std::sync` mutex without panicking on a poisoned lock: a panic in
/// another thread leaves crawl state perfectly readable, so the data is
/// recovered instead of propagated (`PoisonError::into_inner`).
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
  mutex
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
}
