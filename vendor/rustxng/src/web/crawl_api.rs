//! `/crawl`: a bounded breadth-first crawl of one site.
//!
//! `/map` answers "which pages does this site declare" without fetching
//! them; `/crawl` walks the site: it reads each page with the same checked
//! reader (public destinations only, robots.txt honoured, bounded bodies),
//! follows same-origin links level by level, and returns the readable text
//! plus a content fingerprint per page, so an agent can pull a small site
//! in one request.
//!
//! The walk lives in the web layer because `crate::crawl` holds only pure
//! helpers shared with the standalone crawler. Its bounds keep one caller
//! from fanning out into an unbounded fetch storm: at most
//! [`MAX_CRAWL_PAGES`] pages and [`MAX_CRAWL_DEPTH`] link hops per request,
//! a process-wide semaphore on in-flight fetches, and a hard deadline after
//! which whatever was collected is returned as `truncated`.

use std::collections::BTreeSet;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::stream::{FuturesUnordered, StreamExt};
use scraper::Html;
use serde::Deserialize;
use tokio::time::Instant;
use url::Url;

use super::AppState;
use super::extract_api::{error, flag_enabled, url_argument};
use super::limiter::ClientAddr;
use crate::fetch::PageReader;

/// Most pages one `/crawl` call visits.
pub const MAX_CRAWL_PAGES: usize = 50;
/// Most link hops followed from the seed: 0 reads the seed page alone.
pub const MAX_CRAWL_DEPTH: usize = 3;
/// Page budget when `limit` is absent.
const DEFAULT_CRAWL_PAGES: usize = 10;
/// Per-page markdown bounds, mirroring `read_page`'s 1–20_000 window with a
/// 4_000 default; the MCP constants are private to that module.
const DEFAULT_PAGE_CHARS: usize = 4_000;
const MAX_PAGE_CHARS: usize = 20_000;
/// Whole-request budget: when it fires the crawl returns what it collected.
const CRAWL_DEADLINE: Duration = Duration::from_secs(90);
/// Most `include_paths`/`exclude_paths` patterns per direction: a regex is
/// evaluated for every candidate, so the list itself stays bounded.
const MAX_PATH_PATTERNS: usize = 8;
/// Most URLs queued for later levels. Each page may hand the frontier
/// `MAX_PAGE_LINKS` candidates; the queue bound keeps `seen`/`frontier`
/// proportional to the work, not to a link-farm page's markup.
const MAX_FRONTIER_URLS: usize = 10_000;

/// Structured records kept per crawled page — far tighter than
/// `/extract`'s cap since a crawl fans out over many pages.
const MAX_CRAWL_RECORDS: usize = 8;

/// Pages in flight across all `/crawl` requests: the same process-wide
/// throttle as the page renderer's (`RENDERERS`), so a burst of crawls
/// cannot queue a burst of outbound fetches.
static CRAWL_FETCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Query parameters of `/crawl`.
#[derive(Debug, Deserialize)]
pub struct CrawlParams {
    /// Seed URL; the crawl never leaves its origin.
    pub url: Option<String>,
    /// Most pages to visit; clamped to [`MAX_CRAWL_PAGES`].
    pub limit: Option<usize>,
    /// Link hops followed from the seed; clamped to [`MAX_CRAWL_DEPTH`].
    pub depth: Option<usize>,
    /// Per-page markdown cap in characters.
    pub max_chars: Option<usize>,
    /// `1`/`true`/`on`/`yes` also returns each page's link list.
    pub include_links: Option<String>,
    /// `1`/`true`/`on`/`yes` also extracts each page's structured records
    /// (JSON-LD, tables, definition lists — capped per page).
    pub include_records: Option<String>,
    /// Comma-separated regexes a candidate's path must match to be crawled.
    pub include_paths: Option<String>,
    /// Comma-separated regexes barring a candidate's path; they win over
    /// `include_paths`.
    pub exclude_paths: Option<String>,
    /// Explicit Accept-Language preference for every page fetch.
    pub accept_language: Option<String>,
    /// `1`/`true`/`on`/`yes` also queues URLs declared by the site's
    /// sitemaps — orphan pages no link leads to.
    pub include_sitemap: Option<String>,
}

