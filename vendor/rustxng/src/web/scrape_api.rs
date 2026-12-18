//! `/scrape`: one page as agent-ready output in a single call.
//!
//! `/extract` answers with structured records only and `/map` with URLs
//! only; `/scrape` returns the formats an agent actually reads — the page's
//! main text, its same-origin links, its structured records, the served
//! markup and a content fingerprint — all derived from one fetch and one
//! parse. `POST /scrape` runs the same pipeline over a small batch of URLs.
//!
//! Pages are read through the shared checked page reader: destinations are
//! validated (no private addresses, no unvalidated redirects), robots.txt is
//! honoured and the body is size-bounded. The limiter applies like every
//! other fetch route.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use super::AppState;
use super::extract_api::{error, flag_enabled, url_argument};
use super::limiter::ClientAddr;
use crate::extract::{MAX_RECORDS, Record};
use crate::fetch::PageReader;

/// Characters of `markdown` (and `raw`) when the caller does not ask for a
/// number — the same default MCP `read_page` uses.
const DEFAULT_CHARS: usize = 4_000;
/// Most characters `max_chars` may ask for — the `read_page` cap.
const MAX_CHARS: usize = 20_000;
/// Most URLs one `POST /scrape` accepts: a batch is bounded work.
const MAX_BATCH_URLS: usize = 16;
/// Pages of one batch fetched at the same time, like the renderer pool.
const BATCH_CONCURRENCY: usize = 4;
/// Whole-batch budget: the cost of one request must not grow with its URL
/// count, the same reason `/research` runs under a deadline.
const BATCH_DEADLINE: Duration = Duration::from_secs(60);

/// An output format `/scrape` derives from the fetched document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    /// The main content as Markdown (`content::main_markdown`).
    Markdown,
    /// Same-origin links (`crawl::page_links`).
    Links,
    /// Structured records (`extract::records_from_document`).
    Records,
    /// The served markup, capped at `max_chars`.
    Raw,
}

impl Format {
    fn named(name: &str) -> Option<Self> {
        match name {
            "markdown" => Some(Self::Markdown),
            "links" => Some(Self::Links),
            "records" => Some(Self::Records),
            "raw" => Some(Self::Raw),
            _ => None,
        }
    }
}

/// The requested formats, deduplicated, in the order the caller named them.
/// `markdown` is the default: it is the one format every caller wants. An
/// unknown name is an error naming the bad value, not a silent skip.
pub(crate) fn formats<'a>(names: impl Iterator<Item = &'a str>) -> Result<Vec<Format>, String> {
    let mut formats = Vec::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let Some(format) = Format::named(name) else {
            return Err(format!(
                "unknown format {name:?} (expected markdown, links, records or raw)"
            ));
        };
        if !formats.contains(&format) {
            formats.push(format);
        }
    }
    if formats.is_empty() {
        formats.push(Format::Markdown);
    }
    Ok(formats)
}

/// What one URL produced. Only the requested fields are serialised, so the
/// answer carries exactly what the caller asked for — and on failure only
/// `status` and `error`, never a half-filled record.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ScrapeResult {
    pub url: String,
    /// `ok` when the page was fetched and parsed, `error` otherwise.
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
    pub elapsed_ms: u64,
    /// The `markdown` text hit `max_chars`.
    pub truncated: bool,
    /// `<title>` or `og:title` of the served page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `meta[name=description]` or `og:description` of the served page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `link[rel=canonical]` resolved against the served URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical: Option<String>,
    /// The page's lead image (`og:image` or the social variants),
    /// resolved against the served URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The page's `<html lang>` value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// `pdf` when the served body was a document rather than markup — the
    /// metadata/links fields are then empty by nature, not by failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<&'static str>,
    /// `Last-Modified` of the final response, when the server sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// `ETag` of the final response — feed it back for conditional
    /// re-fetching later.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// `sha256:` hex of the body the pipeline consumed (decoded markup,
    /// raw PDF bytes) — unlike `fingerprint` it catches changes anywhere
    /// in what was served, not only in the readable text.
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
    /// Syndication feeds the page advertises (`link[rel=alternate]` with an
    /// RSS/Atom/JSON-Feed type), resolved against the served URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feeds: Option<Vec<String>>,
    /// Indexing restrictions the page asks for, merged from
    /// `<meta name=robots>` and `X-Robots-Tag` (e.g. `"noindex,nofollow"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub robots: Option<String>,
    /// `link[rel=alternate][hreflang]` language variants, resolved against
    /// the served URL — the page's declared translations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternates: Option<std::collections::BTreeMap<String, String>>,
    /// `rel=next`/`rel=prev` from the `Link:` response header, resolved
    /// against the served URL — docs series and paginated APIs advertise
    /// their neighbours there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    /// Redirect hops followed to reach `url`; absent when the request was
    /// served directly. Part of the answer's provenance.
    #[serde(skip_serializing_if = "no_redirects")]
    pub redirects: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<Record>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    /// `content_fingerprint` of the full readable text as 16 lowercase hex
    /// digits: stable across serialisation and `max_chars`, easy to store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

