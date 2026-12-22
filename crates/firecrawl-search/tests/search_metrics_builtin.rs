use firecrawl_search::{SearchRequest, SearchSource, search};
use firecrawl_types::Config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn counter(text: &str, provider: &str, outcome: &str) -> f64 {
  let prefix =
    format!("firecrawl_search_provider_total{{provider=\"{provider}\",outcome=\"{outcome}\"}} ");
  text
    .lines()
    .find_map(|line| line.strip_prefix(&prefix))
    .and_then(|value| value.trim().parse::<f64>().ok())
    .unwrap_or(0.0)
}

async fn reply(stream: &mut tokio::net::TcpStream, body: &str) -> Result<(), std::io::Error> {
  let response = format!(
    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
    body.len(),
    body
  );
  stream.write_all(response.as_bytes()).await?;
  stream.shutdown().await
}

#[tokio::test]
async fn builtin_searxng_provider_records_served_and_skipped_under_its_name()
-> Result<(), Box<dyn std::error::Error>> {
  let listener = TcpListener::bind("127.0.0.1:0").await?;
  let address = listener.local_addr()?;
  let bodies = [
    r#"{"results":[{"url":"https://example.com/hit","title":"Hit","content":"desc","img_src":"https://example.com/hit.png"}]}"#,
    r#"{"results":[]}"#,
  ];
  let server = tokio::spawn(async move {
    for body in bodies {
      let (mut stream, _) = listener.accept().await?;
      let mut request = vec![0_u8; 4096];
      let _ = stream.read(&mut request).await?;
      reply(&mut stream, body).await?;
    }
    Ok::<(), std::io::Error>(())
  });

  let mut config = Config::from_env();
  config.searxng_endpoint = Some(format!("http://{address}"));
  let request = SearchRequest {
    query: "fixture".to_string(),
    limit: 1,
    sources: vec![SearchSource::Images],
    timeout: 2_000,
    ..SearchRequest::default()
  };

  let before = firecrawl_telemetry::render_prometheus();
  let response = search(&config, &request).await?;
  assert!(
    response
      .images
      .as_ref()
      .is_some_and(|images| images.len() == 1),
    "expected searxng images result, got {response:?}"
  );
  let after_served = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    counter(&after_served, "searxng", "served") - counter(&before, "searxng", "served"),
    1.0
  );

  // An empty SearXNG answer returns null from the provider (the dispatcher's
  // signal to keep trying) and is counted as `skipped`.
  let response = search(&config, &request).await?;
  assert!(response.web.is_none());
  assert!(response.news.is_none());
  assert!(
    response
      .images
      .as_ref()
      .is_some_and(|images| images.is_empty())
  );
  let after_skipped = firecrawl_telemetry::render_prometheus();
  assert_eq!(
    counter(&after_skipped, "searxng", "skipped") - counter(&after_served, "searxng", "skipped"),
    1.0
  );
  assert_eq!(
    counter(&after_skipped, "searxng", "served"),
    counter(&after_served, "searxng", "served")
  );
  server.await??;
  Ok(())
}