/// One visited page of a `/crawl` answer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CrawledPage {
    pub url: String,
    /// Link hops from the seed; the seed itself is 0.
    pub depth: usize,
    /// `ok` with text, or `error` with the reason the page was not read.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Machine-readable class of `error` (robots/ssrf/timeout/upstream/
    /// redirect/body/fetch) — for retry-or-drop decisions without parsing
    /// the message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<&'static str>,
    /// Seconds the site's numeric `Retry-After` hint asked for — an agent
    /// can schedule its retry without parsing the message text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    /// `<title>` or `og:title` of the served page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `Last-Modified` of the final response, when the server sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// `ETag` of the final response, when the server sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// `sha256:` hex of the body the pipeline consumed — detects any
    /// change in what was served, where `fingerprint` only tracks the
    /// readable text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Declared author (`meta[name=author]` and friends).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Declared publication time (`article:published_time` and friends).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    /// Declared modification time (`article:modified_time` and friends).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    /// Indexing restrictions the page asks for, merged from
    /// `<meta name=robots>` and `X-Robots-Tag` (e.g. `"noindex,nofollow"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub robots: Option<String>,
    /// `rel=next`/`rel=prev` from the `Link:` response header, resolved
    /// against the served URL (RFC 8288 pagination).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    /// Redirect hops followed to reach `url`; absent when the page was
    /// served directly. Part of the answer's provenance.
    #[serde(skip_serializing_if = "no_redirects")]
    pub redirects: u16,
    /// `pdf` when the served body was a document rather than markup — like
    /// `/scrape`, so a caller can tell an empty `title`/`links` is the
    /// format's nature, not a failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<&'static str>,
    /// The readable text, capped at `max_chars`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    /// The page's same-origin links when `include_links` was set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    /// Fingerprint of the readable text as 16 lowercase hex digits — the
    /// same form `/scrape` returns, so a caller can compare across
    /// endpoints. `null` for an unread page.
    pub fingerprint: Option<String>,
    /// Whether the markdown was cut at `max_chars`.
    pub truncated: bool,
    /// Wall time this page's fetch+analysis took — scrape parity, for
    /// spotting the slow pages of a crawl.
    pub elapsed_ms: u64,
    /// `link[rel=alternate][hreflang]` language variants, resolved against
    /// the served URL — the page's own translations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternates: Option<std::collections::BTreeMap<String, String>>,
    /// The page's declared language from `<html lang>` — scrape parity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// `meta[name=description]` or `og:description` — scrape parity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `link[rel=canonical]` resolved against the served URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical: Option<String>,
    /// The page's lead image (`og:image` or the social variants) —
    /// scrape parity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Syndication feeds the page advertises — scrape parity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feeds: Option<Vec<String>>,
    /// Structured records when `include_records` was set — JSON-LD,
    /// tables and definition lists, capped at [`MAX_CRAWL_RECORDS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<crate::extract::Record>>,
}

/// The result of a `/crawl` call.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CrawlReport {
    /// The normalised URL the crawl started from.
    pub seed: String,
    /// Pages in visit order: breadth-first, document order inside a level.
    pub pages: Vec<CrawledPage>,
    /// Whether a bound stopped the crawl while candidates remained: the
    /// deadline fired, or the page limit left the frontier unfetched. The
    /// depth bound is a requested stop, not a truncation.
    pub truncated: bool,
    pub elapsed_ms: u64,
    /// Crawl-level problems, such as the deadline firing. Per-page failures
    /// travel with their page instead.
    pub errors: Vec<String>,
}

/// What a single `/crawl` request lets the engine do.
struct CrawlBounds {
    depth: usize,
    limit: usize,
    max_chars: usize,
    include_links: bool,
    include_records: bool,
    include: Vec<regex::Regex>,
    exclude: Vec<regex::Regex>,
    language: crate::fetch::AcceptLanguage,
    /// Also queue the URLs the site's sitemaps declare — a pure link walk
    /// cannot reach orphan pages nothing links to.
    include_sitemap: bool,
}

/// One page's outcome: the serialisable entry plus the links the page
/// allows the frontier to follow (already filtered for `rel` and meta
/// directives).
struct PageOutcome {
    page: CrawledPage,
    followable: Vec<String>,
}

/// `redirects` stays out of the answer when the page was served directly.
fn no_redirects(hops: &u16) -> bool {
    *hops == 0
}

impl PageOutcome {
    /// A page that could not be read: an error entry, and nothing to follow.
    fn error(url: &str, depth: usize, reason: &str, started: Instant) -> Self {
        Self {
            page: CrawledPage {
                url: url.to_string(),
                depth,
                status: "error",
                error: Some(reason.to_string()),
                error_kind: Some(crate::crawl::error_kind(reason)),
                retry_after_secs: crate::crawl::retry_after_secs(reason),
                title: None,
                last_modified: None,
                etag: None,
                digest: None,
                author: None,
                published: None,
                modified: None,
                robots: None,
                next: None,
                prev: None,
                redirects: 0,
                media_type: None,
                markdown: None,
                links: None,
                fingerprint: None,
                truncated: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                alternates: None,
                language: None,
                description: None,
                canonical: None,
                image: None,
                feeds: None,
                records: None,
            },
            followable: Vec::new(),
        }
    }
}

