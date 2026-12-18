//! Offline `/crawl` tests: a small linked site served from loopback, with
//! the page reader's hostname pinned to it so the checked fetch path
//! (SSRF rules, robots.txt, body cap) runs unmodified.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get as axum_get;
use http_body_util::BodyExt;
use tower::ServiceExt;

use rustxng::aggregator::Searcher;
use rustxng::fetch::PageReader;
use rustxng::settings::Settings;
use rustxng::web::{AppState, router};

/// `(path, head, body)` of the fixture site. Link targets exercise the
/// frontier rules: deduplication, a foreign origin, a `rel`-forbidden link,
/// a robots-disallowed path and a `meta[nofollow]` page.
const PAGES: &[(&str, &str, &str)] = &[
    (
        "/",
        "",
        r#"<p>Seed page.</p>
           <a href="/a">a</a>
           <a href="/a#frag">a frag</a>
           <a href="/a?utm_source=x">a tracked</a>
           <a href="/b">b</a>
           <a href="/docs/x">docs</a>
           <a href="/private/zone">private</a>
           <a href="/ugc-target" rel="ugc nofollow">ugc</a>
           <a href="/nofollow-door">door</a>
           <a href="https://other.example/x">foreign</a>
           <a href="/">self</a>"#,
    ),
    (
        "/a",
        r#"<meta name="author" content="Ada">
           <meta name="robots" content="noindex">
           <meta property="article:published_time" content="2024-03-14">
           <meta property="article:modified_time" content="2024-06-01">
           <script type="application/ld+json">{"@type":"Article","name":"Alpha"}</script>"#,
        r#"<p>Alpha page.</p>
           <a href="/deep">deep</a>
           <a href="/b">b again</a>
           <a href="/">home</a>"#,
    ),
    ("/b", "", "<p>Beta page.</p>"),
    ("/deep", "", "<p>Deep page.</p>"),
    ("/docs/x", "", "<p>Docs page.</p>"),
    ("/private/zone", "", "<p>Private page.</p>"),
    ("/ugc-target", "", "<p>Ugc page.</p>"),
    (
        "/nofollow-door",
        r#"<meta name="robots" content="nofollow">"#,
        r#"<p>Door page.</p><a href="/hidden">hidden</a>"#,
    ),
    ("/hidden", "", "<p>Hidden page.</p>"),
    (
        "/files",
        "",
        r#"<p>Files page.</p>
           <a href="/doc.pdf">doc</a>
           <a href="/corrupt.pdf">corrupt</a>
           <a href="/paper">paper redirect</a>"#,
    ),
    // Declared in the sitemap but linked from nowhere — a pure link walk
    // cannot reach it.
    ("/orphan", "", "<p>Orphan page.</p>"),
    // A thin redirector: nothing links here either, its frontier is the
    // refresh target alone.
    (
        "/refresher",
        r#"<meta http-equiv="refresh" content="0;url=/refreshed">"#,
        "<p>stub</p>",
    ),
    ("/refreshed", "", "<p>Landed page.</p>"),
    // A page one hop past a throttled sibling: after /slow answers 429 the
    // crawl must pace itself before fetching deeper candidates.
    (
        "/gate",
        "",
        r#"<p>Gate.</p><a href="/slow">slow</a><a href="/b2">b2</a>"#,
    ),
    ("/b2", "", r#"<p>B2.</p><a href="/c2">c2</a>"#),
    ("/c2", "", "<p>C2.</p>"),
];

/// Serve the fixture site and return the `/crawl` app plus the base URL the
/// seed is addressed with (`http://example.com:<port>`).
async fn fixture() -> (Router, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    let origin = format!("http://example.com:{}", address.port());
    let robots = format!("User-agent: *\nDisallow: /private/\nSitemap: {origin}/sitemap.xml\n");
    let sitemap = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n\
         <url><loc>{origin}/orphan</loc><lastmod>2024-05-01</lastmod></url>\n\
         </urlset>"
    );
    let mut upstream = Router::new()
        .route(
            "/robots.txt",
            axum_get(move || {
                let robots = robots.clone();
                async move { ([(header::CONTENT_TYPE, "text/plain")], robots) }
            }),
        )
        .route(
            "/sitemap.xml",
            axum_get(move || {
                let sitemap = sitemap.clone();
                async move { ([(header::CONTENT_TYPE, "application/xml")], sitemap) }
            }),
        );
    for &(path, head, body) in PAGES {
        let page = format!("<html><head>{head}</head><body>{body}</body></html>");
        upstream = upstream.route(
            path,
            axum_get(move || {
                let page = page.clone();
                async move { ([(header::CONTENT_TYPE, "text/html")], page) }
            }),
        );
    }
    upstream = upstream.route(
        "/doc.pdf",
        axum_get(|| async {
            (
                [(header::CONTENT_TYPE, "application/pdf")],
                include_bytes!("fixtures/japanese.pdf").as_slice(),
            )
        }),
    );
    // A body that passes the %PDF- sniff but that pdftotext cannot read,
    // and a same-origin redirect that lands on the readable document.
    upstream = upstream.route(
        "/corrupt.pdf",
        axum_get(|| async {
            (
                [(header::CONTENT_TYPE, "application/pdf")],
                "%PDF-1.4\n%%corrupt\n".as_bytes(),
            )
        }),
    );
    upstream = upstream.route(
        "/paper",
        axum_get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/doc.pdf")]) }),
    );
    // Always throttled: the fetch's own politeness retry waits out the
    // hint once, then the page lands as a 429 error.
    upstream = upstream.route(
        "/slow",
        axum_get(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "2")],
                "slow down",
            )
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let mut settings = Settings::defaults();
    // No engines or indexes: /crawl only needs the page reader.
    settings.engines = Vec::new();
    settings.search.wikipedia_index_path = String::new();
    settings.search.local_index_path = String::new();
    settings.server.secret_key = "test".to_string();
    let mut searcher = Searcher::new(settings).expect("searcher");
    searcher.page_reader = PageReader::new(
        &searcher.settings.outgoing,
        &[("example.com".into(), address)],
    )
    .expect("page reader");
    let base = format!("http://example.com:{}", address.port());
    (router(AppState::new(searcher)), base)
}

