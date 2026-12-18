//! Pure helpers of the crawler: URL normalisation, indexing directives and
//! canonical links. They live in the library so they can be unit tested; the
//! network and threading live in `rustxng-index`.

use scraper::{Html, Selector};
use url::Url;

/// The product token the crawler announces and robots.txt groups are matched
/// against.
pub const PRODUCT: &str = "rustxng-index";

/// The token the page-reading endpoints (`/scrape`, `/crawl`, …) announce in
/// their User-Agent and robots.txt groups — the shared reader's token, not
/// the bulk crawler's. Agent-scoped `X-Robots-Tag` and `meta[name=…]` rules
/// match on it.
pub const WEB_AGENT: &str = "rustxng";

/// The User-Agent of every crawler request: a stable, identifiable name with a
/// place to read about the bot, never a browser look-alike.
pub fn user_agent(contact: &str) -> String {
    let base = format!(
        "{PRODUCT}/{} (+https://github.com/RustXNG/RustXNG",
        env!("CARGO_PKG_VERSION")
    );
    let contact = contact.trim();
    if contact.is_empty() {
        format!("{base})")
    } else {
        format!("{base}; {contact})")
    }
}

/// Query parameters that only track visitors and never change the page.
fn is_tracking_param(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("utm_")
        || matches!(
            name.as_str(),
            "fbclid" | "gclid" | "msclkid" | "mc_cid" | "mc_eid" | "yclid" | "ref_src" | "igshid"
        )
}

/// Normalise a URL so the same page is not crawled or indexed twice: no
/// fragment, no tracking parameters, no default port, and a stable query.
pub fn normalize_url(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str()?;
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if url.query().is_some() {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| !is_tracking_param(name))
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            pairs.extend_pairs(kept.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        }
    }
    Some(url.to_string())
}

/// What a page and its headers allow the crawler to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Directives {
    pub noindex: bool,
    pub nofollow: bool,
}

impl Directives {
    /// A compact `"noindex,nofollow"`-style label for API answers; `None`
    /// when the page restricts nothing — the usual case stays absent.
    pub fn label(self) -> Option<String> {
        let mut tokens = Vec::with_capacity(2);
        if self.noindex {
            tokens.push("noindex");
        }
        if self.nofollow {
            tokens.push("nofollow");
        }
        (!tokens.is_empty()).then(|| tokens.join(","))
    }

    /// Merge another source's rules: a page that says noindex in either
    /// meta or the header restricts indexing.
    pub fn merge(&mut self, other: Directives) {
        self.noindex |= other.noindex;
        self.nofollow |= other.nofollow;
    }

    fn absorb(&mut self, text: &str) {
        let lowered = text.to_ascii_lowercase();
        for token in lowered
            .split(|c: char| c == ',' || c == ';' || c.is_ascii_whitespace())
            .map(str::trim)
        {
            match token {
                "noindex" => self.noindex = true,
                "nofollow" => self.nofollow = true,
                "none" => {
                    self.noindex = true;
                    self.nofollow = true;
                }
                _ => {}
            }
        }
    }
}

/// `sha256:<hex>` over a body the pipeline consumed — the decoded markup
/// string or the raw PDF bytes. Unlike `fingerprint` (which hashes only
/// the readable text), this detects *any* change in what was served,
/// including chrome and metadata an extractor drops.
pub fn body_digest(bytes: &[u8]) -> String {
    use sha2::Digest;
    let hash: String = sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hash}")
}

/// A machine-readable class for the fetch pipeline's error strings — all
/// produced here, so callers get a `kind` to branch on without parsing the
/// human-readable message themselves.
pub fn error_kind(message: &str) -> &'static str {
    // Match only the phrases this pipeline writes itself — a wrapped
    // transport error can quote the request URL, and a path segment like
    // `robots.txt` or `redirect` must not be read as a block or a hop.
    if message.contains("robots.txt asks") {
        "robots"
    } else if message.contains("non-public address") || message.contains("only public") {
        "ssrf"
    } else if message.contains("took too long")
        || message.contains("timed out")
        || message.contains("did not finish")
    {
        "timeout"
    } else if message.starts_with("the page answered") {
        "upstream"
    } else if message.starts_with("redirect")
        || message.contains("too many redirects")
        || message.contains("the redirect left")
    {
        "redirect"
    } else if message.contains("url is required and must be an absolute") {
        "validation"
    } else if message.contains("could not be read") || message.contains("body limit") {
        "body"
    } else {
        "fetch"
    }
}

