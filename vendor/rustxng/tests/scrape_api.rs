//! End-to-end tests of `/scrape`: a page fixture served on loopback and a
//! `PageReader` pinned to it, the recipe `tests/integration.rs` uses for
//! page reads. Nothing leaves the test process.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use http_body_util::BodyExt;
use tower::ServiceExt;

use rustxng::aggregator::Searcher;
use rustxng::fetch::PageReader;
use rustxng::settings::{EngineConfig, Settings};
use rustxng::web::{AppState, router};

/// A page carrying everything `/scrape` reads: prose in `<main>`, same- and
/// cross-origin links and one JSON-LD record.
const PAGE: &str = concat!(
    "<html><head><title>Fixture</title>",
    r#"<script type="application/ld+json">{"@type":"Article","name":"Fixture Article","author":{"name":"Ada"}}</script>"#,
    r#"<meta name="author" content="Ada Lovelace">"#,
    r#"<meta name="robots" content="noindex">"#,
    r#"<meta property="article:published_time" content="2024-03-14T09:26:53Z">"#,
    r#"<meta name="dateModified" content="2024-06-01">"#,
    r#"<link rel="alternate" type="application/rss+xml" href="/feed.xml">"#,
    r#"<link rel="alternate" type="text/css" href="/print.css">"#,
    r#"<link rel="alternate" hreflang="fr" href="/fr/page">"#,
    r#"<meta property="og:image" content="/img/lead.png">"#,
    r#"<link rel="alternate" hreflang="x-default" href="/page">"#,
    "</head><body>",
    r#"<nav><a href="/nav">Nav</a></nav>"#,
    "<main><p>The readable paragraph an agent wants.</p></main>",
    r#"<a href="/about">about</a>"#,
    r#"<a href="https://other.test/x">foreign</a>"#,
    r##"<a href="#frag">fragment</a>"##,
    "</body></html>"
);

/// Settings with a single engine pointing at the fixture (never searched:
/// the engine exists so `Searcher::new` sees a normal configuration).
fn settings_for(base_url: &str) -> Settings {
    let mut settings = Settings::defaults();
    settings.search.wikipedia_index_path = String::new();
    settings.search.local_index_path = String::new();
    let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
    engine.base_url = Some(base_url.to_string());
    engine.timeout = Some(1.0);
    settings.engines = vec![engine];
    settings.search.autocomplete = "none".to_string();
    settings.search.timeout_limit = 1.0;
    settings.server.secret_key = "test".to_string();
    settings
}