/// `redirects` stays out of the answer when the page was served directly.
fn no_redirects(hops: &u16) -> bool {
    *hops == 0
}

impl ScrapeResult {
    /// A result for a URL that could not be scraped: batches report it per
    /// entry instead of failing the whole request.
    fn failed(url: &str, message: String, started: Instant) -> Self {
        let error_kind = Some(crate::crawl::error_kind(&message));
        let retry_after_secs = crate::crawl::retry_after_secs(&message);
        Self {
            url: url.to_string(),
            status: "error",
            error: Some(message),
            error_kind,
            retry_after_secs,
            elapsed_ms: started.elapsed().as_millis() as u64,
            truncated: false,
            title: None,
            description: None,
            canonical: None,
            image: None,
            language: None,
            media_type: None,
            last_modified: None,
            etag: None,
            digest: None,
            author: None,
            published: None,
            modified: None,
            feeds: None,
            robots: None,
            alternates: None,
            next: None,
            prev: None,
            redirects: 0,
            markdown: None,
            links: None,
            records: None,
            raw: None,
            fingerprint: None,
        }
    }
}

/// Fetch `url` once and derive every requested format from the one parsed
/// document. Errors land in the result so a bad URL cannot sink a batch.
/// Shared with the MCP `scrape_page` tool: it runs the same pipeline under
/// that session's page reader and URL policy.
pub(crate) async fn scrape_one(
    reader: &PageReader,
    url: &str,
    formats: &[Format],
    max_chars: usize,
    include_fingerprint: bool,
    language: &crate::fetch::AcceptLanguage,
    conditional: &crate::fetch::ConditionalHeaders,
) -> ScrapeResult {
    let started = Instant::now();
    // A `<meta http-equiv=refresh>` may soft-redirect the page once — like
    // an HTTP redirect it is followed, re-checked end to end, and folded
    // into `redirects`. The caller's validators describe the first
    // document only, so they never ride the follow-up fetch.
    let mut url = url.to_string();
    let mut conditional = conditional.clone();
    let mut meta_followed = false;
    let mut total_hops = 0u16;
    loop {
        // The answer is labelled with the URL the page was finally served
        // from and its links resolve against it — redirects would
        // otherwise misattribute content to the requested address and
        // mis-resolve every relative href.
        let (served, final_url, hops) =
            match reader.served_resolved(&url, language, &conditional).await {
                Ok(served) => served,
                Err(message) => return ScrapeResult::failed(&url, message, started),
            };
        total_hops = total_hops.saturating_add(hops);
        // The caller's validators still hold — no body was served to parse.
        // (`fetch` itself rejects a 304 it never sent validators for, so a
        // `NotModified` reaching this arm is always an authorised answer.)
        if let crate::fetch::ServedBody::NotModified {
            last_modified,
            etag,
        } = served
        {
            return ScrapeResult {
                url: final_url,
                status: "not_modified",
                error: None,
                error_kind: None,
                retry_after_secs: None,
                elapsed_ms: started.elapsed().as_millis() as u64,
                truncated: false,
                title: None,
                description: None,
                canonical: None,
                image: None,
                language: None,
                media_type: None,
                last_modified,
                etag,
                digest: None,
                author: None,
                published: None,
                modified: None,
                feeds: None,
                robots: None,
                alternates: None,
                next: None,
                prev: None,
                redirects: total_hops,
                markdown: None,
                links: None,
                records: None,
                raw: None,
                fingerprint: None,
            };
        }
        if let crate::fetch::ServedBody::Pdf {
            bytes,
            last_modified,
            etag,
        } = served
        {
            // A PDF has no markup to parse: the `markdown` field carries the
            // extracted text, and formats that need markup stay absent.
            let digest = crate::crawl::body_digest(&bytes);
            return match crate::fetch::pdf::extract(bytes, usize::MAX).await {
                Ok(text) => {
                    let truncated = text.chars().count() > max_chars;
                    ScrapeResult {
                        url: final_url,
                        status: "ok",
                        error: None,
                        error_kind: None,
                        retry_after_secs: None,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        truncated,
                        title: None,
                        description: None,
                        canonical: None,
                        image: None,
                        language: None,
                        media_type: Some("pdf"),
                        last_modified,
                        etag,
                        digest: Some(digest),
                        author: None,
                        published: None,
                        modified: None,
                        feeds: None,
                        robots: None,
                        alternates: None,
                        next: None,
                        prev: None,
                        redirects: total_hops,
                        markdown: formats
                            .contains(&Format::Markdown)
                            .then(|| crate::content::truncate(&text, max_chars)),
                        links: None,
                        records: None,
                        raw: None,
                        fingerprint: include_fingerprint
                            .then(|| format!("{:016x}", crate::crawl::content_fingerprint(&text))),
                    }
                }
                Err(message) => ScrapeResult::failed(&final_url, message, started),
            };
        }
        let crate::fetch::ServedBody::Markup {
            body,
            x_robots_tag,
            last_modified,
            etag,
            link_header,
        } = served
        else {
            unreachable!("non-PDF bodies are markup")
        };
        // Digest the body as consumed (decoded, post-render) so a caller
        // can spot any upstream change, not only readable-text churn.
        let digest = crate::crawl::body_digest(body.as_bytes());
        // RFC 8288 `Link:` targets resolve against the request URI — the
        // served URL — never the page's declared `<base href>`.
        let (next, prev) = link_header
            .as_deref()
            .zip(url::Url::parse(&final_url).ok())
            .map(|(header, base)| crate::content::pagination_links(header, &base))
            .unwrap_or_default();
        let owned_url = final_url.clone();
        let owned_formats = formats.to_vec();
        // Parsing several MiB of markup is CPU work; like the reader's own text
        // extraction it runs off the async workers, which matters when a batch
        // scrapes several pages at once.
        let derived = tokio::task::spawn_blocking(move || {
            let document = scraper::Html::parse_document(&body);
            // Metadata and links resolve against the URL the page was served
            // from — or the `<base href>` it declares — so a redirect cannot
            // mislabel canonicals or relative hrefs.
            let base = crate::content::document_base(&document, &owned_url);
            let refresh = crate::content::meta_refresh_target(&document, base.as_ref());
            let mut result = ScrapeResult {
                url: owned_url,
                status: "ok",
                error: None,
                error_kind: None,
                retry_after_secs: None,
                elapsed_ms: 0,
                truncated: false,
                title: crate::content::page_title(&document),
                description: crate::content::meta_description(&document),
                canonical: crate::content::canonical_url(&document, base.as_ref()),
                image: crate::content::lead_image(&document, base.as_ref()),
                language: crate::content::page_language(&document),
                media_type: None,
                last_modified,
                etag,
                digest: Some(digest),
                author: crate::content::page_author(&document),
                published: crate::content::page_published(&document),
                modified: crate::content::page_modified(&document),
                feeds: {
                    let feeds = crate::content::feed_links(&document, base.as_ref());
                    (!feeds.is_empty()).then_some(feeds)
                },
                robots: {
                    let mut directives =
                        crate::crawl::meta_directives(&document, crate::crawl::WEB_AGENT);
                    if let Some(value) = x_robots_tag.as_deref() {
                        directives.merge(crate::crawl::header_directives(
                            value,
                            crate::crawl::WEB_AGENT,
                        ));
                    }
                    directives.label()
                },
                alternates: {
                    let alternates = crate::content::language_alternates(&document, base.as_ref());
                    (!alternates.is_empty()).then_some(alternates)
                },
                next,
                prev,
                redirects: total_hops,
                markdown: None,
                links: None,
                records: None,
                raw: None,
                fingerprint: None,
            };
            // The fingerprint hashes the *whole* readable text, so it is stable
            // across `max_chars` choices and two pages cannot collide by sharing
            // a prefix; the markdown field is then capped separately.
            if include_fingerprint || owned_formats.contains(&Format::Markdown) {
                if include_fingerprint {
                    let full = crate::content::main_text_limited(&document, usize::MAX);
                    result.fingerprint =
                        Some(format!("{:016x}", crate::crawl::content_fingerprint(&full)));
                }
                if owned_formats.contains(&Format::Markdown) {
                    let full = crate::content::main_markdown(&document, base.as_ref(), usize::MAX);
                    result.truncated |= full.chars().count() > max_chars;
                    result.markdown = Some(crate::content::truncate_markdown(&full, max_chars));
                }
            }
            for format in &owned_formats {
                match format {
                    Format::Markdown => {}
                    Format::Links => {
                        // `body` only returns for a parseable URL, so the None
                        // arm here is an empty list, never a panic.
                        result.links = Some(
                            base.as_ref()
                                .map(|base| {
                                    crate::crawl::page_links_limited(
                                        &document,
                                        base,
                                        crate::crawl::MAX_PAGE_LINKS,
                                    )
                                })
                                .unwrap_or_default(),
                        );
                    }
                    Format::Records => {
                        result.records = Some(crate::extract::records_from_document(
                            &result.url,
                            &document,
                            MAX_RECORDS,
                        ));
                    }
                    Format::Raw => {
                        result.truncated |= body.chars().count() > max_chars;
                        result.raw = Some(crate::content::truncate(&body, max_chars));
                    }
                }
            }
            (result, refresh)
        })
        .await;
        match derived {
            Ok((mut result, refresh)) => {
                // One meta-refresh hop, counting like an HTTP redirect. A
                // same-URL target would just re-fetch this page — treated as
                // served instead of looping.
                if !meta_followed
                    && let Some(target) = refresh
                    && target != final_url
                {
                    meta_followed = true;
                    url = target;
                    conditional = crate::fetch::ConditionalHeaders::NONE;
                    total_hops += 1;
                    continue;
                }
                result.redirects = total_hops;
                result.elapsed_ms = started.elapsed().as_millis() as u64;
                return result;
            }
            Err(_join) => {
                return ScrapeResult::failed(
                    &final_url,
                    // A join error can carry the panic payload — do not let
                    // internal details leak into the client-visible error.
                    "the page could not be processed".to_string(),
                    started,
                );
            }
        }
    }
}