/// Seconds a `Retry-After` hint embedded in a fetch error asks callers to
/// wait — only the numeric form is machine-readable; an HTTP-date stays
/// in the message text.
pub fn retry_after_secs(message: &str) -> Option<u64> {
    let digits: String = message
        .split("retry after ")
        .nth(1)?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// Directives from an `X-Robots-Tag` header value. A value may start with a
/// user agent token (`rustxng-index: noindex`); only tokens for `agent` (or
/// `*`) apply — rules addressed to other bots are ignored.
pub fn header_directives(value: &str, our_agent: &str) -> Directives {
    let mut directives = Directives::default();
    let mut applies = true;
    for part in value.split([',', ';']) {
        let part = part.trim();
        match part.split_once(':') {
            Some((agent, rest)) if !agent.is_empty() && !agent.contains(char::is_whitespace) => {
                let agent = agent.trim().to_ascii_lowercase();
                if matches!(
                    agent.as_str(),
                    "max-snippet" | "max-image-preview" | "max-video-preview" | "unavailable_after"
                ) {
                    continue;
                }
                if rest.trim().is_empty() {
                    // `noindex:` — a directive carrying a stray colon, not
                    // a bot scope; absorb the left side so the malformed
                    // token neither drops the rule nor silences later ones.
                    if applies {
                        directives.absorb(&agent);
                    }
                    continue;
                }
                applies = agent == our_agent || agent == "*";
                if applies {
                    directives.absorb(rest);
                }
            }
            _ if applies => directives.absorb(part),
            _ => {}
        }
    }
    directives
}

/// Directives from `<meta name="robots">` / `<meta name="<our_agent>">`.
pub fn meta_directives(html: &Html, our_agent: &str) -> Directives {
    let mut directives = Directives::default();
    let Ok(selector) = Selector::parse("meta[name][content]") else {
        return directives;
    };
    for element in html.select(&selector) {
        let name = element
            .value()
            .attr("name")
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "robots" || name == our_agent {
            directives.absorb(element.value().attr("content").unwrap_or(""));
        }
    }
    directives
}

/// The same-origin `<link rel="canonical">` target, if the page names one.
///
/// A canonical on another origin is ignored: trusting it would let any page
/// redirect our index entry to a domain it does not control.
pub fn canonical_url(html: &Html, base: &Url) -> Option<String> {
    let selector = Selector::parse("link[rel][href]").ok()?;
    for element in html.select(&selector) {
        let rel = element.value().attr("rel").unwrap_or("");
        if !rel
            .split_whitespace()
            .any(|token| token.eq_ignore_ascii_case("canonical"))
        {
            continue;
        }
        let resolved = base.join(element.value().attr("href")?).ok()?;
        if resolved.origin() != base.origin() {
            return None;
        }
        return normalize_url(resolved.as_str());
    }
    None
}

/// One entry of a sitemap or sitemap index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitemapUrl {
    /// The declared address.
    pub url: String,
    /// `<lastmod>` of the same `<url>`/`<sitemap>` block, when declared.
    pub lastmod: Option<String>,
}