/// Start the page fixture and return the address `example.com` is pinned
/// to plus a counter of fetches the fixture served.
async fn start_fixture() -> (SocketAddr, Arc<AtomicUsize>) {
    let fetches = Arc::new(AtomicUsize::new(0));
    let counter = fetches.clone();
    let app = Router::new()
        .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
        .route(
            "/page",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async move { ([(header::CONTENT_TYPE, "text/html")], PAGE) }
            }),
        )
        .route(
            "/doc.pdf",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/pdf")],
                    include_bytes!("fixtures/japanese.pdf").as_slice(),
                )
            }),
        )
        .route(
            "/corrupt.pdf",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/pdf")],
                    "%PDF-1.4\n%%corrupt\n".as_bytes(),
                )
            }),
        )
        // A JavaScript-built page: only a configured page renderer turns
        // "Loading" into the real content.
        .route(
            "/spa",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html><body><main>Loading</main><script>\
                     document.querySelector('main').textContent = 'rendered content'\
                     </script></body></html>",
                )
            }),
        )
        // Conditional re-fetch: echoes validators, answers 304 when the
        // client's If-None-Match or If-Modified-Since still holds.
        .route(
            "/cond",
            get(|headers: axum::http::HeaderMap| async move {
                let mut validators = axum::http::HeaderMap::new();
                validators.insert(header::ETAG, "\"v1\"".parse().unwrap());
                validators.insert(
                    header::LAST_MODIFIED,
                    "Wed, 01 May 2024 00:00:00 GMT".parse().unwrap(),
                );
                let not_modified = headers
                    .get(header::IF_NONE_MATCH)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.trim() == "\"v1\"")
                    || headers
                        .get(header::IF_MODIFIED_SINCE)
                        .and_then(|value| value.to_str().ok())
                        .is_some_and(|value| !value.trim().is_empty());
                if not_modified {
                    (StatusCode::NOT_MODIFIED, validators, "".to_string())
                } else {
                    validators.insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
                    (
                        StatusCode::OK,
                        validators,
                        "<html><body><main><p>fresh body</p></main></body></html>".to_string(),
                    )
                }
            }),
        )
        // Rate-limited once: the first hit is a 429 asking politely, the
        // retry gets the real page — proving Retry-After is honoured.
        .route(
            "/flaky",
            get({
                let attempts = Arc::new(AtomicUsize::new(0));
                move || {
                    let attempts = attempts.clone();
                    async move {
                        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                            return (
                                StatusCode::TOO_MANY_REQUESTS,
                                [(header::RETRY_AFTER, "0")],
                                "slow down",
                            );
                        }
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/html")],
                            "<html><body><main><p>served after the wait</p></main></body></html>",
                        )
                    }
                }
            }),
        )
        // Answers in the language the request negotiated, so a test can
        // prove accept_language reaches the upstream fetch.
        .route(
            "/lang",
            get(|headers: axum::http::HeaderMap| async move {
                let negotiated = headers
                    .get(header::ACCEPT_LANGUAGE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .starts_with("ja");
                let body = if negotiated {
                    "<html><body><p>日本語の本文</p></body></html>"
                } else {
                    "<html><body><p>english body</p></body></html>"
                };
                ([(header::CONTENT_TYPE, "text/html")], body)
            }),
        )
        // A redirect whose target answers 304: validators must ride every
        // hop, so the conditional survives the jump.
        .route(
            "/to-cond",
            get(|| async move { (StatusCode::FOUND, [(header::LOCATION, "/cond")], "") }),
        )
        // A 304 with no validators at all: still "not_modified", never a
        // redirect-loop error.
        .route(
            "/bare-304",
            get(|| async move { (StatusCode::NOT_MODIFIED, "".to_string()) }),
        )
        // A Retry-After that is not a number cannot be honoured — the 429
        // surfaces as a page error instead of an open-ended wait.
        .route(
            "/flaky-bad",
            get(|| async move {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, "bogus")],
                    "slow down",
                )
            }),
        )
        // `/map` fixtures: a seed whose links carry tracking noise and an
        // off-origin refresh that must never leave the seed's origin.
        .route(
            "/map-seed",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    r#"<html><head>
                        <meta http-equiv="refresh" content="0;url=http://other.example/escape">
                    </head><body>
                        <a href="/linked?utm_source=x#frag">one</a>
                    </body></html>"#,
                )
            }),
        )
        .route(
            "/linked",
            get(|| async { ([(header::CONTENT_TYPE, "text/html")], "") }),
        )
        // A redirect to another directory: relative anchors belong to the
        // address that served the page, not the one that was requested.
        .route(
            "/old/",
            get(|| async move { (StatusCode::FOUND, [(header::LOCATION, "/new/")], "") }),
        )
        .route(
            "/new/",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    r#"<html><body><a href="page.html">rel</a></body></html>"#,
                )
            }),
        )
        // Always throttled with a numeric hint: the echo becomes the
        // machine-readable retry_after_secs on the error entry.
        .route(
            "/dead",
            get(|| async move {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, "2")],
                    "slow down",
                )
            }),
        )
        // Cross-origin redirect: the foreign handler answers 304 only when
        // the caller's validator actually leaked across origins.
        .route(
            "/cross",
            get(|headers: axum::http::HeaderMap| async move {
                let host = headers
                    .get(header::HOST)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .replace("example.com", "foreign.test");
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://{host}/foreign-cond"))],
                    "",
                )
            }),
        )
        .route(
            "/foreign-cond",
            get(|headers: axum::http::HeaderMap| async move {
                let leaked = headers.contains_key(header::IF_NONE_MATCH)
                    || headers.contains_key(header::IF_MODIFIED_SINCE);
                if leaked {
                    (StatusCode::NOT_MODIFIED, "".to_string())
                } else {
                    (
                        StatusCode::OK,
                        "<html><body><main><p>foreign body</p></main></body></html>".to_string(),
                    )
                }
            }),
        )
        // A soft redirect: the page's own meta refresh says the content
        // lives elsewhere — like a moved site still serving the stub.
        .route(
            "/moved",
            get(|| async move {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    concat!(
                        "<html><head>",
                        r#"<meta http-equiv="refresh" content="0;url=/real">"#,
                        "</head><body><main><p>the stub</p></main></body></html>"
                    ),
                )
            }),
        )
        .route(
            "/real",
            get(|| async move {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html><body><main><p>the real content</p></main></body></html>",
                )
            }),
        )
        // A delay-only refresh loops back to itself — never followed.
        .route(
            "/self-refresh",
            get(|| async move {
                (
                    [(header::CONTENT_TYPE, "text/html")],
                    concat!(
                        "<html><head>",
                        r#"<meta http-equiv="refresh" content="5">"#,
                        "</head><body><main><p>self</p></main></body></html>"
                    ),
                )
            }),
        )
        // RFC 8288 pagination: the neighbours live in a Link header.
        .route(
            "/paged",
            get(|| async move {
                let mut headers = axum::http::HeaderMap::new();
                headers.insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
                headers.insert(
                    header::LINK,
                    r#"</paged/2>; rel="next", </paged/0>; rel="prev""#.parse().unwrap(),
                );
                (
                    headers,
                    "<html><body><main><p>page one</p></main></body></html>",
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, fetches)
}

/// The application under test: `example.com` resolves to the fixture, so
/// `http://example.com:<port>/...` URLs pass the page reader's checks.
fn scrape_app(address: SocketAddr) -> Router {
    let mut searcher = Searcher::new(settings_for(&format!("http://{address}"))).expect("searcher");
    searcher.page_reader = PageReader::new(
        &searcher.settings.outgoing,
        &[("example.com".into(), address)],
    )
    .expect("page reader");
    router(AppState::new(searcher))
}

fn page_url(address: SocketAddr, path: &str) -> String {
    format!("http://example.com:{}{path}", address.port())
}

fn encoded(url: &str) -> String {
    url::form_urlencoded::byte_serialize(url.as_bytes()).collect()
}

async fn json_body(response: axum::response::Response) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

async fn get_uri(app: &Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    json_body(response).await
}

async fn post_json(
    app: &Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    json_body(response).await
}

#[tokio::test]
async fn scrape_returns_markdown_links_records_and_a_fingerprint() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let url = page_url(address, "/page");
    let (status, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&formats=markdown,links,records&include_fingerprint=1",
            encoded(&url)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "ok");
    assert_eq!(json["url"], url);
    assert_eq!(json["truncated"], serde_json::json!(false));
    assert!(json["elapsed_ms"].is_u64(), "{json}");

    let markdown = json["markdown"].as_str().unwrap();
    assert!(markdown.contains("readable paragraph"), "{markdown}");
    assert!(!markdown.contains("Nav"), "page chrome must be dropped");

    let links: Vec<&str> = json["links"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|link| link.as_str())
        .collect();
    assert!(
        links.contains(&page_url(address, "/about").as_str()),
        "{links:?}"
    );
    assert!(
        links.contains(&page_url(address, "/nav").as_str()),
        "{links:?}"
    );
    assert!(
        !links.iter().any(|link| link.contains("other.test")),
        "foreign links must be dropped: {links:?}"
    );

    let records = json["records"].as_array().unwrap();
    assert_eq!(records[0]["source"], "jsonld", "{records:?}");
    assert_eq!(records[0]["fields"]["name"], "Fixture Article");

    assert_eq!(json["author"], "Ada Lovelace", "{json}");
    assert_eq!(json["published"], "2024-03-14T09:26:53Z", "{json}");
    assert_eq!(json["modified"], "2024-06-01", "{json}");
    assert_eq!(json["robots"], "noindex", "{json}");
    assert_eq!(
        json["feeds"],
        serde_json::json!([page_url(address, "/feed.xml")]),
        "only feed-typed alternates, resolved against the served URL: {json}"
    );
    assert_eq!(
        json["alternates"],
        serde_json::json!({
            "fr": page_url(address, "/fr/page"),
            "x-default": page_url(address, "/page"),
        }),
        "hreflang variants, resolved against the served URL: {json}"
    );
    assert_eq!(
        json["image"],
        serde_json::json!(page_url(address, "/img/lead.png")),
        "og:image lead image, resolved against the served URL: {json}"
    );

    let fingerprint = json["fingerprint"].as_str().unwrap();
    assert_eq!(fingerprint.len(), 16, "{fingerprint}");
    assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));

    // `digest` is sha256 over the body as the pipeline consumed it — for
    // the UTF-8 fixture that is the served bytes themselves.
    use sha2::Digest;
    let expected: String = sha2::Sha256::digest(PAGE.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(json["digest"], format!("sha256:{expected}"), "{json}");
}