/// `/crawl?url=<seed>` plus an already-encoded extra query string.
fn crawl_uri(seed: &str, extra: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("url", seed);
    format!("/crawl?{}{}", serializer.finish(), extra)
}

async fn get(app: &Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "{uri}: {status} was not JSON ({error}): {}",
            String::from_utf8_lossy(&bytes)
        );
    });
    (status, json)
}

/// The `url` fields of `report.pages`, in order.
fn page_urls(json: &serde_json::Value) -> Vec<String> {
    json["pages"]
        .as_array()
        .expect("pages array")
        .iter()
        .map(|page| page["url"].as_str().expect("page url").to_string())
        .collect()
}

/// Find one page entry by the path its URL ends with.
fn page_at<'a>(json: &'a serde_json::Value, suffix: &str) -> &'a serde_json::Value {
    json["pages"]
        .as_array()
        .expect("pages array")
        .iter()
        .find(|page| {
            page["url"]
                .as_str()
                .is_some_and(|url| url.ends_with(suffix))
        })
        .unwrap_or_else(|| panic!("no page ending in {suffix}: {json}"))
}

#[tokio::test]
async fn a_pdf_leaf_returns_extracted_text_and_no_links() {
    let (app, base) = fixture().await;
    let (status, json) = get(
        &app,
        &crawl_uri(&format!("{base}/doc.pdf"), "&include_links=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let page = page_at(&json, "/doc.pdf");
    assert_eq!(page["status"], "ok", "{json}");
    assert_eq!(page["media_type"], "pdf", "{json}");
    assert!(!page["markdown"].as_str().unwrap().is_empty(), "{json}");
    // Markup-only fields stay absent on a PDF — not present-but-empty.
    assert!(page.get("links").is_none(), "{json}");
    assert_eq!(page["fingerprint"].as_str().unwrap().len(), 16);
    assert_eq!(json["errors"], serde_json::json!([]), "{json}");
}

#[tokio::test]
async fn a_corrupt_pdf_is_an_error_entry_and_the_crawl_continues() {
    let (app, base) = fixture().await;
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/files"), "&depth=1")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let corrupt = page_at(&json, "/corrupt.pdf");
    assert_eq!(corrupt["status"], "error", "{json}");
    assert!(!corrupt["error"].as_str().unwrap().is_empty(), "{json}");
    // The good document on the same level is still read, and the
    // /paper redirect converging on it is listed only once.
    assert_eq!(page_at(&json, "/doc.pdf")["status"], "ok", "{json}");
    assert_eq!(
        page_urls(&json)
            .iter()
            .filter(|url| url.ends_with("/doc.pdf"))
            .count(),
        1,
        "{json}"
    );
    assert!(
        json["errors"].as_str().is_none() || json["errors"].as_array().unwrap().is_empty(),
        "{json}"
    );
}

#[tokio::test]
async fn a_pdf_leaf_is_truncated_by_max_chars() {
    let (app, base) = fixture().await;
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/doc.pdf"), "&max_chars=5")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let page = page_at(&json, "/doc.pdf");
    assert_eq!(page["truncated"], true, "{json}");
    assert!(
        page["markdown"].as_str().unwrap().chars().count() <= 8,
        "{json}"
    );
    // The fingerprint still hashes the whole extracted text.
    assert_eq!(page["fingerprint"].as_str().unwrap().len(), 16, "{json}");
}

#[tokio::test]
async fn excluded_paths_keep_discovered_pdfs_out() {
    let (app, base) = fixture().await;
    let (status, json) = get(
        &app,
        &crawl_uri(
            &format!("{base}/files"),
            "&depth=1&exclude_paths=%5C.pdf%24",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    // The direct .pdf links are never fetched; the /paper redirect still
    // lands on an excluded path and is caught by the served-URL recheck.
    let urls = page_urls(&json);
    assert_eq!(urls.len(), 2, "{json}");
    assert!(urls.iter().all(|url| !url.ends_with(".pdf")), "{json}");
    let paper = page_at(&json, "/paper");
    assert_eq!(paper["status"], "error", "{json}");
    assert!(
        paper["error"].as_str().unwrap().contains("permitted paths"),
        "{json}"
    );
}

#[tokio::test]
async fn a_same_origin_redirect_to_a_pdf_keeps_the_final_url() {
    let (app, base) = fixture().await;
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/paper"), "")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let page = page_at(&json, "/doc.pdf");
    assert_eq!(page["status"], "ok", "{json}");
    assert_eq!(page["media_type"], "pdf", "{json}");
    // The requested URL is replaced by the served one, never duplicated.
    assert_eq!(page_urls(&json).len(), 1, "{json}");
}

#[tokio::test]
async fn include_sitemap_queues_pages_no_link_leads_to() {
    let (app, base) = fixture().await;
    let (status, json) = get(
        &app,
        &crawl_uri(&format!("{base}/"), "&depth=1&include_sitemap=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let orphan = page_at(&json, "/orphan");
    assert_eq!(orphan["status"], "ok", "{json}");
    assert_eq!(orphan["depth"], 1, "{json}");

    // Without the flag the same site leaves the orphan undiscovered.
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/"), "&depth=1")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(
        page_urls(&json).iter().all(|url| !url.ends_with("/orphan")),
        "{json}"
    );
}

#[tokio::test]
async fn depth_zero_skips_sitemap_seeding_entirely() {
    let (app, base) = fixture().await;
    // At depth 0 nothing is queued past the seed: sitemap candidates would
    // sit in the frontier unfetched, so the seeding pass is skipped —
    // including its extra seed-page read.
    let (status, json) = get(
        &app,
        &crawl_uri(&format!("{base}/"), "&depth=0&include_sitemap=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(page_urls(&json), [format!("{base}/")], "{json}");
    assert_eq!(json["truncated"], false, "{json}");
}

#[tokio::test]
async fn crawl_walks_breadth_first_deduplicates_and_reports_links() {
    let (app, base) = fixture().await;
    let (status, json) = get(&app, &crawl_uri(&base, "&depth=2&include_links=1")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["seed"], format!("{base}/"));
    assert_eq!(json["truncated"], false, "{json}");
    assert_eq!(json["errors"], serde_json::json!([]), "{json}");
    assert!(json["elapsed_ms"].is_u64());

    // BFS: the seed, then its links in document order, then /deep.
    assert_eq!(
        page_urls(&json),
        [
            format!("{base}/"),
            format!("{base}/a"),
            format!("{base}/b"),
            format!("{base}/docs/x"),
            format!("{base}/private/zone"),
            format!("{base}/nofollow-door"),
            format!("{base}/deep"),
        ]
    );
    let depths: Vec<u64> = json["pages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|page| page["depth"].as_u64().unwrap())
        .collect();
    assert_eq!(depths, [0, 1, 1, 1, 1, 1, 2]);

    // The seed's link list keeps every same-origin target, deduplicated —
    // including the rel-marked and self links the frontier skips.
    let links = page_at(&json, "/").pointer("/links").expect("seed links");
    let alpha = format!("{base}/a");
    assert_eq!(links.as_array().unwrap().len(), 7, "{links}");
    assert!(
        links
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link.as_str() == Some(alpha.as_str()))
    );

    // A robots-disallowed page is an error entry, not an abort.
    let private = page_at(&json, "/private/zone");
    assert_eq!(private["status"], "error");
    assert_eq!(private["error_kind"], "robots", "{private}");
    assert!(
        private["error"]
            .as_str()
            .is_some_and(|error| error.contains("robots.txt")),
        "{private}"
    );
    assert!(private["fingerprint"].is_null());
    assert!(private.get("markdown").is_none());

    // Fetched pages carry text, a fingerprint and declared metadata.
    let alpha = page_at(&json, "/a");
    assert_eq!(alpha["status"], "ok");
    assert_eq!(alpha["author"], "Ada", "{alpha}");
    assert_eq!(alpha["published"], "2024-03-14", "{alpha}");
    assert_eq!(alpha["modified"], "2024-06-01", "{alpha}");
    assert_eq!(alpha["robots"], "noindex", "{alpha}");
    assert!(
        alpha["markdown"]
            .as_str()
            .is_some_and(|text| text.contains("Alpha page")),
        "{alpha}"
    );
    // The fingerprint travels as 16 lowercase hex, the same form /scrape
    // returns, so pages can be compared across endpoints (and past the JS
    // safe-integer range a bare u64 would overflow).
    let fingerprint = alpha["fingerprint"].as_str().unwrap();
    assert_eq!(fingerprint.len(), 16);
    assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn depth_bounds_how_far_the_walk_goes() {
    let (app, base) = fixture().await;

    // Depth 0: the seed alone.
    let (status, json) = get(&app, &crawl_uri(&base, "&depth=0")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(page_urls(&json), [format!("{base}/")]);

    // Depth 1: the seed's links; /deep needs another hop.
    let (status, json) = get(&app, &crawl_uri(&base, "&depth=1")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let urls = page_urls(&json);
    assert_eq!(urls.len(), 6, "{urls:?}");
    assert!(!urls.iter().any(|url| url.ends_with("/deep")), "{urls:?}");

    // At any depth a rel-forbidden or meta-nofollow link never expands.
    let (status, json) = get(&app, &crawl_uri(&base, "&depth=3")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let urls = page_urls(&json);
    assert!(
        !urls.iter().any(|url| url.ends_with("/ugc-target")),
        "{urls:?}"
    );
    assert!(!urls.iter().any(|url| url.ends_with("/hidden")), "{urls:?}");
    assert!(urls.iter().any(|url| url.ends_with("/deep")), "{urls:?}");

    // A meta-nofollow page still reports the directive it asked for.
    let door = page_at(&json, "/nofollow-door");
    assert_eq!(door["robots"], "nofollow", "{door}");
}

#[tokio::test]
async fn a_meta_refresh_page_extends_the_frontier_to_its_target() {
    let (app, base) = fixture().await;
    // Seeded at the stub, the walk must still reach /refreshed — a refresh
    // page is not a dead end.
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/refresher"), "&depth=1")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let urls = page_urls(&json);
    assert!(
        urls.iter().any(|url| url.ends_with("/refreshed")),
        "{urls:?}"
    );
}

#[tokio::test]
async fn path_filters_gate_the_frontier_with_exclude_winning() {
    let (app, base) = fixture().await;

    // include_paths: only matching candidates enter the frontier; the seed
    // itself is always fetched.
    let (status, json) = get(
        &app,
        &crawl_uri(&base, "&depth=2&include_paths=%5E/a,%5E/b"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        page_urls(&json),
        [format!("{base}/"), format!("{base}/a"), format!("{base}/b")]
    );

    // exclude_paths drops a candidate outright.
    let (status, json) = get(
        &app,
        &crawl_uri(&base, "&depth=1&exclude_paths=%5E/private"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let urls = page_urls(&json);
    assert!(
        !urls.iter().any(|url| url.contains("/private/")),
        "{urls:?}"
    );

    // Exclude beats include for the same candidate.
    let (status, json) = get(
        &app,
        &crawl_uri(
            &base,
            "&depth=1&include_paths=%5E/docs&exclude_paths=%5E/docs",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let urls = page_urls(&json);
    assert!(!urls.iter().any(|url| url.contains("/docs/")), "{urls:?}");
}

#[tokio::test]
async fn the_limit_clamps_and_marks_truncation() {
    let (app, base) = fixture().await;

    // limit=2 stops after the seed and one level-1 page; the rest of the
    // frontier is real work left undone, so the report is truncated.
    let (status, json) = get(&app, &crawl_uri(&base, "&depth=2&limit=2")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(page_urls(&json), [format!("{base}/"), format!("{base}/a")]);
    assert_eq!(json["truncated"], true, "{json}");

    // limit=0 clamps to one page.
    let (status, json) = get(&app, &crawl_uri(&base, "&depth=2&limit=0")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["pages"].as_array().unwrap().len(), 1);

    // An oversized limit clamps to MAX_CRAWL_PAGES and fits the whole site.
    let (status, json) = get(&app, &crawl_uri(&base, "&depth=3&limit=999")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["pages"].as_array().unwrap().len(), 7, "{json}");
    assert_eq!(json["truncated"], false, "{json}");
}

#[tokio::test]
async fn bad_requests_are_400_and_an_unreadable_seed_is_502() {
    let (app, base) = fixture().await;

    for uri in [
        "/crawl".to_string(),
        "/crawl?url=".to_string(),
        crawl_uri("ftp://example.com/x", ""),
        crawl_uri("javascript:alert(1)", ""),
    ] {
        let (status, json) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {json}");
        assert!(json["error"].is_string(), "{uri}: {json}");
    }

    // An invalid pattern names the pattern in the 400.
    let (status, json) = get(&app, &crawl_uri(&base, "&exclude_paths=%5B")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    let message = json["error"].as_str().unwrap();
    assert!(message.contains("\"[\""), "{message}");

    // A seed that answers 404 makes the whole request a bad gateway, like /map.
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/missing"), "")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
    let message = json["error"].as_str().unwrap();
    assert!(message.contains("404"), "{message}");
}

#[tokio::test]
async fn a_throttled_site_slows_the_rest_of_the_crawl() {
    let (app, base) = fixture().await;
    // /gate links /slow (429 + Retry-After: 2) and /b2; /b2 links /c2.
    // The fetch's own retry already waits the hint once, so the level-1
    // pair takes ~2s; the crawl's adopted pacing then holds /c2 back by
    // another ~2s — a polite walk takes roughly double the impolite one.
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/gate"), "&depth=2")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let slow = page_at(&json, "/slow");
    assert_eq!(slow["status"], "error", "{json}");
    assert_eq!(slow["error_kind"], "upstream", "{json}");
    let deeper = page_at(&json, "/c2");
    assert_eq!(deeper["status"], "ok", "{json}");
    assert!(
        json["elapsed_ms"].as_u64().unwrap_or_default() >= 3000,
        "{json}"
    );
}

#[tokio::test]
async fn include_records_extracts_structured_data_per_page() {
    let (app, base) = fixture().await;
    // Without the flag the field is absent entirely.
    let (status, json) = get(&app, &crawl_uri(&format!("{base}/"), "&depth=1")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(page_at(&json, "/a").get("records").is_none(), "{json}");

    // With it, /a's JSON-LD article surfaces — capped per page.
    let (status, json) = get(
        &app,
        &crawl_uri(&format!("{base}/"), "&depth=1&include_records=1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let records = page_at(&json, "/a")["records"].as_array().unwrap();
    assert!(
        records.iter().any(|r| r["source"] == "jsonld"),
        "JSON-LD record expected on /a: {json}"
    );
}