/// The URL argument as an absolute http(s) URL, or the message behind the
/// 400 both `/map` and `/extract` answer when `url` is missing, blank or of
/// another scheme.
pub(crate) fn scrape_url(url: &Option<String>) -> Result<String, &'static str> {
    let Some(url) = url_argument(url) else {
        return Err("url is required and must be an absolute http(s) URL");
    };
    match reqwest::Url::parse(&url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => Ok(url),
        _ => Err("url is required and must be an absolute http(s) URL"),
    }
}

/// Query parameters of `GET /scrape`.
#[derive(Debug, Deserialize)]
pub struct ScrapeParams {
    pub url: Option<String>,
    /// Comma-separated output formats; `markdown` when absent.
    pub formats: Option<String>,
    /// Most characters of `markdown`/`raw`; clamped to `MAX_CHARS`.
    pub max_chars: Option<usize>,
    /// Flag: present and not an explicit off value enables `fingerprint`.
    pub include_fingerprint: Option<String>,
    /// Explicit Accept-Language preference for the upstream fetch.
    pub accept_language: Option<String>,
    /// Conditional re-fetch: `If-Modified-Since` validator.
    pub if_modified_since: Option<String>,
    /// Conditional re-fetch: `If-None-Match` validator.
    pub if_none_match: Option<String>,
}