/// The comma-separated `include_paths`/`exclude_paths` lists, compiled.
///
/// A bad pattern is a caller error, so it is named in the 400. Past
/// [`MAX_PATH_PATTERNS`] the rest are dropped, like every other bounded
/// input on these endpoints.
fn path_patterns(value: Option<&str>, name: &str) -> Result<Vec<regex::Regex>, String> {
    let mut patterns = Vec::new();
    let Some(value) = value else {
        return Ok(patterns);
    };
    for part in value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        if patterns.len() >= MAX_PATH_PATTERNS {
            break;
        }
        match regex::Regex::new(part) {
            Ok(pattern) => patterns.push(pattern),
            Err(reason) => {
                return Err(format!("invalid {name} pattern {part:?}: {reason}"));
            }
        }
    }
    Ok(patterns)
}

/// What `include_paths`/`exclude_paths` match against: the candidate's path
/// with its query. The parameters name *paths*, so `^/docs` anchors work
/// the way the caller writes them; matching against the whole URL would
/// silently defeat every anchored pattern.
fn path_target(url: &str) -> String {
    match Url::parse(url) {
        Ok(url) => match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        },
        Err(_) => url.to_string(),
    }
}

/// Whether a discovered link may enter the frontier: `exclude_paths` wins,
/// then `include_paths` must match when any were given.
fn admitted(candidate: &str, bounds: &CrawlBounds) -> bool {
    if bounds.include.is_empty() && bounds.exclude.is_empty() {
        return true;
    }
    let path = path_target(candidate);
    if bounds.exclude.iter().any(|pattern| pattern.is_match(&path)) {
        return false;
    }
    bounds.include.is_empty() || bounds.include.iter().any(|pattern| pattern.is_match(&path))
}

/// The parse-time facts of one fetched body.
struct Dissected {
    markdown: String,
    truncated: bool,
    fingerprint: String,
    title: Option<String>,
    author: Option<String>,
    published: Option<String>,
    modified: Option<String>,
    robots: Option<String>,
    next: Option<String>,
    prev: Option<String>,
    links: Vec<String>,
    followable: Vec<String>,
    alternates: Option<std::collections::BTreeMap<String, String>>,
    language: Option<String>,
    description: Option<String>,
    canonical: Option<String>,
    image: Option<String>,
    feeds: Option<Vec<String>>,
    records: Vec<crate::extract::Record>,
}