#[tokio::test]
async fn the_default_format_is_markdown_only() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let url = page_url(address, "/page");
    let (status, json) = get_uri(&app, &format!("/scrape?url={}", encoded(&url))).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(json["markdown"].as_str().unwrap().contains("readable"));
    for absent in ["links", "records", "raw", "fingerprint"] {
        assert!(json.get(absent).is_none(), "{absent} must be skipped");
    }
}

#[tokio::test]
async fn an_unknown_format_is_a_bad_request() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let url = page_url(address, "/page");
    let (status, json) = get_uri(
        &app,
        &format!("/scrape?url={}&formats=markdown,wat", encoded(&url)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert!(
        json["error"].as_str().unwrap().contains("\"wat\""),
        "{json}"
    );
}

#[tokio::test]
async fn a_missing_or_non_http_url_is_a_bad_request() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    for uri in [
        "/scrape",
        "/scrape?url=",
        "/scrape?url=ftp%3A%2F%2Fexample.com%2Fx",
        "/scrape?url=not%20a%20url",
    ] {
        let (status, json) = get_uri(&app, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {json}");
        assert!(json["error"].is_string(), "{uri}: {json}");
        // Every envelope carries the machine class, not just the message.
        assert_eq!(json["error_kind"], "validation", "{uri}: {json}");
    }
}

#[tokio::test]
async fn a_failed_fetch_is_a_bad_gateway() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    // No route serves /absent: the fixture answers 404 and the reader fails.
    let url = page_url(address, "/absent");
    let (status, json) = get_uri(&app, &format!("/scrape?url={}", encoded(&url))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
    assert!(json["error"].as_str().unwrap().contains("404"), "{json}");
}

#[tokio::test]
async fn max_chars_bounds_the_markdown_and_marks_truncated() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let url = page_url(address, "/page");
    let (status, json) = get_uri(&app, &format!("/scrape?url={}&max_chars=5", encoded(&url))).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["truncated"], serde_json::json!(true), "{json}");
    let markdown = json["markdown"].as_str().unwrap();
    assert!(markdown.ends_with('…'), "{markdown}");
    assert!(markdown.chars().count() <= 6, "{markdown}");
}

