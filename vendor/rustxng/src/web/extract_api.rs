//! `/map` and `/extract`: page discovery and structured extraction.
//!
//! Both endpoints take a caller-supplied URL, so they use the same checked
//! page reader as `read_page` and `include_raw_content`: destinations are
//! validated (no private addresses, no unvalidated redirects) and robots.txt
//! is honoured. The limiter applies like every other fetch route.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::AppState;
use super::limiter::ClientAddr;
use crate::extract::{MAX_MAP_URLS, MAX_RECORDS};

/// `/map` and `/extract` requests in flight: heavier than a search — a
/// map can issue dozens of sitemap fetches — so they carry their own
/// budget on top of the shared per-fetch permits, like `/crawl`'s.
static EXTRACT_REQUESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Query parameters of `/map`.
#[derive(Debug, Deserialize)]
pub struct MapParams {
    pub url: Option<String>,
    /// Most URLs to return; clamped to [`MAX_MAP_URLS`].
    pub limit: Option<usize>,
}

/// Query parameters of `/extract`.
#[derive(Debug, Deserialize)]
pub struct ExtractParams {
    pub url: Option<String>,
    /// Most records to return; clamped to [`MAX_RECORDS`].
    pub limit: Option<usize>,
    /// Explicit Accept-Language preference for the page fetch.
    pub accept_language: Option<String>,
}

/// A JSON error, matching the shape the rest of the API uses. Client
/// errors are input problems (`validation`); upstream fetch failures are
/// classified like the page endpoints do, so an agent can always branch
/// on `error_kind` without parsing the message.
pub(crate) fn error(status: StatusCode, message: &str) -> Response {
    let kind = if status.is_client_error() {
        "validation"
    } else {
        crate::crawl::error_kind(message)
    };
    (
        status,
        Json(serde_json::json!({ "error": message, "error_kind": kind })),
    )
        .into_response()
}

/// The URL argument, or `None` when it is missing or blank.
///
/// Returning the value rather than a response keeps the error path at the
/// handler, where the 400 is produced once.
pub(crate) fn url_argument(url: &Option<String>) -> Option<String> {
    url.as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Whether a flag query parameter is on: only an explicit `0`, `false`,
/// `no` or `off` counts as off, so a bare `&include_links` enables the
/// feature — the same rule every `include_*` flag on these routes uses.
pub(crate) fn flag_enabled(flag: &Option<String>) -> bool {
    let Some(value) = flag.as_deref() else {
        return false;
    };
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// `GET /map`: the URLs a site declares, without crawling it.
pub async fn map(
    State(state): State<AppState>,
    Query(params): Query<MapParams>,
    peer: ClientAddr,
    headers: HeaderMap,
) -> Response {
    let url = match super::scrape_api::scrape_url(&params.url) {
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
    let limit = params.limit.unwrap_or(MAX_MAP_URLS).clamp(1, MAX_MAP_URLS);
    let Ok(_permit) = EXTRACT_REQUESTS.acquire().await else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "the server is too busy");
    };
    match crate::extract::map_site(&state.searcher.page_reader, &url, limit, true).await {
        Ok(report) => Json(report).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, &message),
    }
}

/// `GET /extract`: structured records from one page.
pub async fn extract(
    State(state): State<AppState>,
    Query(params): Query<ExtractParams>,
    peer: ClientAddr,
    headers: HeaderMap,
) -> Response {
    let url = match super::scrape_api::scrape_url(&params.url) {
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
    let limit = params.limit.unwrap_or(MAX_RECORDS).clamp(1, MAX_RECORDS);
    let language = match crate::fetch::AcceptLanguage::parse(
        params.accept_language.as_deref().unwrap_or_default(),
    ) {
        Ok(language) => language,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let Ok(_permit) = EXTRACT_REQUESTS.acquire().await else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "the server is too busy");
    };
    match crate::extract::extract(&state.searcher.page_reader, &url, limit, &language).await {
        Ok(report) => Json(report).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, &message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{ExtractReport, MapReport};

    #[test]
    fn a_missing_url_is_a_bad_request() {
        for missing in [None, Some(String::new()), Some("   ".to_string())] {
            assert!(url_argument(&missing).is_none(), "{missing:?}");
            assert!(crate::web::scrape_api::scrape_url(&missing).is_err());
        }
        for wrong_scheme in ["ftp://example.com/x", "garbage", "file:///etc/hosts"] {
            assert!(
                crate::web::scrape_api::scrape_url(&Some(wrong_scheme.to_string())).is_err(),
                "{wrong_scheme}"
            );
        }
    }

    #[test]
    fn a_present_url_is_returned_trimmed() {
        assert_eq!(
            url_argument(&Some("  https://example.com/  ".to_string())).unwrap(),
            "https://example.com/"
        );
    }

    #[test]
    fn the_reports_serialise_with_their_sources() {
        let report = MapReport {
            seed: "https://example.com/".into(),
            origin: "https://example.com".into(),
            used_sitemap: true,
            truncated: false,
            urls: vec![crate::extract::MappedUrl {
                url: "https://example.com/a".into(),
                depth: 1,
                source: crate::extract::UrlSource::RobotsSitemap,
                lastmod: None,
            }],
            errors: Vec::new(),
            elapsed_ms: 42,
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["urls"][0]["source"], "robots_sitemap");
        let extract = ExtractReport {
            url: "https://example.com/".into(),
            records: Vec::new(),
            elapsed_ms: 7,
            truncated: false,
        };
        assert!(serde_json::to_value(&extract).unwrap()["records"].is_array());
    }
}