/// The parse-time facts of one fetched body. Runs on the blocking pool like
/// the fetch path's own parse: a multi-megabyte body must not stall an
/// async worker.
fn dissect(
    body: &str,
    url: &str,
    boundary: &Url,
    x_robots_tag: Option<&str>,
    link_header: Option<&str>,
    max_chars: usize,
    include_records: bool,
) -> Dissected {
    let document = Html::parse_document(body);
    let records = if include_records {
        crate::extract::records_from_document(url, &document, MAX_CRAWL_RECORDS)
    } else {
        Vec::new()
    };
    // The fingerprint hashes the *whole* readable text so it is stable
    // across `max_chars` choices and two pages cannot collide by sharing a
    // prefix; the returned markdown is then capped separately.
    let full_text = crate::content::main_text_limited(&document, usize::MAX);
    let fingerprint = format!("{:016x}", crate::crawl::content_fingerprint(&full_text));
    let title = crate::content::page_title(&document);
    let author = crate::content::page_author(&document);
    let published = crate::content::page_published(&document);
    let modified = crate::content::page_modified(&document);
    let mut directives = crate::crawl::meta_directives(&document, crate::crawl::WEB_AGENT);
    if let Some(value) = x_robots_tag {
        directives.merge(crate::crawl::header_directives(
            value,
            crate::crawl::WEB_AGENT,
        ));
    }
    let robots = directives.label();
    // RFC 8288 `Link:` targets resolve against the request URI — the
    // served URL — never the page's declared `<base href>`.
    let (next, prev) = link_header
        .zip(Url::parse(url).ok())
        .map(|(header, base)| crate::content::pagination_links(header, &base))
        .unwrap_or_default();
    let Ok(base) = Url::parse(url) else {
        // Unreachable for pages that were actually served — `raw_resolved`
        // only returns for a parseable URL — but keep the cap honest.
        let full = crate::content::main_markdown(&document, None, usize::MAX);
        let truncated = full.chars().count() > max_chars;
        return Dissected {
            markdown: crate::content::truncate_markdown(&full, max_chars),
            truncated,
            fingerprint,
            title,
            author,
            published,
            modified,
            robots,
            next,
            prev,
            links: Vec::new(),
            followable: Vec::new(),
            alternates: {
                let alternates = crate::content::language_alternates(&document, None);
                (!alternates.is_empty()).then_some(alternates)
            },
            language: crate::content::page_language(&document),
            description: crate::content::meta_description(&document),
            canonical: crate::content::canonical_url(&document, None),
            image: crate::content::lead_image(&document, None),
            records,
            feeds: {
                let feeds = crate::content::feed_links(&document, None);
                (!feeds.is_empty()).then_some(feeds)
            },
        };
    };
    // The served URL sets the crawl boundary; the declared `<base href>`
    // sets how the page's own relative links resolve.
    let served = base;
    let base = crate::content::document_base(&document, url).unwrap_or_else(|| served.clone());
    let full = crate::content::main_markdown(&document, Some(&base), usize::MAX);
    let truncated = full.chars().count() > max_chars;
    let markdown = crate::content::truncate_markdown(&full, max_chars);
    let links = crate::crawl::page_links_limited(&document, &base, crate::crawl::MAX_PAGE_LINKS);
    // Links only propagate when the page stays inside the crawl: a
    // `meta[name=robots]` or `X-Robots-Tag` `nofollow` forbids expanding
    // (the page itself is still returned), and a redirect that landed off
    // the seed's origin would otherwise smuggle the frontier onto another
    // site — its links resolve against *its* origin, not ours.
    let forbidden = !crate::crawl::same_origin(boundary, &served) || directives.nofollow;
    // A `<meta http-equiv=refresh>` page is a thin redirector: its only
    // meaningful frontier is the target, which the walk re-checks for
    // origin and paths at admission like any discovered link.
    let refresh = crate::content::meta_refresh_target(&document, Some(&base));
    let followable = if forbidden {
        Vec::new()
    } else if let Some(target) = refresh {
        // Normalise like the anchor candidates: `seen`/`frontier` dedupe on
        // the raw string, and an unnormalised refresh target would slip
        // past an identical anchor link and fetch the page twice.
        crate::crawl::normalize_url(&target).into_iter().collect()
    } else {
        crate::crawl::crawlable_links_limited(&document, &base, crate::crawl::MAX_PAGE_LINKS)
    }
    .into_iter()
    // An off-origin `<base href>` or refresh target can only ever resolve
    // to pages the walk itself refuses to fetch ("redirect left the
    // crawl's origin") — drop them here instead of spending page slots
    // on guaranteed error entries.
    .filter(|link| {
        Url::parse(link)
            .map(|url| crate::crawl::same_origin(boundary, &url))
            .unwrap_or(false)
    })
    .collect();
    Dissected {
        markdown,
        truncated,
        fingerprint,
        title,
        author,
        published,
        modified,
        robots,
        next,
        prev,
        links,
        followable,
        alternates: {
            let alternates = crate::content::language_alternates(&document, Some(&base));
            (!alternates.is_empty()).then_some(alternates)
        },
        language: crate::content::page_language(&document),
        description: crate::content::meta_description(&document),
        canonical: crate::content::canonical_url(&document, Some(&base)),
        image: crate::content::lead_image(&document, Some(&base)),
        records,
        feeds: {
            let feeds = crate::content::feed_links(&document, Some(&base));
            (!feeds.is_empty()).then_some(feeds)
        },
    }
}