#[tokio::test]
async fn a_batch_reports_each_url_on_its_own() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let good = page_url(address, "/page");
    let bad = page_url(address, "/absent");
    let (status, json) = post_json(
        &app,
        "/scrape",
        serde_json::json!({
            "urls": [good, bad],
            "formats": ["markdown", "links"],
            "include_fingerprint": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{json}");

    assert_eq!(results[0]["url"], good);
    assert_eq!(results[0]["status"], "ok");
    assert!(
        results[0]["markdown"]
            .as_str()
            .unwrap()
            .contains("readable")
    );
    assert!(results[0]["links"].is_array());
    assert!(results[0]["fingerprint"].is_string());

    assert_eq!(results[1]["url"], bad);
    assert_eq!(results[1]["status"], "error");
    assert!(
        results[1]["error"].as_str().unwrap().contains("404"),
        "{json}"
    );
    assert!(results[1].get("markdown").is_none(), "{json}");
}

#[tokio::test]
async fn scrape_extracts_text_from_a_pdf() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let pdf = page_url(address, "/doc.pdf");
    let (status, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&formats=markdown,links&include_fingerprint=1",
            encoded(&pdf)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "ok", "{json}");
    let markdown = json["markdown"].as_str().unwrap();
    assert!(!markdown.is_empty(), "{json}");
    // Markup-only formats stay absent on a PDF — not present-but-empty.
    assert!(json.get("links").is_none(), "{json}");
    assert!(json.get("records").is_none(), "{json}");
    assert_eq!(json["fingerprint"].as_str().unwrap().len(), 16);
    assert!(json.get("title").is_none(), "{json}");
    assert_eq!(json["media_type"], "pdf", "{json}");
}

#[tokio::test]
async fn a_corrupt_pdf_is_a_bad_gateway_alone_and_an_error_in_a_batch() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let bad = page_url(address, "/corrupt.pdf");
    let (status, json) = get_uri(&app, &format!("/scrape?url={}", encoded(&bad))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");

    let (status, json) = post_json(
        &app,
        "/scrape",
        serde_json::json!({"urls": [&bad, page_url(address, "/page")]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let results = json["results"].as_array().unwrap();
    assert_eq!(results[0]["status"], "error", "{json}");
    assert!(!results[0]["error"].as_str().unwrap().is_empty(), "{json}");
    assert_eq!(results[1]["status"], "ok", "{json}");
}

#[tokio::test]
async fn accept_language_is_negotiated_with_the_upstream() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let page = page_url(address, "/lang");
    let (status, json) = get_uri(
        &app,
        &format!("/scrape?url={}&accept_language=ja", encoded(&page)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(
        json["markdown"].as_str().unwrap().contains("日本語"),
        "{json}"
    );

    let (status, json) = get_uri(&app, &format!("/scrape?url={}", encoded(&page))).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(
        json["markdown"].as_str().unwrap().contains("english"),
        "{json}"
    );

    let (status, _) = get_uri(
        &app,
        &format!("/scrape?url={}&accept_language=en;q=bad", encoded(&page)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn pagination_links_surface_from_the_link_header() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = get_uri(
        &app,
        &format!("/scrape?url={}", encoded(&page_url(address, "/paged"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["next"], page_url(address, "/paged/2"), "{json}");
    assert_eq!(json["prev"], page_url(address, "/paged/0"), "{json}");
}

#[tokio::test]
async fn conditional_headers_never_leak_across_a_redirect_origin() {
    let (address, _) = start_fixture().await;
    // Both names resolve to the fixture: the redirect crosses origins and
    // the foreign page 304s only if the validator actually leaked.
    let mut searcher = Searcher::new(settings_for(&format!("http://{address}"))).expect("searcher");
    searcher.page_reader = PageReader::new(
        &searcher.settings.outgoing,
        &[
            ("example.com".into(), address),
            ("foreign.test".into(), address),
        ],
    )
    .expect("page reader");
    let app = router(AppState::new(searcher));
    let (status, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&if_none_match=%22v1%22",
            encoded(&page_url(address, "/cross"))
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    // A leaked If-None-Match would have answered not_modified here.
    assert_eq!(json["status"], "ok", "{json}");
    assert!(
        json["markdown"]
            .as_str()
            .is_some_and(|text| text.contains("foreign body")),
        "{json}"
    );
}

#[tokio::test]
async fn a_meta_refresh_redirect_is_followed_once() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&formats=markdown",
            encoded(&page_url(address, "/moved"))
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    // The answer is the target's content, labelled with its address and
    // the full hop count (one meta hop, no HTTP redirects).
    assert_eq!(json["url"], page_url(address, "/real"), "{json}");
    assert_eq!(json["redirects"], 1, "{json}");
    assert!(
        json["markdown"]
            .as_str()
            .is_some_and(|text| text.contains("real content")),
        "{json}"
    );
}

#[tokio::test]
async fn a_delay_only_refresh_is_never_followed() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&formats=markdown",
            encoded(&page_url(address, "/self-refresh"))
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "ok", "{json}");
    assert!(json.get("redirects").is_none(), "{json}");
}

#[tokio::test]
#[ignore = "requires Node.js and tools/page-renderer's Firefox installation"]
async fn a_configured_renderer_renders_spa_pages() {
    let (address, _) = start_fixture().await;
    let mut searcher = Searcher::new(settings_for(&format!("http://{address}"))).expect("searcher");
    searcher.page_reader = PageReader::new(
        &searcher.settings.outgoing,
        &[("example.com".into(), address)],
    )
    .expect("page reader")
    .with_renderer(
        vec![
            "node".into(),
            format!(
                "{}/tools/page-renderer/render.cjs",
                env!("CARGO_MANIFEST_DIR")
            ),
        ],
        rustxng::settings::PageRendererFallback::Static,
    );
    let app = router(AppState::new(searcher));

    let page = page_url(address, "/spa");
    let (status, json) = get_uri(&app, &format!("/scrape?url={}", encoded(&page))).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(
        json["markdown"]
            .as_str()
            .unwrap()
            .contains("rendered content"),
        "{json}"
    );
}

#[tokio::test]
async fn a_batch_fetches_a_repeated_url_once() {
    let (address, fetches) = start_fixture().await;
    let app = scrape_app(address);
    let page = page_url(address, "/page");
    let (status, json) = post_json(
        &app,
        "/scrape",
        serde_json::json!({
            "urls": [&page, &page, page_url(address, "/absent"), &page],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 4, "{json}");
    // Duplicates share the first fetch's outcome, errors included.
    for index in [0, 1, 3] {
        assert_eq!(results[index]["status"], "ok", "{json}");
        assert_eq!(results[index]["markdown"], results[0]["markdown"]);
    }
    assert_eq!(results[2]["status"], "error", "{json}");
    assert_eq!(fetches.load(Ordering::Relaxed), 1, "one fetch total");
}

#[tokio::test]
async fn a_batch_rejects_empty_and_oversized_url_lists() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = post_json(&app, "/scrape", serde_json::json!({"urls": []})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");

    let urls: Vec<String> = (0..17)
        .map(|index| page_url(address, &format!("/{index}")))
        .collect();
    let (status, json) = post_json(&app, "/scrape", serde_json::json!({"urls": urls})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert!(json["error"].as_str().unwrap().contains("16"), "{json}");
}

#[tokio::test]
async fn a_batch_rejects_an_unknown_format_too() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = post_json(
        &app,
        "/scrape",
        serde_json::json!({"urls": [page_url(address, "/page")], "formats": ["bogus"]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert!(
        json["error"].as_str().unwrap().contains("\"bogus\""),
        "{json}"
    );
}

#[tokio::test]
async fn a_rate_limited_page_is_retried_once_after_retry_after() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let url = page_url(address, "/flaky");
    let (status, json) = get_uri(
        &app,
        &format!("/scrape?url={}&formats=markdown", encoded(&url)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "ok", "{json}");
    assert!(
        json["markdown"]
            .as_str()
            .unwrap()
            .contains("served after the wait"),
        "{json}"
    );
}

#[tokio::test]
async fn conditional_fetch_echoes_validators_and_answers_not_modified() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let url = page_url(address, "/cond");

    // No validators: the page is served and its validators come back.
    let (status, json) = get_uri(
        &app,
        &format!("/scrape?url={}&formats=markdown", encoded(&url)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "ok", "{json}");
    assert_eq!(json["etag"], "\"v1\"", "{json}");
    assert_eq!(json["last_modified"], "Wed, 01 May 2024 00:00:00 GMT");

    // If-None-Match still holds: 304 becomes status "not_modified" with
    // the refreshed validators, not a fetch error.
    let (status, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&formats=markdown&if_none_match=%22v1%22",
            encoded(&url)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "not_modified", "{json}");
    assert_eq!(json["etag"], "\"v1\"", "{json}");
    assert!(json.get("markdown").is_none(), "{json}");

    // If-Modified-Since alone answers the same.
    let (_, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&if_modified_since=Wed,%2001%20May%202024",
            encoded(&url)
        ),
    )
    .await;
    assert_eq!(json["status"], "not_modified", "{json}");

    // A control character would smuggle headers — refused as 400.
    let (status, _) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&if_none_match=%22v1%22%0d%0aX-Bad:1",
            encoded(&url)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn conditional_headers_ride_every_redirect_hop() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    // /to-cond 302s to /cond; the validator must reach the second hop or
    // the answer is a 200 page, not "not_modified".
    let (status, json) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&if_none_match=%22v1%22",
            encoded(&page_url(address, "/to-cond"))
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["status"], "not_modified", "{json}");
    // The reported URL is the final address, like every other answer.
    assert_eq!(json["url"], page_url(address, "/cond"), "{json}");
    assert_eq!(json["redirects"], 1, "{json}");
}

#[tokio::test]
async fn an_unsolicited_304_is_an_upstream_error() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = get_uri(
        &app,
        &format!("/scrape?url={}", encoded(&page_url(address, "/bare-304"))),
    )
    .await;
    // No validators were sent, so a 304 is a broken upstream answer — not
    // proof the caller's copy is fresh.
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
    assert_eq!(json["error_kind"], "upstream", "{json}");
}

#[tokio::test]
async fn a_malformed_retry_after_never_waits() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = get_uri(
        &app,
        &format!("/scrape?url={}", encoded(&page_url(address, "/flaky-bad"))),
    )
    .await;
    // The 429 surfaces as the page's answer instead of an open-ended wait.
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{json}");
    assert_eq!(json["error_kind"], "upstream", "{json}");
    assert!(
        json["error"]
            .as_str()
            .is_some_and(|error| error.contains("429")),
        "{json}"
    );
    // The site's own Retry-After value travels with the error so an agent
    // can schedule its retry even though we never waited on it.
    assert!(
        json["error"]
            .as_str()
            .is_some_and(|error| error.contains("retry after")),
        "{json}"
    );
}

#[tokio::test]
async fn an_oversized_validator_is_rejected() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let oversized = "a".repeat(300);
    let (status, _) = get_uri(
        &app,
        &format!(
            "/scrape?url={}&if_none_match={oversized}",
            encoded(&page_url(address, "/cond"))
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn map_keeps_every_candidate_on_the_seed_origin() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = get_uri(
        &app,
        &format!("/map?url={}", encoded(&page_url(address, "/map-seed"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let urls: Vec<&str> = json["urls"]
        .as_array()
        .expect("urls array")
        .iter()
        .filter_map(|entry| entry["url"].as_str())
        .collect();
    // The anchor survives but tracking params and the fragment are
    // normalised away like every other discovered URL.
    assert!(urls.iter().any(|url| url.ends_with("/linked")), "{urls:?}");
    assert!(
        !urls
            .iter()
            .any(|url| url.contains("utm_source") || url.contains('#')),
        "{urls:?}"
    );
    // The off-origin meta-refresh target must never appear: the map is
    // documented as restricted to the seed's origin.
    assert!(
        !urls.iter().any(|url| url.contains("other.example")),
        "{urls:?}"
    );
}

#[tokio::test]
async fn map_resolves_seed_links_against_the_served_url() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = get_uri(
        &app,
        &format!("/map?url={}", encoded(&page_url(address, "/old/"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let urls: Vec<&str> = json["urls"]
        .as_array()
        .expect("urls array")
        .iter()
        .filter_map(|entry| entry["url"].as_str())
        .collect();
    // `/old/` redirects to `/new/` — the relative anchor belongs to the
    // served directory, so the map lists `/new/page.html`, never
    // `/old/page.html`.
    assert!(
        urls.iter().any(|url| url.ends_with("/new/page.html")),
        "{urls:?}"
    );
    assert!(
        !urls.iter().any(|url| url.contains("/old/page.html")),
        "{urls:?}"
    );
}

#[tokio::test]
async fn map_and_extract_reject_bad_urls_as_validation_errors() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    for endpoint in ["/map", "/extract"] {
        for url in ["garbage", "ftp://example.com/x"] {
            let (status, json) = get_uri(&app, &format!("{endpoint}?url={}", encoded(url))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint} {url}");
            assert_eq!(json["error_kind"].as_str(), Some("validation"), "{json}");
        }
    }
}

#[tokio::test]
async fn map_and_extract_rejections_answer_json() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    for endpoint in ["/map", "/extract"] {
        // A failed query deserialisation used to leak axum's text/plain
        // rejection on these JSON-only endpoints.
        let (status, json) = get_uri(&app, &format!("{endpoint}?limit=x")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint}");
        assert!(json["error"].as_str().is_some(), "{endpoint}: {json}");
    }
}

#[tokio::test]
async fn post_formats_accept_comma_separated_elements() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let (status, json) = post_json(
        &app,
        "/scrape",
        serde_json::json!({
            "urls": [page_url(address, "/page")],
            "formats": ["markdown,links"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let page = &json["results"][0];
    assert_eq!(page["status"].as_str(), Some("ok"), "{page}");
    assert!(page["markdown"].as_str().is_some(), "{page}");
    assert!(page["links"].as_array().is_some(), "{page}");
}

#[tokio::test]
async fn batch_entries_validate_each_url_before_fetching() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    let padded = format!("  {}  ", page_url(address, "/page"));
    let (status, json) = post_json(
        &app,
        "/scrape",
        serde_json::json!({
            "urls": ["ftp://example.com/x", padded],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    // A scheme error is the caller's mistake — `validation`, not `ssrf` —
    // and no fetch is spent on it.
    let bad = &json["results"][0];
    assert_eq!(bad["status"].as_str(), Some("error"), "{bad}");
    assert_eq!(bad["error_kind"].as_str(), Some("validation"), "{bad}");
    let good = &json["results"][1];
    assert_eq!(good["status"].as_str(), Some("ok"), "{good}");
    // The echoed URL is the trimmed one the fetch used.
    assert_eq!(
        good["url"].as_str(),
        Some(page_url(address, "/page").as_str()),
        "{good}"
    );
}

#[tokio::test]
async fn a_numeric_retry_after_hint_is_machine_readable() {
    let (address, _) = start_fixture().await;
    let app = scrape_app(address);
    // /dead always answers 429 + Retry-After: 2 — the one internal retry
    // waits it out, then the error entry carries the hint as a number.
    let (status, json) = post_json(
        &app,
        "/scrape",
        serde_json::json!({ "urls": [page_url(address, "/dead")] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let page = &json["results"][0];
    assert_eq!(page["status"].as_str(), Some("error"), "{page}");
    assert_eq!(page["error_kind"].as_str(), Some("upstream"), "{page}");
    assert_eq!(page["retry_after_secs"].as_u64(), Some(2), "{page}");
}
