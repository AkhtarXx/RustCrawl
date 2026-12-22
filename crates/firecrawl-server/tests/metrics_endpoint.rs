use axum::{
  body::{Body, to_bytes},
  http::Request,
};
use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_server::{AppState, build_router};
use firecrawl_types::Config;
use tower::ServiceExt;

async fn send(
  app: &axum::Router,
  request: Request<Body>,
) -> Result<(u16, String), Box<dyn std::error::Error>> {
  let response = app.clone().oneshot(request).await?;
  let status = response.status().as_u16();
  let bytes = to_bytes(response.into_body(), 2_000_000).await?;
  Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

#[tokio::test]
#[ignore = "requires an isolated Redis at REDIS_URL"]
async fn http_and_admin_metrics_cover_real_routes_and_the_metrics_endpoint()
-> Result<(), Box<dyn std::error::Error>> {
  let mut config = Config::from_env();
  config.redis_rate_limit_url = None;
  config.bull_auth_key = Some("metrics-test-key".to_string());
  config.test_api_key = None;
  let queue = QueueService::connect(&config).await?;
  let store = CrawlStore::connect(&config).await?;
  let app = build_router(AppState {
    config,
    queue,
    store,
    country_db: None,
    service: None,
  });

  // Rejection traffic on a static route: malformed JSON answers 400 with the
  // registered BAD_REQUEST_INVALID_JSON code.
  let (status, body) = send(
    &app,
    Request::post("/v2/scrape")
      .header("content-type", "application/json")
      .body(Body::from("{not-json"))?,
  )
  .await?;
  assert_eq!(status, 400, "{body}");
  assert!(body.contains("BAD_REQUEST_INVALID_JSON"), "{body}");

  // Route template label: axum's `/v2/crawl/{jobId}` normalizes to the
  // original's `/v2/crawl/:jobId`, and a plain 404 body has code "none".
  let (status, _) = send(
    &app,
    Request::get("/v2/crawl/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3").body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, 404);

  // The admin metrics endpoint serves the queue state gauges and the
  // telemetry Prometheus text, including the counters just recorded and the
  // job/search/crawl-state metric families recorded here.
  firecrawl_telemetry::record_job_duration("__test_metrics_endpoint", "success", 0.1);
  firecrawl_telemetry::record_search_provider_call(
    "__test_metrics_endpoint",
    firecrawl_telemetry::SearchOutcome::Served,
  );
  firecrawl_telemetry::record_crawl_state_missing(
    firecrawl_telemetry::CrawlStateSite::Gate,
    "metrics-endpoint-test",
  );
  let (status, text) = send(
    &app,
    Request::get("/admin/ops/metrics")
      .header("authorization", "Bearer metrics-test-key")
      .body(Body::empty())?,
  )
  .await?;
  assert_eq!(status, 200, "{text}");
  assert!(text.contains("firecrawl_scrape_queue_jobs{state=\"completed\"}"));
  assert!(text.contains("firecrawl_scrape_queue_jobs{state=\"waiting\"}"));
  assert!(
    text.contains(
      "http_request_duration_seconds_bucket{version=\"v2\",method=\"POST\",route=\"/v2/scrape\",status=\"400\",le=\"+Inf\"} 1"
    ),
    "{text}"
  );
  assert!(
    text.contains(
      "http_request_errors_total{version=\"v2\",method=\"POST\",route=\"/v2/scrape\",status=\"400\",code=\"BAD_REQUEST_INVALID_JSON\"} 1"
    ),
    "{text}"
  );
  assert!(
    text.contains(
      "http_request_duration_seconds_count{version=\"v2\",method=\"GET\",route=\"/v2/crawl/:jobId\",status=\"404\"} 1"
    ),
    "{text}"
  );
  assert!(
    text.contains(
      "http_request_errors_total{version=\"v2\",method=\"GET\",route=\"/v2/crawl/:jobId\",status=\"404\",code=\"none\"} 1"
    ),
    "{text}"
  );
  assert!(text.contains("# TYPE http_request_duration_seconds histogram"));
  assert!(text.contains("# TYPE job_duration_seconds histogram"));
  assert!(
    text.contains(
      "job_duration_seconds_bucket{type=\"__test_metrics_endpoint\",status=\"success\",le=\"+Inf\"} 1"
    ),
    "{text}"
  );
  assert!(
    text.contains(
      "firecrawl_search_provider_total{provider=\"__test_metrics_endpoint\",outcome=\"served\"} 1"
    ),
    "{text}"
  );
  assert!(
    text.contains("firecrawl_crawl_state_missing_total{site=\"gate\"} 1"),
    "{text}"
  );
  Ok(())
}