/// Fetch and dissect one page; every failure degrades to an error entry
/// rather than aborting the crawl.
async fn fetch_page(
    reader: &PageReader,
    url: &str,
    boundary: &Url,
    depth: usize,
    bounds: &CrawlBounds,
) -> PageOutcome {
    let started = Instant::now();
    // The process-wide budget: overlapping /crawl requests share it, so no
    // caller can queue more than four fetches at a time.
    let Ok(_permit) = CRAWL_FETCHES.acquire().await else {
        return PageOutcome::error(url, depth, "the crawl scheduler is shut down", started);
    };
    let (served_body, final_url, hops) = match reader
        .served_resolved_same_origin(
            url,
            boundary,
            &bounds.language,
            &crate::fetch::ConditionalHeaders::NONE,
        )
        .await
    {
        Ok(parts) => parts,
        Err(reason) => return PageOutcome::error(url, depth, &reason, started),
    };
    // Candidates were admitted on their *requested* path; a redirect can
    // still land on a filtered path, so the served URL must pass again.
    // The seed itself is exempt — the caller chose it, and the contract is
    // that path filters gate discovered pages, never the seed.
    let served = crate::crawl::normalize_url(&final_url).unwrap_or_else(|| final_url.clone());
    if depth > 0 && !admitted(&served, bounds) {
        return PageOutcome::error(url, depth, "the redirect left the permitted paths", started);
    }
    let boundary = boundary.clone();
    let page_url = final_url.clone();
    let max_chars = bounds.max_chars;
    if let crate::fetch::ServedBody::Pdf {
        bytes,
        last_modified,
        etag,
    } = served_body
    {
        // A PDF is a leaf: its text fills `markdown` and it has no links to
        // expand, so it never widens the frontier.
        let digest = crate::crawl::body_digest(&bytes);
        return match crate::fetch::pdf::extract(bytes, usize::MAX).await {
            Ok(text) => {
                let truncated = text.chars().count() > max_chars;
                PageOutcome {
                    page: CrawledPage {
                        url: page_url,
                        depth,
                        status: "ok",
                        error: None,
                        error_kind: None,
                        retry_after_secs: None,
                        title: None,
                        last_modified,
                        etag,
                        digest: Some(digest),
                        author: None,
                        published: None,
                        modified: None,
                        robots: None,
                        next: None,
                        prev: None,
                        redirects: hops,
                        media_type: Some("pdf"),
                        markdown: Some(crate::content::truncate(&text, max_chars)),
                        links: None,
                        fingerprint: Some(format!(
                            "{:016x}",
                            crate::crawl::content_fingerprint(&text)
                        )),
                        truncated,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        alternates: None,
                        language: None,
                        description: None,
                        canonical: None,
                        image: None,
                        feeds: None,
                        records: None,
                    },
                    followable: Vec::new(),
                }
            }
            Err(reason) => PageOutcome::error(url, depth, &reason, started),
        };
    }
    // The crawl sends no validators, so a 304 can only be the server
    // misbehaving — record it like any other failed page.
    if let crate::fetch::ServedBody::NotModified { .. } = served_body {
        return PageOutcome::error(url, depth, "the page answered 304 Not Modified", started);
    }
    let crate::fetch::ServedBody::Markup {
        body,
        x_robots_tag,
        last_modified,
        etag,
        link_header,
    } = served_body
    else {
        // Unreachable while Pdf and NotModified are handled above — keep
        // a page error rather than a panic if that ever changes.
        return PageOutcome::error(url, depth, "the page served an unexpected kind", started);
    };
    let digest = crate::crawl::body_digest(body.as_bytes());
    let include_records = bounds.include_records;
    let parts = match tokio::task::spawn_blocking(move || {
        dissect(
            &body,
            &final_url,
            &boundary,
            x_robots_tag.as_deref(),
            link_header.as_deref(),
            max_chars,
            include_records,
        )
    })
    .await
    {
        Ok(parts) => parts,
        Err(join) => {
            return PageOutcome::error(
                url,
                depth,
                &format!("page analysis failed: {join}"),
                started,
            );
        }
    };
    PageOutcome {
        page: CrawledPage {
            // The URL the page was finally served from: a redirect must not
            // relabel another site's content under the requested address.
            url: page_url,
            depth,
            status: "ok",
            error: None,
            error_kind: None,
            retry_after_secs: None,
            title: parts.title,
            last_modified,
            etag,
            digest: Some(digest),
            author: parts.author,
            published: parts.published,
            modified: parts.modified,
            robots: parts.robots,
            next: parts.next,
            prev: parts.prev,
            redirects: hops,
            media_type: None,
            markdown: Some(parts.markdown),
            links: bounds.include_links.then_some(parts.links),
            fingerprint: Some(parts.fingerprint),
            truncated: parts.truncated,
            elapsed_ms: started.elapsed().as_millis() as u64,
            alternates: parts.alternates,
            language: parts.language,
            description: parts.description,
            canonical: parts.canonical,
            image: parts.image,
            feeds: parts.feeds,
            records: bounds.include_records.then_some(parts.records),
        },
        followable: parts.followable,
    }
}

/// How long to pause after a page answered `429` or `503` — the statuses
/// the fetch itself retries once on `Retry-After`. The hint echoed in the
/// error is used when it parses as seconds (capped like the fetch's own
/// wait), otherwise a polite one-second default.
fn throttle_delay(error: &str) -> Option<Duration> {
    if !error.contains("the page answered 429") && !error.contains("the page answered 503") {
        return None;
    }
    let hinted = crate::crawl::retry_after_secs(error).unwrap_or(1).min(6);
    Some(Duration::from_secs(hinted))
}

