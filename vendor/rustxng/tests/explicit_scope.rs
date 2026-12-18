//! Count actual HTTP requests, including fallback calls that return no results.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Router, http::StatusCode, routing::get};
use rustxng::settings::EngineConfig;
use rustxng::{Query, SearchRequest, Searcher, Settings};

async fn mock(name: &str, shortcut: &str, status: StatusCode) -> (EngineConfig, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let app = Router::new().route(
        "/v1/search/",
        get(move || async move {
            counter.fetch_add(1, Ordering::Relaxed);
            (status, "[]")
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = EngineConfig::new(name, "mwmbl", shortcut, &["general"]);
    config.base_url = Some(format!("http://{}/v1", listener.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (config, calls)
}

async fn fixture(status: StatusCode) -> (Searcher, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let (chosen, chosen_calls) = mock("chosen", "pick", status).await;
    let (other, other_calls) = mock("other", "alt", StatusCode::OK).await;
    let mut settings = Settings::defaults();
    settings.engines = vec![chosen, other];
    settings.server.secret_key = "test".into();
    settings.search.local_index_path.clear();
    settings.search.wikipedia_index_path.clear();
    settings.search.official_sites = false;
    settings.search.site_scoped_retry = false;
    (Searcher::new(settings).unwrap(), chosen_calls, other_calls)
}

async fn assert_scoped(text: &str, engines: &[&str], status: StatusCode) {
    let (searcher, chosen, other) = fixture(status).await;
    let query = Query::parse(text, &searcher.registry, &[]);
    if engines.is_empty() {
        assert_eq!(query.engine_ref_names(), ["chosen"]);
    }
    let mut request = SearchRequest::new(query);
    request.engines = engines.iter().map(|name| name.to_string()).collect();
    let response = searcher.search(request).await;
    assert_eq!(chosen.load(Ordering::Relaxed), 1);
    assert!(response.results.is_empty());
    if status.is_success() {
        assert!(response.unresponsive_engines.is_empty());
    } else {
        assert!(
            response
                .unresponsive_engines
                .iter()
                .any(|e| e.engine == "chosen")
        );
    }
    assert_eq!(
        other.load(Ordering::Relaxed),
        0,
        "unselected engine received a request"
    );
}

#[tokio::test]
async fn engines_failure_stays_scoped() {
    assert_scoped("rust ownership", &["chosen"], StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn engines_empty_success_stays_scoped() {
    assert_scoped("rust ownership", &["chosen"], StatusCode::OK).await;
}

#[tokio::test]
async fn bang_failure_stays_scoped() {
    assert_scoped("!pick rust ownership", &[], StatusCode::BAD_GATEWAY).await;
}

#[tokio::test]
async fn bang_empty_success_stays_scoped() {
    assert_scoped("!pick rust ownership", &[], StatusCode::OK).await;
}

#[tokio::test]
async fn unknown_engine_keeps_compatible_default_selection() {
    let (searcher, chosen, other) = fixture(StatusCode::OK).await;
    let mut request = SearchRequest::new(Query::parse("rust ownership", &searcher.registry, &[]));
    request.engines = vec!["unknown".into()];
    searcher.search(request).await;
    assert_eq!(chosen.load(Ordering::Relaxed), 1);
    assert_eq!(other.load(Ordering::Relaxed), 1);
}