/// `GET /scrape`: one page as agent-ready output.
pub async fn scrape(
    State(state): State<AppState>,
    Query(params): Query<ScrapeParams>,
    peer: ClientAddr,
    headers: HeaderMap,
) -> Response {
    let url = match scrape_url(&params.url) {
        Ok(url) => url,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    if let Some(response) = super::handlers::limiter_response(
        &state,
        "json",
        state.limiter.check(peer.0, &headers, "json"),
    ) {
        return response;
    }
    let formats = match formats(params.formats.as_deref().unwrap_or_default().split(',')) {
        Ok(formats) => formats,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let language = match crate::fetch::AcceptLanguage::parse(
        params.accept_language.as_deref().unwrap_or_default(),
    ) {
        Ok(language) => language,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let conditional = match crate::fetch::ConditionalHeaders::parse(
        params.if_modified_since.as_deref(),
        params.if_none_match.as_deref(),
    ) {
        Ok(conditional) => conditional,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let max_chars = params
        .max_chars
        .unwrap_or(DEFAULT_CHARS)
        .clamp(1, MAX_CHARS);
    let result = scrape_one(
        &state.searcher.page_reader,
        &url,
        &formats,
        max_chars,
        flag_enabled(&params.include_fingerprint),
        &language,
        &conditional,
    )
    .await;
    if result.status == "ok" || result.status == "not_modified" {
        Json(result).into_response()
    } else {
        (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": result
                    .error
                    .as_deref()
                    .unwrap_or("the page could not be scraped"),
                "error_kind": result.error_kind,
            })),
        )
            .into_response()
    }
}

/// JSON body of `POST /scrape`.
#[derive(Debug, Deserialize)]
pub struct BatchRequest {
    /// Absolute http(s) URLs to scrape: 1 to `MAX_BATCH_URLS`. `default` so
    /// a missing field is the same 400 as an empty list.
    #[serde(default)]
    pub urls: Vec<String>,
    /// Output formats; `["markdown"]` when absent.
    #[serde(default)]
    pub formats: Vec<String>,
    /// Most characters of `markdown`/`raw` per page.
    #[serde(default)]
    pub max_chars: Option<usize>,
    /// Include the content fingerprint of each page.
    #[serde(default)]
    pub include_fingerprint: bool,
    /// Explicit Accept-Language preference for every fetch in the batch.
    #[serde(default)]
    pub accept_language: String,
    /// Conditional re-fetch: `If-Modified-Since` for every URL in the batch.
    #[serde(default)]
    pub if_modified_since: Option<String>,
    /// Conditional re-fetch: `If-None-Match` for every URL in the batch.
    #[serde(default)]
    pub if_none_match: Option<String>,
}

/// The `POST /scrape` answer: one entry per requested URL, in request order.
#[derive(Debug, Serialize)]
pub struct BatchReport {
    pub results: Vec<ScrapeResult>,
    /// Wall time for the whole batch — parity with `CrawlReport`.
    pub elapsed_ms: u64,
}

/// `POST /scrape`: the same pipeline over a small batch of URLs.
///
/// One failing URL must not sink the batch — its entry carries
/// `status: "error"` and the reason — but the batch as a whole stays
/// bounded: at most `BATCH_CONCURRENCY` pages in flight and a
/// `BATCH_DEADLINE` budget. Entries the deadline interrupts are reported
/// as errors rather than silently dropped.
pub async fn scrape_batch(
    State(state): State<AppState>,
    peer: ClientAddr,
    headers: HeaderMap,
    Json(request): Json<BatchRequest>,
) -> Response {
    let started = Instant::now();
    if request.urls.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "urls is required: a non-empty list of absolute http(s) URLs",
        );
    }
    if request.urls.len() > MAX_BATCH_URLS {
        return error(
            StatusCode::BAD_REQUEST,
            &format!("at most {MAX_BATCH_URLS} urls per request"),
        );
    }
    // One limiter check per request, like the other fetch routes: the batch
    // is one caller action even though it touches several pages.
    if let Some(response) = super::handlers::limiter_response(
        &state,
        "json",
        state.limiter.check(peer.0, &headers, "json"),
    ) {
        return response;
    }
    // Elements may carry a comma-separated list too — the same spelling
    // `GET ?formats=a,b` accepts — so a client need not care which wire
    // shape it chose.
    let formats = match formats(request.formats.iter().flat_map(|f| f.split(','))) {
        Ok(formats) => formats,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let max_chars = request
        .max_chars
        .unwrap_or(DEFAULT_CHARS)
        .clamp(1, MAX_CHARS);
    let include_fingerprint = request.include_fingerprint;
    let language = match crate::fetch::AcceptLanguage::parse(&request.accept_language) {
        Ok(language) => language,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let conditional = match crate::fetch::ConditionalHeaders::parse(
        request.if_modified_since.as_deref(),
        request.if_none_match.as_deref(),
    ) {
        Ok(conditional) => conditional,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    // One fetch per distinct URL: `canonical` maps each slot to the index
    // of the URL's first occurrence, so a repeated entry shares the fetch.
    let mut first_of: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(request.urls.len());
    let canonical: Vec<usize> = request
        .urls
        .iter()
        .enumerate()
        .map(|(index, url)| *first_of.entry(url.trim().to_string()).or_insert(index))
        .collect();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(BATCH_CONCURRENCY));
    let mut pending = FuturesUnordered::new();
    for (index, url) in request.urls.iter().enumerate() {
        if canonical[index] != index {
            continue;
        }
        let reader = state.searcher.page_reader.clone();
        let semaphore = semaphore.clone();
        let formats = formats.clone();
        let language = language.clone();
        let conditional = conditional.clone();
        let url = url.trim().to_string();
        pending.push(async move {
            // The URL check the GET applies runs here too: an invalid entry
            // is a caller error (`validation`), never a fetch — and so the
            // semaphore is not spent on it either.
            if let Err(message) = scrape_url(&Some(url.clone())) {
                return (
                    index,
                    ScrapeResult::failed(&url, message.to_string(), Instant::now()),
                );
            }
            // The permit lives inside the held `Result` until the scrape is
            // done; a closed semaphore cannot happen and would only mean the
            // bound is not enforced, never a panic.
            let permit = semaphore.acquire_owned().await;
            let result = scrape_one(
                &reader,
                &url,
                &formats,
                max_chars,
                include_fingerprint,
                &language,
                &conditional,
            )
            .await;
            drop(permit);
            (index, result)
        });
    }
    let mut slots: Vec<Option<ScrapeResult>> = vec![None; request.urls.len()];
    let collect = async {
        while let Some((index, result)) = pending.next().await {
            slots[index] = Some(result);
        }
    };
    let _ = tokio::time::timeout(BATCH_DEADLINE, collect).await;
    // A deadline expiry drops the futures still waiting in `pending`; their
    // slots stay None and are reported as errors below. Repeated URLs take
    // the result their first occurrence fetched.
    drop(pending);
    let results = request
        .urls
        .iter()
        .enumerate()
        .map(|(index, url)| match slots[canonical[index]].clone() {
            Some(result) => result,
            None => ScrapeResult::failed(
                // Report the URL as it was fetched — trimmed — and no
                // elapsed time: a slot the deadline dropped never ran.
                url.trim(),
                format!(
                    "the batch did not finish within {}s",
                    BATCH_DEADLINE.as_secs()
                ),
                Instant::now(),
            ),
        })
        .collect();
    Json(BatchReport {
        results,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_default_to_markdown_and_reject_unknown_names() {
        assert_eq!(formats("".split(',')).unwrap(), [Format::Markdown]);
        assert_eq!(
            formats("markdown,links,records,raw".split(',')).unwrap(),
            [
                Format::Markdown,
                Format::Links,
                Format::Records,
                Format::Raw
            ]
        );
        // Whitespace and repeats collapse to one entry.
        assert_eq!(
            formats(" links , links ".split(',')).unwrap(),
            [Format::Links]
        );
        let message = formats("markdown,wat".split(',')).unwrap_err();
        assert!(message.contains("\"wat\""), "{message}");
    }

    #[test]
    fn include_fingerprint_is_a_flag() {
        assert!(!flag_enabled(&None));
        assert!(flag_enabled(&Some(String::new())));
        assert!(flag_enabled(&Some("1".into())));
        assert!(flag_enabled(&Some("true".into())));
        for off in ["0", "false", "no", "off", " FALSE "] {
            assert!(!flag_enabled(&Some(off.into())), "{off}");
        }
    }

    #[test]
    fn the_url_must_be_absolute_http() {
        for bad in [
            None,
            Some(String::new()),
            Some("   ".to_string()),
            Some("ftp://example.com/x".to_string()),
            Some("not a url".to_string()),
            Some("/relative/path".to_string()),
        ] {
            let Err(message) = scrape_url(&bad) else {
                panic!("{bad:?} must be rejected");
            };
            assert!(message.contains("http(s)"), "{bad:?}");
        }
        assert_eq!(
            scrape_url(&Some("  https://example.com/a  ".to_string())).ok(),
            Some("https://example.com/a".to_string())
        );
    }

    #[test]
    fn a_result_carries_only_the_requested_formats() {
        let result = ScrapeResult {
            url: "https://example.com/".into(),
            status: "ok",
            error: None,
            error_kind: None,
            retry_after_secs: None,
            elapsed_ms: 3,
            truncated: false,
            title: Some("Example".into()),
            description: None,
            canonical: None,
            image: None,
            language: None,
            media_type: None,
            last_modified: None,
            etag: None,
            digest: None,
            author: None,
            published: None,
            modified: None,
            feeds: None,
            robots: None,
            alternates: None,
            next: None,
            prev: None,
            redirects: 0,
            markdown: Some("readable text".into()),
            links: None,
            records: None,
            raw: None,
            fingerprint: Some("0123456789abcdef".into()),
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["markdown"], "readable text");
        assert_eq!(value["fingerprint"], "0123456789abcdef");
        for absent in ["links", "records", "raw", "error"] {
            assert!(value.get(absent).is_none(), "{absent} must be skipped");
        }
    }
}