/// Crawl `seed` breadth-first within the request bounds.
///
/// Fetches run level by level so depth is exact and deduplication settles
/// before the next hop; inside a level up to four pages are in flight and
/// results are sorted back into document order, keeping the output stable.
/// A failing page never aborts the crawl — it becomes an error entry — but
/// a failing *seed* is handed back to the handler, which like `/map`
/// answers 502: a report for a seed that was never read would look like a
/// successful empty crawl.
async fn crawl_site(
    reader: &PageReader,
    seed: &str,
    bounds: &CrawlBounds,
) -> Result<CrawlReport, String> {
    let started = Instant::now();
    let deadline = started + CRAWL_DEADLINE;
    let mut errors: Vec<String> = Vec::new();
    let mut pages: Vec<CrawledPage> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::from([seed.to_string()]);
    let mut frontier: Vec<String> = vec![seed.to_string()];
    // Served URLs of pages already in the report: two candidates in one
    // level can converge on the same final URL through redirects, and the
    // answer must not list the same page twice.
    let mut served_urls: BTreeSet<String> = BTreeSet::new();
    // The crawl boundary is the seed's origin: a redirect that lands
    // elsewhere must not smuggle the frontier onto another site.
    let boundary = Url::parse(seed).map_err(|_| "not a valid URL".to_string())?;
    // A site that names a Crawl-delay gets one request at a time with the
    // declared pause in between; the deadline still bounds the whole
    // crawl. A 429 later in the walk can raise this too — see the level
    // loop below.
    let mut pacing = reader
        .crawl_delay(seed)
        .await
        .filter(|delay| !delay.is_zero());
    let mut truncated = false;
    let mut deadline_hit = false;
    let mut fetches_done = 0usize;
    let mut level = 0usize;

    'outer: while level <= bounds.depth && !frontier.is_empty() && pages.len() < bounds.limit {
        // The deadline is checked once per level and bounds that level's
        // fetches, so a page may overstay by at most one fetch timeout.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            deadline_hit = true;
            break;
        }
        let budget = bounds.limit - pages.len();
        if frontier.len() > budget {
            // More candidates than the page limit allows.
            truncated = true;
        }
        let level_urls: Vec<String> = frontier.drain(..budget.min(frontier.len())).collect();
        if level == 0 && bounds.include_sitemap && bounds.depth > 0 {
            // Declared-only pages a link walk cannot reach: the site's own
            // sitemap joins the frontier as depth-1 candidates. Seed-page
            // links are skipped — breadth-first discovery covers those, and
            // skipping the seed-body read also avoids fetching the seed
            // twice in one crawl. At depth 0 the walk ends after the seed,
            // so no candidates are queued at all.
            match crate::extract::map_site(reader, seed, crate::extract::MAX_MAP_URLS, false).await
            {
                Ok(report) => {
                    errors.extend(report.errors);
                    for mapped in report.urls {
                        if mapped.source == crate::extract::UrlSource::SeedLinks {
                            continue;
                        }
                        if !admitted(&mapped.url, bounds) || seen.contains(&mapped.url) {
                            continue;
                        }
                        if frontier.len() >= MAX_FRONTIER_URLS {
                            truncated = true;
                            break;
                        }
                        seen.insert(mapped.url.clone());
                        frontier.push(mapped.url);
                    }
                }
                Err(message) => errors.push(format!("sitemap seeding failed: {message}")),
            }
        }
        let mut outcomes: Vec<(usize, PageOutcome)> = Vec::new();
        if let Some(delay) = pacing {
            for (order, url) in level_urls.iter().enumerate() {
                if fetches_done > 0 {
                    if deadline.saturating_duration_since(Instant::now()) <= delay {
                        deadline_hit = true;
                        break 'outer;
                    }
                    tokio::time::sleep(delay).await;
                }
                let outcome = fetch_page(reader, url, &boundary, level, bounds).await;
                fetches_done += 1;
                outcomes.push((order, outcome));
            }
        } else {
            let mut in_flight: FuturesUnordered<_> = level_urls
                .iter()
                .enumerate()
                .map(|(order, url)| {
                    let boundary = boundary.clone();
                    async move {
                        let outcome = fetch_page(reader, url, &boundary, level, bounds).await;
                        (order, outcome)
                    }
                })
                .collect();
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    done = in_flight.next() => {
                        match done {
                            // Count here too: a later level can switch to
                            // the paced branch (429 throttle, Crawl-delay
                            // is seed-wide), and it must not skip the wait
                            // before its first fetch.
                            Some(item) => {
                                fetches_done += 1;
                                outcomes.push(item);
                            }
                            None => break,
                        }
                    }
                    _ = &mut sleep => {
                        deadline_hit = true;
                        break;
                    }
                }
            }
            // Fetches that had not answered yet are dropped with `in_flight`
            // when it goes out of scope; the collected ones are counted.
        }
        outcomes.sort_by_key(|(order, _)| *order);
        // A 429 from the site asks for slower traffic: the hinted
        // Retry-After — or a polite default — joins the same serial pacing
        // Crawl-delay uses, so the rest of this crawl does not keep
        // hammering a host that just throttled it.
        if let Some(delay) = outcomes
            .iter()
            .filter_map(|(_, outcome)| outcome.page.error.as_deref())
            .filter_map(throttle_delay)
            .max()
        {
            pacing = Some(pacing.unwrap_or(Duration::ZERO).max(delay));
        }
        for (_, outcome) in outcomes {
            // A redirect can serve the page from another URL than was
            // requested; a later link to that URL must not refetch it, and
            // a converged page already reported is not listed twice.
            if outcome.page.status == "ok"
                && let Some(served) = crate::crawl::normalize_url(&outcome.page.url)
            {
                seen.insert(served.clone());
                if !served_urls.insert(served) {
                    continue;
                }
            }
            // Links are only queued when another level may run; at the
            // deepest allowed level they would never be fetched.
            if level < bounds.depth {
                for link in &outcome.followable {
                    if !admitted(link, bounds) || seen.contains(link) {
                        continue;
                    }
                    // The queue is bounded as well as the page count: a link
                    // farm cannot grow memory without limit for the price of
                    // one request. Overflow is reported as truncation, and a
                    // dropped candidate stays unfetched — not marked seen.
                    if frontier.len() >= MAX_FRONTIER_URLS {
                        truncated = true;
                        continue;
                    }
                    seen.insert(link.clone());
                    frontier.push(link.clone());
                }
            }
            pages.push(outcome.page);
        }
        level += 1;
    }

    if !frontier.is_empty() && pages.len() >= bounds.limit {
        // The limit fired with admitted candidates still queued.
        truncated = true;
    }
    if deadline_hit {
        truncated = true;
        errors.push(format!(
            "crawl deadline of {}s reached; the pages collected so far are returned",
            CRAWL_DEADLINE.as_secs()
        ));
    }
    match pages.first() {
        Some(page) if page.status == "error" => {
            return Err(page
                .error
                .clone()
                .unwrap_or_else(|| "the seed page could not be read".to_string()));
        }
        None => return Err("the crawl visited no pages".to_string()),
        _ => {}
    }
    Ok(CrawlReport {
        seed: seed.to_string(),
        pages,
        truncated,
        elapsed_ms: started.elapsed().as_millis() as u64,
        errors,
    })
}