/// Parse URL locations from a sitemap or sitemap index.
///
/// `<loc>` and `<lastmod>` are paired by their enclosing block so an entry's
/// declared freshness cannot slide onto a neighbouring URL. A block without a
/// `<loc>`, a `<loc>` that fails to normalise, and stray tags outside a block
/// are skipped; the first entry past `limit` ends the document.
pub fn sitemap_locations(xml: &[u8], limit: usize) -> Result<(bool, Vec<SitemapUrl>), String> {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    let mut reader = Reader::from_reader(xml);
    let mut index = None;
    let mut urls = Vec::new();
    // The block being read: `<url>` inside a urlset, `<sitemap>` inside an
    // index. Holds the loc and lastmod seen so far in it, and the depth the
    // block opened at so nested `<x:loc>` (image/news entries) stay out.
    let mut block: Option<(Option<String>, Option<String>)> = None;
    let mut block_depth = 0usize;
    let mut depth = 0usize;
    loop {
        match reader.read_event().map_err(|error| error.to_string())? {
            Event::Start(element) => {
                depth += 1;
                if index.is_none() {
                    index = match element.local_name().as_ref() {
                        "urlset" => Some(false),
                        "sitemapindex" => Some(true),
                        _ => return Err("not a sitemap document".into()),
                    };
                    continue;
                }
                match element.local_name().as_ref() {
                    "url" if index == Some(false) => {
                        block = Some((None, None));
                        block_depth = depth;
                    }
                    "sitemap" if index == Some(true) => {
                        block = Some((None, None));
                        block_depth = depth;
                    }
                    "loc" | "lastmod" if block.is_some() && depth == block_depth + 1 => {
                        // `read_text` consumes the matching end tag, so the
                        // depth this Start added is balanced here, not by an
                        // End event the loop would never see.
                        let text = reader
                            .read_text(element.name())
                            .map_err(|error| error.to_string())?;
                        depth = depth.saturating_sub(1);
                        let text = quick_xml::escape::unescape(&text)
                            .map_err(|error| error.to_string())?;
                        if text.len() > 8192 {
                            continue;
                        }
                        let Some((loc, lastmod)) = block.as_mut() else {
                            continue;
                        };
                        if element.local_name().as_ref() == "loc" {
                            if let Some(url) = normalize_url(&text) {
                                *loc = Some(url);
                            }
                        } else {
                            *lastmod = Some(text.trim().to_string());
                        }
                    }
                    _ => {}
                }
            }
            Event::End(element) => {
                let name = element.local_name();
                let closes = (index == Some(false) && name.as_ref() == "url")
                    || (index == Some(true) && name.as_ref() == "sitemap");
                if closes {
                    if let Some((Some(url), lastmod)) = block.take() {
                        if urls.len() >= limit {
                            break;
                        }
                        urls.push(SitemapUrl { url, lastmod });
                    } else {
                        block = None;
                    }
                }
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    index
        .map(|index| (index, urls))
        .ok_or_else(|| "empty sitemap document".into())
}

/// Two URLs share an origin when scheme, host and port all match. A prefix
/// match would let lookalike hosts through (`example.com.evil.test`), so the
/// parsed origins are compared instead.
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin()
}

/// Most links one page may hand a caller or a crawl frontier. A 4 MiB body
/// can hold hundreds of thousands of anchors; the bound keeps responses and
/// work queues proportional to the page count, not to a hostile page's
/// markup.
pub const MAX_PAGE_LINKS: usize = 2_000;

/// The same-origin links a page offers, normalised and deduplicated.
///
/// Hrefs resolve against the page's own URL so relative links work, the
/// results pass through [`normalize_url`] so fragments and tracking
/// parameters cannot produce duplicates, and only the page's origin is
/// kept — a crawl must not wander onto another site through one `<a>` tag.
pub fn page_links(document: &Html, base: &Url) -> Vec<String> {
    page_links_limited(document, base, usize::MAX)
}

/// [`page_links`], returning after at most `limit` unique links so a
/// link-farm page cannot inflate the allocation far past what the caller
/// keeps.
pub fn page_links_limited(document: &Html, base: &Url, limit: usize) -> Vec<String> {
    let Ok(selector) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut links = Vec::new();
    for element in document.select(&selector) {
        let Some(href) = element.value().attr("href") else {
            continue;
        };
        let Ok(resolved) = base.join(href) else {
            continue;
        };
        let Some(normalised) = normalize_url(resolved.as_str()) else {
            continue;
        };
        let Ok(candidate) = Url::parse(&normalised) else {
            continue;
        };
        if !same_origin(base, &candidate) {
            continue;
        }
        if seen.insert(normalised.clone()) {
            links.push(normalised);
            if links.len() >= limit {
                break;
            }
        }
    }
    links
}

/// The same-origin links a crawler may follow: [`page_links`] minus the
/// anchors whose `rel` forbids it.
///
/// `page_links` answers "where does this page point"; the `/crawl` frontier
/// additionally asks "where may it lead us". A `rel="ugc"` or
/// `rel="sponsored"` link is worth listing for the caller but must not
/// expand the crawl — the site marked exactly those targets as untrusted
/// or paid for.
pub fn crawlable_links(document: &Html, base: &Url) -> Vec<String> {
    crawlable_links_limited(document, base, usize::MAX)
}

/// [`crawlable_links`], bounded like [`page_links_limited`].
pub fn crawlable_links_limited(document: &Html, base: &Url, limit: usize) -> Vec<String> {
    let Ok(selector) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut links = Vec::new();
    for element in document.select(&selector) {
        if element
            .value()
            .attr("rel")
            .is_some_and(rel_forbids_following)
        {
            continue;
        }
        let Some(href) = element.value().attr("href") else {
            continue;
        };
        let Ok(resolved) = base.join(href) else {
            continue;
        };
        let Some(normalised) = normalize_url(resolved.as_str()) else {
            continue;
        };
        let Ok(candidate) = Url::parse(&normalised) else {
            continue;
        };
        if !same_origin(base, &candidate) {
            continue;
        }
        if seen.insert(normalised.clone()) {
            links.push(normalised);
            if links.len() >= limit {
                break;
            }
        }
    }
    links
}

/// Whether a link carries `rel="nofollow"` (or `ugc` / `sponsored`).
pub fn rel_forbids_following(rel: &str) -> bool {
    rel.split_whitespace().any(|token| {
        token.eq_ignore_ascii_case("nofollow")
            || token.eq_ignore_ascii_case("ugc")
            || token.eq_ignore_ascii_case("sponsored")
    })
}

/// A short, stable fingerprint of readable text, used to drop the same
/// content crawled under two URLs.
pub fn content_fingerprint(text: &str) -> u64 {
    // FNV-1a over the whitespace-normalised, lower-cased text.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for word in text.split_whitespace() {
        for byte in word.to_lowercase().bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0x20;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// A snippet for result lists: the first sentences of the readable text.
pub fn snippet(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(max_chars).collect();
    // Prefer ending at a sentence or word boundary.
    let end = cut
        .rfind(['。', '.', '!', '?'])
        .filter(|position| *position > max_chars / 2)
        .map(|position| position + cut[position..].chars().next().map_or(1, char::len_utf8))
        .or_else(|| cut.rfind(' '))
        .unwrap_or(cut.len());
    format!("{}…", cut[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agent_names_the_bot_and_never_pretends_to_be_a_browser() {
        let agent = user_agent("ops@example.org");
        assert!(agent.starts_with("rustxng-index/"));
        assert!(agent.contains("ops@example.org"));
        assert!(!agent.contains("Mozilla"));
        assert!(user_agent("").ends_with("RustXNG)"));
    }

    #[test]
    fn normalisation_drops_fragments_tracking_and_credentials() {
        assert_eq!(
            normalize_url("HTTPS://User:pw@Example.COM:443/a/b?utm_source=x&id=7&fbclid=z#top"),
            Some("https://example.com/a/b?id=7".to_string())
        );
        assert_eq!(
            normalize_url("https://example.com/p?utm_campaign=1"),
            Some("https://example.com/p".to_string())
        );
        assert_eq!(normalize_url("mailto:a@b.c"), None);
        assert_eq!(normalize_url("javascript:alert(1)"), None);
    }

    #[test]
    fn header_directives_honour_agent_prefixes() {
        assert!(header_directives("noindex, nofollow", PRODUCT).noindex);
        assert!(header_directives("none", PRODUCT).nofollow);
        assert!(header_directives("rustxng-index: noindex", PRODUCT).noindex);
        assert!(!header_directives("googlebot: noindex", PRODUCT).noindex);
        assert!(!header_directives("all", PRODUCT).noindex);
        assert!(header_directives("googlebot: nofollow, rustxng-index: noindex", PRODUCT).noindex);
        assert!(
            !header_directives("rustxng-index: noindex, googlebot: nofollow", PRODUCT).nofollow
        );
        assert!(header_directives("max-snippet: 50, noindex", PRODUCT).noindex);
        // A stray colon after a directive is a typo, not a bot scope: it
        // must still apply and must not silence the rules that follow it.
        assert!(header_directives("noindex:, nofollow", PRODUCT).nofollow);
        assert!(header_directives("noindex:", PRODUCT).noindex);
        // Tabs and semicolons separate directives too.
        assert!(header_directives("noindex\tnofollow", PRODUCT).nofollow);
    }

    #[test]
    fn error_kind_ignores_lookalike_text_inside_a_wrapped_url() {
        // A transport error quotes the request URL — path segments like
        // `robots.txt` or `redirect` must not be read as our own phrases.
        assert_eq!(
            error_kind(
                "the page could not be fetched: error sending request for url (https://a/robots.txt)"
            ),
            "fetch"
        );
        assert_eq!(
            error_kind(
                "the page could not be fetched: error sending request for url (https://a/go/redirect)"
            ),
            "fetch"
        );
        assert_eq!(
            error_kind("the site's robots.txt asks automated tools not to read this page"),
            "robots"
        );
        assert_eq!(error_kind("redirect left the crawl's origin"), "redirect");
        // Both timeouts land on the same kind — whichever one fires first.
        assert_eq!(error_kind("the page took too long to load"), "timeout");
        assert_eq!(
            error_kind("the page could not be fetched: operation timed out"),
            "timeout"
        );
        assert_eq!(error_kind("the batch did not finish within 60s"), "timeout");
    }

    #[test]
    fn meta_directives_are_read_from_robots_meta() {
        let html = Html::parse_document(
            r#"<head><meta name="robots" content="noindex,follow"></head><body>x</body>"#,
        );
        assert_eq!(
            meta_directives(&html, PRODUCT),
            Directives {
                noindex: true,
                nofollow: false
            }
        );
        let other = Html::parse_document(r#"<meta name="googlebot" content="noindex">"#);
        assert!(!meta_directives(&other, PRODUCT).noindex);
    }

    #[test]
    fn canonical_is_followed_only_within_the_same_host() {
        let base = Url::parse("https://example.com/a?page=2").unwrap();
        let same = Html::parse_document(r#"<link rel="canonical" href="/a">"#);
        assert_eq!(
            canonical_url(&same, &base),
            Some("https://example.com/a".to_string())
        );
        let foreign = Html::parse_document(r#"<link rel="canonical" href="https://evil.test/a">"#);
        assert_eq!(canonical_url(&foreign, &base), None);
        let port =
            Html::parse_document(r#"<link rel="canonical" href="https://example.com:8443/a">"#);
        assert_eq!(canonical_url(&port, &base), None);
    }

    #[test]
    fn sitemaps_support_namespaces_entities_and_bounded_locations() {
        let xml = br#"<sm:urlset xmlns:sm="http://www.sitemaps.org/schemas/sitemap/0.9">
            <sm:url><sm:loc>https://example.org/p?a=1&amp;b=2</sm:loc></sm:url>
            <sm:url><sm:loc>https://example.org/second</sm:loc></sm:url>
        </sm:urlset>"#;
        assert_eq!(
            sitemap_locations(xml, 1).unwrap(),
            (
                false,
                vec![SitemapUrl {
                    url: "https://example.org/p?a=1&b=2".into(),
                    lastmod: None,
                }]
            )
        );
        assert!(sitemap_locations(xml, 0).unwrap().1.is_empty());
        assert_eq!(sitemap_locations(xml, 10).unwrap().1.len(), 2);
        assert!(sitemap_locations(b"<html><loc>x</loc></html>", 10).is_err());
    }

    #[test]
    fn sitemaps_pair_lastmod_with_its_own_url_and_skip_nested_locs() {
        let xml = br#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"
            xmlns:image="http://www.google.com/schemas/sitemap-image/1.1">
            <url>
                <loc>https://example.org/first</loc>
                <lastmod>2024-05-01</lastmod>
                <image:image><image:loc>https://example.org/cover.png</image:loc></image:image>
            </url>
            <url><loc>https://example.org/second</loc></url>
            <url><lastmod>2024-06-01</lastmod></url>
        </urlset>"#;
        let (index, urls) = sitemap_locations(xml, 10).unwrap();
        assert!(!index);
        assert_eq!(
            urls,
            vec![
                SitemapUrl {
                    url: "https://example.org/first".into(),
                    lastmod: Some("2024-05-01".into()),
                },
                SitemapUrl {
                    url: "https://example.org/second".into(),
                    lastmod: None,
                },
            ]
        );
    }

    #[test]
    fn nofollow_family_of_rel_values() {
        assert!(rel_forbids_following("noopener nofollow"));
        assert!(rel_forbids_following("UGC"));
        assert!(!rel_forbids_following("noopener"));
    }

    #[test]
    fn fingerprint_ignores_case_and_whitespace_only() {
        assert_eq!(
            content_fingerprint("Hello   World"),
            content_fingerprint("hello world")
        );
        assert_ne!(
            content_fingerprint("hello world"),
            content_fingerprint("hello there")
        );
    }

    #[test]
    fn page_links_resolve_normalise_and_stay_on_origin() {
        let base = Url::parse("https://example.com/dir/page").unwrap();
        let html = Html::parse_document(
            r#"<a href="other">rel</a>
               <a href="https://example.com/dir/other#frag">frag</a>
               <a href="https://example.com/dir/other?utm_source=x">tracked</a>
               <a href="https://example.com.evil.test/x">lookalike</a>
               <a href="https://other.test/x">foreign</a>
               <a href="mailto:a@example.com">mail</a>
               <a href="javascript:void(0)">js</a>
               <a>no href</a>"#,
        );
        assert_eq!(
            page_links(&html, &base),
            vec!["https://example.com/dir/other".to_string()]
        );
    }

    #[test]
    fn crawlable_links_drop_rel_forbidden_targets() {
        let base = Url::parse("https://example.com/").unwrap();
        let html = Html::parse_document(
            r#"<a href="/ok">ok</a>
               <a href="/comment" rel="ugc">ugc</a>
               <a href="/ad" rel="sponsored">ad</a>
               <a href="/untrusted" rel="noopener nofollow">nf</a>
               <a href="/also-ok" rel="noopener">ok2</a>
               <a href="https://other.test/x" rel="nofollow">foreign</a>"#,
        );
        assert_eq!(
            crawlable_links(&html, &base),
            vec![
                "https://example.com/ok".to_string(),
                "https://example.com/also-ok".to_string()
            ]
        );
        // The informational list still reports every same-origin link.
        assert_eq!(page_links(&html, &base).len(), 5);
    }

    #[test]
    fn page_links_treat_a_different_port_as_foreign() {
        let base = Url::parse("https://example.com/").unwrap();
        let html = Html::parse_document(r#"<a href="https://example.com:8443/x">port</a>"#);
        assert!(page_links(&html, &base).is_empty());
    }

    #[test]
    fn snippet_ends_on_a_boundary() {
        let text = "First sentence here. Second sentence that keeps going and going for a while.";
        let cut = snippet(text, 40);
        assert!(cut.ends_with('…'));
        assert!(cut.starts_with("First sentence here."));
        assert_eq!(snippet("short", 40), "short");
        let japanese = snippet(&"あいうえお。".repeat(30), 20);
        assert!(japanese.chars().count() <= 21);
    }
}
