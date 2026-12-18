//! Redirects must not bypass robots.txt or a crawl's seed origin.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    routing::get,
};
use http_body_util::BodyExt;
use rustxng::{
    aggregator::Searcher,
    fetch::PageReader,
    settings::Settings,
    web::{AppState, router},
};
use tower::ServiceExt;

async fn serve(app: Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

fn app(overrides: &[(String, std::net::SocketAddr)]) -> Router {
    let mut settings = Settings::defaults();
    settings.engines.clear();
    settings.search.wikipedia_index_path.clear();
    settings.search.local_index_path.clear();
    settings.server.secret_key = "test".into();
    let mut searcher = Searcher::new(settings).unwrap();
    searcher.page_reader = PageReader::new(&searcher.settings.outgoing, overrides).unwrap();
    router(AppState::new(searcher))
}

async fn get_response(app: Router, route: &str, url: &str) -> (StatusCode, serde_json::Value) {
    let encoded: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    let uri = format!("{route}?url={encoded}");
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn redirected_page_obeys_destination_robots() {
    let site = Router::new()
        .route(
            "/robots.txt",
            get(|| async { "User-agent: *\nDisallow: /blocked\n" }),
        )
        .route(
            "/start",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/blocked")]) }),
        )
        .route("/blocked", get(|| async { "blocked content" }));
    let address = serve(site).await;
    let base = format!("http://example.com:{}", address.port());
    let app = app(&[("example.com".into(), address)]);

    for route in ["/scrape", "/crawl"] {
        let (status, result) = get_response(app.clone(), route, &format!("{base}/start")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{route}: {result}");
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains("robots.txt")),
            "{route}: {result}"
        );
    }
}

#[tokio::test]
async fn allowed_same_origin_redirect_keeps_final_page_url() {
    let site = Router::new()
        .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
        .route(
            "/start",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/final")]) }),
        )
        .route("/final", get(|| async { "final content" }));
    let address = serve(site).await;
    let base = format!("http://example.com:{}", address.port());
    let app = app(&[("example.com".into(), address)]);

    for route in ["/scrape", "/crawl"] {
        let (status, result) = get_response(app.clone(), route, &format!("{base}/start")).await;
        assert_eq!(status, StatusCode::OK, "{route}: {result}");
        let page = if route == "/crawl" {
            &result["pages"][0]
        } else {
            &result
        };
        assert_eq!(page["url"], format!("{base}/final"), "{route}: {result}");
    }
}

#[tokio::test]
async fn crawl_rejects_foreign_redirect_before_fetching_destination() {
    let foreign = Router::new()
        .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
        .route("/page", get(|| async { "foreign content" }));
    let foreign_address = serve(foreign).await;
    let destination = format!("http://foreign.example:{}/page", foreign_address.port());
    let source = Router::new()
        .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
        .route(
            "/",
            get(move || {
                let destination = destination.clone();
                async move { (StatusCode::FOUND, [(header::LOCATION, destination)]) }
            }),
        );
    let source_address = serve(source).await;
    let seed = format!("http://source.example:{}/", source_address.port());
    let app = app(&[
        ("source.example".into(), source_address),
        ("foreign.example".into(), foreign_address),
    ]);

    let (status, result) = get_response(app, "/crawl", &seed).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{result}");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("origin")),
        "{result}"
    );
}
