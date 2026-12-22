use std::time::Duration;

use firecrawl_search::{
  ImageSearchResult, SearchKind, SearchQuery, SearchRequest, SearchResponse, SearchSource,
  providers::{self, ProviderFuture, SearchProvider},
  search,
};
use firecrawl_types::Config;

#[derive(Clone, Copy)]
enum Mode {
  Served,
  Empty,
  Slow,
  Skip,
}

struct Provider {
  name: &'static str,
  priority: i32,
  mode: Mode,
}

impl SearchProvider for Provider {
  fn name(&self) -> &str {
    self.name
  }

  fn priority(&self) -> i32 {
    self.priority
  }

  fn enabled(&self, source: SearchKind) -> bool {
    matches!(source, SearchKind::Images)
  }

  fn search(&self, _source: SearchKind, query: SearchQuery) -> ProviderFuture<'_> {
    let mode = self.mode;
    Box::pin(async move {
      match mode {
        Mode::Served if query.query.contains("served") => Some(SearchResponse {
          images: Some(vec![ImageSearchResult {
            url: Some("https://example.com/hit.png".to_string()),
            title: Some("Hit".to_string()),
            ..ImageSearchResult::default()
          }]),
          ..SearchResponse::default()
        }),
        Mode::Empty if query.query.contains("empty") => Some(SearchResponse::default()),
        Mode::Slow if query.query.contains("slow") => {
          tokio::time::sleep(Duration::from_secs(5)).await;
          None
        }
        _ => None,
      }
    })
  }
}

fn counter(text: &str, provider: &str, outcome: &str) -> f64 {
  let prefix =
    format!("firecrawl_search_provider_total{{provider=\"{provider}\",outcome=\"{outcome}\"}} ");
  text
    .lines()
    .find_map(|line| line.strip_prefix(&prefix))
    .and_then(|value| value.trim().parse::<f64>().ok())
    .unwrap_or(0.0)
}

fn request(query: &str, timeout: u64) -> SearchRequest {
  SearchRequest {
    query: query.to_string(),
    limit: 1,
    sources: vec![SearchSource::Images],
    timeout,
    ..SearchRequest::default()
  }
}

#[tokio::test]
async fn provider_outcomes_and_labels_follow_search_metrics_ts()
-> Result<(), Box<dyn std::error::Error>> {
  providers::install(vec![
    Box::new(Provider {
      name: "m-served",
      priority: 500,
      mode: Mode::Served,
    }),
    Box::new(Provider {
      name: "m-empty",
      priority: 400,
      mode: Mode::Empty,
    }),
    Box::new(Provider {
      name: "m-slow",
      priority: 300,
      mode: Mode::Slow,
    }),
    Box::new(Provider {
      name: "m-skip",
      priority: 200,
      mode: Mode::Skip,
    }),
  ])?;
  let mut config = Config::from_env();
  config.searxng_endpoint = None;

  // Successful provider request: only the first provider is called and it is
  // counted as `served`.
  let before = firecrawl_telemetry::render_prometheus();
  let response = search(&config, &request("served", 2_000)).await?;
  assert!(
    response
      .images
      .as_ref()
      .is_some_and(|images| images.len() == 1)
  );
  let after = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    counter(&after, "m-served", "served") - counter(&before, "m-served", "served"),
    1.0
  );
  assert_eq!(
    counter(&after, "m-served", "skipped"),
    counter(&before, "m-served", "skipped")
  );

  // Empty answer from a provider (`Some({})` in the original): counted as
  // `empty`; providers returning `None` are counted as `skipped`.
  let before = firecrawl_telemetry::render_prometheus();
  let response = search(&config, &request("empty", 2_000)).await?;
  assert!(response.web.is_none());
  assert!(response.news.is_none());
  assert!(
    response
      .images
      .as_ref()
      .is_some_and(|images| images.is_empty())
  );
  let after = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    counter(&after, "m-served", "skipped") - counter(&before, "m-served", "skipped"),
    1.0
  );
  assert_eq!(
    counter(&after, "m-empty", "empty") - counter(&before, "m-empty", "empty"),
    1.0
  );
  assert_eq!(
    counter(&after, "m-slow", "skipped") - counter(&before, "m-slow", "skipped"),
    1.0
  );
  assert_eq!(
    counter(&after, "m-skip", "skipped") - counter(&before, "m-skip", "skipped"),
    1.0
  );

  // Failed provider request: the deadline expires while `m-slow` is running,
  // which is counted as `error` under that provider's name and ends the
  // dispatch before `m-skip` runs.
  let before = firecrawl_telemetry::render_prometheus();
  let response = search(&config, &request("slow", 150)).await?;
  assert!(
    response
      .images
      .as_ref()
      .is_some_and(|images| images.is_empty())
  );
  let after = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    counter(&after, "m-served", "skipped") - counter(&before, "m-served", "skipped"),
    1.0
  );
  assert_eq!(
    counter(&after, "m-empty", "skipped") - counter(&before, "m-empty", "skipped"),
    1.0
  );
  assert_eq!(
    counter(&after, "m-slow", "error") - counter(&before, "m-slow", "error"),
    1.0
  );
  assert_eq!(
    counter(&after, "m-skip", "skipped"),
    counter(&before, "m-skip", "skipped")
  );

  let text = firecrawl_telemetry::render_prometheus();
  assert!(text.contains(
    "# HELP firecrawl_search_provider_total Search provider calls by outcome: served (answered with results), empty (answered with no results), skipped (returned null, so the next provider was tried) or error (threw)"
  ));
  assert!(text.contains("firecrawl_search_provider_total{provider=\"m-slow\",outcome=\"error\"}"));
  Ok(())
}
