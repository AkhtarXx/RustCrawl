use firecrawl_search::{SearchRequest, SearchResponse, plan, search};
use firecrawl_types::Config;
use std::{future::Future, pin::Pin};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::TcpListener,
};

fn rewrite(
  mut plan: plan::SearchPlan,
  request: &SearchRequest,
) -> Pin<Box<dyn Future<Output = Option<plan::SearchPlan>> + Send + '_>> {
  Box::pin(async move {
    if request.query == "never-completes" {
      return std::future::pending().await;
    }
    tokio::task::yield_now().await;
    if request.query == "before" {
      plan.query = "planned".into();
      plan.limit = 1;
      Some(plan)
    } else {
      None
    }
  })
}

#[tokio::test]
async fn search_dispatches_async_plan_and_cancels_stalled_hooks()
-> Result<(), Box<dyn std::error::Error>> {
  assert!(plan::install_async(rewrite).is_ok());
  assert!(plan::install_async(rewrite).is_err());
  let listener = TcpListener::bind("127.0.0.1:0").await?;
  let mut config = Config::from_env();
  config.searxng_endpoint = Some(format!("http://{}", listener.local_addr()?));
  let fixture = tokio::spawn(async move {
    let (mut stream, _) = listener.accept().await?;
    let mut command = Vec::new();
    loop {
      let byte = stream.read_u8().await?;
      command.push(byte);
      if command.ends_with(b"\r\n\r\n") || command.len() >= 8192 {
        break;
      }
    }
    let body = r#"{"results":[{"url":"https://example.org/p","title":"First","content":"Text"},{"url":"https://example.org/q","title":"Second","content":"Text"}]}"#;
    stream.write_all(format!(
      "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
      body.len()
    ).as_bytes()).await?;
    Ok::<_, std::io::Error>(command)
  });
  let input: SearchRequest = serde_json::from_str(
    r#"{"query":"before","sources":[{"type":"web"}],"lang":"fr","limit":5,"timeout":3000}"#,
  )?;
  let result = search(&config, &input).await?;
  assert_eq!(result.web.map(|rows| rows.len()), Some(1));
  let message = String::from_utf8(fixture.await??)?;
  assert!(
    message.contains("q=planned") && message.contains("language=fr"),
    "{message}"
  );

  let stalled = SearchRequest {
    query: "never-completes".into(),
    timeout: 10,
    ..input
  };
  let result =
    tokio::time::timeout(std::time::Duration::from_secs(1), search(&config, &stalled)).await??;
  assert_eq!(result, SearchResponse::default());
  Ok(())
}