/// `GET /crawl`: bounded breadth-first crawl of a site.
pub async fn crawl(
    State(state): State<AppState>,
    Query(params): Query<CrawlParams>,
    peer: ClientAddr,
    headers: HeaderMap,
) -> Response {
    let Some(url) = url_argument(&params.url) else {
        return error(
            StatusCode::BAD_REQUEST,
            "url is required and must be an absolute http(s) URL",
        );
    };
    // Validation before the limiter, like the other routes: a malformed URL
    // is a plain 400, never a 429 challenge.
    let Some(seed) = crate::crawl::normalize_url(&url) else {
        return error(
            StatusCode::BAD_REQUEST,
            "url is required and must be an absolute http(s) URL",
        );
    };
    if let Some(response) = super::handlers::limiter_response(
        &state,
        "json",
        state.limiter.check(peer.0, &headers, "json"),
    ) {
        return response;
    }
    let include = match path_patterns(params.include_paths.as_deref(), "include_paths") {
        Ok(patterns) => patterns,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let exclude = match path_patterns(params.exclude_paths.as_deref(), "exclude_paths") {
        Ok(patterns) => patterns,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let language = match crate::fetch::AcceptLanguage::parse(
        params.accept_language.as_deref().unwrap_or_default(),
    ) {
        Ok(language) => language,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let bounds = CrawlBounds {
        limit: params
            .limit
            .unwrap_or(DEFAULT_CRAWL_PAGES)
            .clamp(1, MAX_CRAWL_PAGES),
        depth: params.depth.unwrap_or(1).clamp(0, MAX_CRAWL_DEPTH),
        max_chars: params
            .max_chars
            .unwrap_or(DEFAULT_PAGE_CHARS)
            .clamp(1, MAX_PAGE_CHARS),
        include_links: flag_enabled(&params.include_links),
        include_records: flag_enabled(&params.include_records),
        include,
        exclude,
        language,
        include_sitemap: flag_enabled(&params.include_sitemap),
    };
    match crawl_site(&state.searcher.page_reader, &seed, &bounds).await {
        Ok(report) => Json(report).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, &message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_url_is_a_bad_request() {
        for missing in [None, Some(String::new()), Some("   ".to_string())] {
            assert!(url_argument(&missing).is_none(), "{missing:?}");
        }
    }

    #[test]
    fn a_throttled_answer_names_a_bounded_pause() {
        // No hint in the message — a polite one-second default.
        assert_eq!(
            throttle_delay("the page answered 429"),
            Some(Duration::from_secs(1))
        );
        // The echoed Retry-After parses.
        assert_eq!(
            throttle_delay(
                "the page answered 429 Too Many Requests; the site asks to retry after 4"
            ),
            Some(Duration::from_secs(4))
        );
        // 503 signals the same "slow down"; a huge hint is capped.
        assert_eq!(
            throttle_delay(
                "the page answered 503 Service Unavailable; the site asks to retry after 99"
            ),
            Some(Duration::from_secs(6))
        );
        // Junk hints and other statuses are not throttling signals.
        assert_eq!(
            throttle_delay("the page answered 429; the site asks to retry after bogus"),
            Some(Duration::from_secs(1))
        );
        assert_eq!(throttle_delay("the page answered 404"), None);
    }

    #[test]
    fn a_non_http_seed_is_rejected_before_crawling() {
        assert!(crate::crawl::normalize_url("ftp://example.com/x").is_none());
        assert!(crate::crawl::normalize_url("javascript:alert(1)").is_none());
        assert!(crate::crawl::normalize_url("https://example.com/").is_some());
    }

    #[test]
    fn bad_path_patterns_name_the_pattern() {
        let message = path_patterns(Some("^/docs,["), "exclude_paths").unwrap_err();
        assert!(message.contains("exclude_paths"), "{message}");
    }

    #[test]
    fn path_patterns_are_capped() {
        let nine = (0..MAX_PATH_PATTERNS + 1)
            .map(|index| format!("p{index}"))
            .collect::<Vec<_>>()
            .join(",");
        let patterns = path_patterns(Some(&nine), "include_paths").unwrap();
        assert_eq!(patterns.len(), MAX_PATH_PATTERNS);
    }

    #[test]
    fn candidates_are_filtered_by_path_and_exclude_wins() {
        let bounds = CrawlBounds {
            depth: 1,
            limit: 10,
            max_chars: 100,
            include_links: false,
            include_records: false,
            include: path_patterns(Some("^/docs"), "include_paths").unwrap(),
            exclude: path_patterns(Some("private"), "exclude_paths").unwrap(),
            language: crate::fetch::AcceptLanguage::default(),
            include_sitemap: false,
        };
        assert!(admitted("https://example.com/docs/a", &bounds));
        assert!(admitted("https://example.com/docs/a?page=2", &bounds));
        assert!(!admitted("https://example.com/blog/a", &bounds));
        assert!(!admitted("https://example.com/docs/private/x", &bounds));
        let open = CrawlBounds {
            depth: 1,
            limit: 10,
            max_chars: 100,
            include_links: false,
            include_records: false,
            include: Vec::new(),
            exclude: Vec::new(),
            language: crate::fetch::AcceptLanguage::default(),
            include_sitemap: false,
        };
        assert!(admitted("https://example.com/anything", &open));
    }

    #[test]
    fn the_report_serialises_like_the_map_report() {
        let report = CrawlReport {
            seed: "https://example.com/".into(),
            pages: vec![
                CrawledPage {
                    url: "https://example.com/".into(),
                    depth: 0,
                    status: "ok",
                    error: None,
                    error_kind: None,
                    retry_after_secs: None,
                    title: Some("Root".into()),
                    last_modified: None,
                    etag: None,
                    digest: None,
                    author: None,
                    published: None,
                    modified: None,
                    robots: None,
                    next: None,
                    prev: None,
                    redirects: 0,
                    media_type: None,
                    markdown: Some("hello".into()),
                    links: None,
                    fingerprint: Some("000000000000002a".into()),
                    truncated: false,
                    elapsed_ms: 3,
                    alternates: None,
                    language: None,
                    description: None,
                    canonical: None,
                    image: None,
                    feeds: None,
                    records: None,
                },
                CrawledPage {
                    url: "https://example.com/blocked".into(),
                    depth: 1,
                    status: "error",
                    error: Some("robots".into()),
                    error_kind: Some("robots"),
                    retry_after_secs: None,
                    title: None,
                    last_modified: None,
                    etag: None,
                    digest: None,
                    author: None,
                    published: None,
                    modified: None,
                    robots: None,
                    next: None,
                    prev: None,
                    redirects: 0,
                    media_type: None,
                    markdown: None,
                    links: None,
                    fingerprint: None,
                    truncated: false,
                    elapsed_ms: 1,
                    alternates: None,
                    language: None,
                    description: None,
                    canonical: None,
                    image: None,
                    feeds: None,
                    records: None,
                },
            ],
            truncated: true,
            elapsed_ms: 7,
            errors: vec!["crawl deadline of 90s reached".into()],
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["pages"][0]["status"], "ok");
        assert_eq!(value["pages"][0]["fingerprint"], "000000000000002a");
        assert_eq!(value["pages"][1]["status"], "error");
        assert!(value["pages"][1].get("markdown").is_none());
        assert!(value["pages"][1]["fingerprint"].is_null());
        assert_eq!(value["truncated"], true);
    }
}
