#![allow(clippy::expect_used)]

//! Public-scrape integration tests for the LLM-backed formats, driven by a
//! deterministic local OpenAI-compatible fixture server (no network, no
//! credentials). Each test enters through `firecrawl_scrape::scrape` with an
//! in-memory uploaded document, so the whole transformer stack — markdown
//! derivation, prompt-injection guard off, extraction/query, timeout policy
//! and warning merging — runs exactly as in production.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use firecrawl_scrape::internal::{InternalOptions, UploadedFile, UploadedFileKind};
use firecrawl_scrape::scrape;
use firecrawl_types::options::{Format, QueryMode, ScrapeOptions, TimeoutBehavior};
use firecrawl_types::{Config, Document, ScrapeFailure};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
struct MockResponse {
  status: u16,
  body: String,
  delay: Duration,
}

impl MockResponse {
  fn json(status: u16, body: String) -> Self {
    Self {
      status,
      body,
      delay: Duration::ZERO,
    }
  }

  fn delayed(status: u16, body: String, delay: Duration) -> Self {
    Self {
      status,
      body,
      delay,
    }
  }
}

#[derive(Debug, Clone)]
struct RecordedRequest {
  path: String,
  headers: BTreeMap<String, String>,
  body: String,
}

impl RecordedRequest {
  fn header(&self, name: &str) -> Option<String> {
    self.headers.get(&name.to_ascii_lowercase()).cloned()
  }

  fn json_body(&self) -> Option<Value> {
    serde_json::from_str(&self.body).ok()
  }

  fn prompt(&self) -> String {
    self
      .json_body()
      .and_then(|body| {
        body
          .get("messages")
          .and_then(Value::as_array)
          .and_then(|messages| {
            messages.iter().find_map(|message| {
              (message.get("role").and_then(Value::as_str) == Some("user"))
                .then(|| {
                  message
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                })
                .flatten()
            })
          })
      })
      .unwrap_or_default()
  }
}

struct MockServer {
  addr: std::net::SocketAddr,
  requests: Arc<Mutex<Vec<RecordedRequest>>>,
  handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
  fn drop(&mut self) {
    self.handle.abort();
  }
}

impl MockServer {
  async fn start(responses: Vec<MockResponse>) -> Self {
    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture server");
    let addr = listener.local_addr().expect("fixture server address");
    let script = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let accept_requests = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
      loop {
        let Ok((stream, _)) = listener.accept().await else {
          break;
        };
        let script = Arc::clone(&script);
        let requests = Arc::clone(&accept_requests);
        tokio::spawn(async move {
          handle_connection(stream, script, requests).await;
        });
      }
    });
    Self {
      addr,
      requests,
      handle,
    }
  }

  fn base_url(&self) -> String {
    format!("http://{}", self.addr)
  }

  fn requests(&self) -> Vec<RecordedRequest> {
    self
      .requests
      .lock()
      .map(|requests| requests.clone())
      .unwrap_or_default()
  }

  fn request_count(&self) -> usize {
    self
      .requests
      .lock()
      .map(|requests| requests.len())
      .unwrap_or_default()
  }
}

async fn handle_connection(
  mut stream: TcpStream,
  script: Arc<Mutex<VecDeque<MockResponse>>>,
  requests: Arc<Mutex<Vec<RecordedRequest>>>,
) {
  let mut buffer: Vec<u8> = Vec::new();
  let mut temp = [0u8; 4096];
  let header_end = loop {
    match stream.read(&mut temp).await {
      Ok(0) => return,
      Ok(read) => buffer.extend_from_slice(temp.get(..read).unwrap_or_default()),
      Err(_) => return,
    }
    if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
      break position;
    }
    if buffer.len() > 8 * 1024 * 1024 {
      return;
    }
  };
  let header_text =
    String::from_utf8_lossy(buffer.get(..header_end).unwrap_or_default()).to_string();
  let mut lines = header_text.split("\r\n");
  let request_line = lines.next().unwrap_or_default();
  let path = request_line
    .split_whitespace()
    .nth(1)
    .unwrap_or_default()
    .to_string();
  let mut headers = BTreeMap::new();
  for line in lines {
    if let Some((name, value)) = line.split_once(':') {
      headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
  }
  let content_length: usize = headers
    .get("content-length")
    .and_then(|value| value.parse().ok())
    .unwrap_or(0);
  let body_start = header_end.saturating_add(4);
  while buffer.len() < body_start.saturating_add(content_length) {
    match stream.read(&mut temp).await {
      Ok(0) => break,
      Ok(read) => buffer.extend_from_slice(temp.get(..read).unwrap_or_default()),
      Err(_) => break,
    }
  }
  let body_end = body_start.saturating_add(content_length).min(buffer.len());
  let body = buffer
    .get(body_start..body_end)
    .map(|bytes| String::from_utf8_lossy(bytes).to_string())
    .unwrap_or_default();
  if let Ok(mut recorded) = requests.lock() {
    recorded.push(RecordedRequest {
      path,
      headers,
      body,
    });
  }

  let response = script
    .lock()
    .ok()
    .and_then(|mut script| script.pop_front())
    .unwrap_or_else(|| MockResponse::json(500, "no scripted mock response".to_string()));
  if !response.delay.is_zero() {
    tokio::time::sleep(response.delay).await;
  }
  let wire = format!(
    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
    response.status,
    response.body.len(),
    response.body
  );
  let _ = stream.write_all(wire.as_bytes()).await;
  let _ = stream.shutdown().await;
}

fn completion_json(content: &str, input: u64, output: u64, finish: &str) -> String {
  json!({
    "id": "chatcmpl-test",
    "object": "chat.completion",
    "choices": [{
      "index": 0,
      "message": { "role": "assistant", "content": content },
      "finish_reason": finish,
    }],
    "usage": { "prompt_tokens": input, "completion_tokens": output },
  })
  .to_string()
}

fn completion(content: &str) -> String {
  completion_json(content, 12, 5, "stop")
}

fn config_for(server: &MockServer) -> Config {
  Config {
    openai_api_key: Some("sk-test".to_string()),
    openai_base_url: Some(format!("{}/v1", server.base_url())),
    model_name: None,
    ollama_base_url: None,
    ..Config::from_env()
  }
}

async fn scrape_uploaded(
  server: &MockServer,
  filename: &str,
  content_type: &str,
  data: Vec<u8>,
  options: ScrapeOptions,
) -> Result<Document, ScrapeFailure> {
  let config = config_for(server);
  let internal = InternalOptions {
    team_id: "bypass".to_string(),
    is_parse: true,
    unnormalized_source_url: Some(filename.to_string()),
    uploaded_file: Some(UploadedFile {
      filename: filename.to_string(),
      content_type: Some(content_type.to_string()),
      kind: UploadedFileKind::Html,
      data,
    }),
    ..InternalOptions::default()
  };
  scrape(
    "job-llm".to_string(),
    format!("https://parse.firecrawl.dev/uploads/{filename}"),
    options,
    internal,
    &config,
  )
  .await
}

async fn scrape_html(
  server: &MockServer,
  html: &str,
  options: ScrapeOptions,
) -> Result<Document, ScrapeFailure> {
  scrape_uploaded(
    server,
    "page.html",
    "text/html; charset=utf-8",
    html.as_bytes().to_vec(),
    options,
  )
  .await
}

fn json_format(schema: Value) -> ScrapeOptions {
  ScrapeOptions {
    formats: vec![
      Format::markdown(),
      Format::Json {
        schema: Some(schema),
        prompt: None,
        check_prompt_injection: None,
      },
    ],
    ..ScrapeOptions::default()
  }
}

fn product_schema() -> Value {
  json!({
    "type": "object",
    "properties": {
      "title": { "type": "string" },
      "price": { "type": "number" }
    },
    "required": ["title", "price"]
  })
}

const PRODUCT_HTML: &str =
  "<html><body><main><h1>Widget</h1><p>The price is 9 dollars.</p></main></body></html>";

#[tokio::test]
async fn public_scrape_json_extraction_success_repair_and_validation_warning() {
  let server = MockServer::start(vec![
    MockResponse::json(
      200,
      completion_json("{\"title\":\"Widget\",\"price\":9}", 12, 5, "stop"),
    ),
    MockResponse::json(200, completion_json("not json", 3, 1, "stop")),
    MockResponse::json(
      200,
      completion_json("{\"title\":\"Widget\",\"price\":9}", 2, 2, "stop"),
    ),
    MockResponse::json(
      200,
      completion_json("{\"title\":\"Widget\",\"price\":\"nine\"}", 4, 2, "stop"),
    ),
    MockResponse::json(200, completion_json("still not json", 1, 1, "stop")),
  ])
  .await;

  // 1. Stubbed success through the full scrape path.
  let document = scrape_html(&server, PRODUCT_HTML, json_format(product_schema()))
    .await
    .expect("public scrape success");
  assert_eq!(document.json, Some(json!({"title": "Widget", "price": 9})));
  assert!(
    document.warning.is_none(),
    "warning: {:?}",
    document.warning
  );
  assert_eq!(server.request_count(), 1);
  let first = &server.requests()[0];
  assert_eq!(first.path, "/v1/chat/completions");
  assert_eq!(
    first.header("authorization").as_deref(),
    Some("Bearer sk-test")
  );
  let body = first.json_body().expect("request body");
  assert_eq!(body.get("model"), Some(&json!("gpt-4o-mini")));
  assert_eq!(
    body.pointer("/response_format/type"),
    Some(&json!("json_schema"))
  );
  assert_eq!(
    body.pointer("/response_format/json_schema/strict"),
    Some(&json!(true))
  );
  assert_eq!(
    body.pointer("/response_format/json_schema/schema/properties/title/type"),
    Some(&json!("string"))
  );
  assert!(
    first.prompt().contains("Widget") && first.prompt().contains("The price is 9 dollars."),
    "prompt: {}",
    first.prompt()
  );

  // 2. Malformed structured output is repaired by the second model call.
  let document = scrape_html(&server, PRODUCT_HTML, json_format(product_schema()))
    .await
    .expect("public scrape repaired");
  assert_eq!(document.json, Some(json!({"title": "Widget", "price": 9})));
  assert!(
    document.warning.is_none(),
    "warning: {:?}",
    document.warning
  );
  assert_eq!(server.request_count(), 3);
  let repair_request = &server.requests()[2];
  let repair_body = repair_request.json_body().expect("repair body");
  assert!(repair_body.get("response_format").is_none());
  assert!(
    repair_body
      .pointer("/messages/0/content")
      .and_then(Value::as_str)
      .is_some_and(|prompt| prompt.contains("JSON repair expert")),
    "repair system prompt missing"
  );

  // 3. Schema-invalid output whose repair also fails becomes the original
  // "JSON extraction failed" warning with `json: null` (not a silent 200).
  let document = scrape_html(&server, PRODUCT_HTML, json_format(product_schema()))
    .await
    .expect("public scrape keeps warning");
  assert_eq!(document.json, Some(Value::Null));
  let warning = document.warning.unwrap_or_default();
  assert!(warning.starts_with("JSON extraction failed:"), "{warning}");
  assert!(
    warning.contains("did not return valid JSON matching the schema"),
    "{warning}"
  );
  assert_eq!(server.request_count(), 5);
}

#[tokio::test]
async fn public_scrape_json_partial_output_and_oversized_input() {
  let partial_server = MockServer::start(vec![MockResponse::json(
    200,
    completion_json("{\"title\":\"Widget\",\"price\":", 100, 50, "length"),
  )])
  .await;
  let document = scrape_html(&partial_server, PRODUCT_HTML, json_format(product_schema()))
    .await
    .expect("partial JSON becomes warning");
  assert_eq!(document.json, Some(Value::Null));
  let warning = document.warning.unwrap_or_default();
  assert!(
    warning.contains("the extracted data exceeded the model's maximum output length"),
    "{warning}"
  );
  // Truncated output is not sent to the repair model.
  assert_eq!(partial_server.request_count(), 1);

  // Oversized markdown aborts the scrape before any model call. The uploaded
  // body is declared as markdown so it becomes the markdown directly.
  let oversized_server = MockServer::start(vec![]).await;
  let oversized = "A".repeat(firecrawl_llm::MAX_JSON_EXTRACTION_MARKDOWN_CHARS + 1);
  let error = scrape_uploaded(
    &oversized_server,
    "page.html",
    "text/markdown",
    oversized.into_bytes(),
    json_format(product_schema()),
  )
  .await
  .expect_err("oversized input aborts");
  assert!(matches!(error, ScrapeFailure::JsonContentTooLarge { .. }));
  assert_eq!(oversized_server.request_count(), 0);

  // Exactly at the cap is accepted and sent to the model.
  let boundary_server = MockServer::start(vec![MockResponse::json(
    200,
    completion("{\"title\":\"Widget\",\"price\":9}"),
  )])
  .await;
  let at_cap = "A".repeat(firecrawl_llm::MAX_JSON_EXTRACTION_MARKDOWN_CHARS);
  let document = scrape_uploaded(
    &boundary_server,
    "page.html",
    "text/markdown",
    at_cap.into_bytes(),
    json_format(product_schema()),
  )
  .await
  .expect("at cap accepted");
  assert_eq!(document.json, Some(json!({"title": "Widget", "price": 9})));
  assert_eq!(boundary_server.request_count(), 1);
  // The context-window trimming warning is merged into document.warning.
  let warning = document.warning.unwrap_or_default();
  assert!(
    warning.contains("would have used more tokens (182858+)"),
    "{warning}"
  );
  assert!(warning.contains("maximum we allow (102400)"), "{warning}");
}

#[tokio::test]
async fn public_scrape_timeout_propagates_and_return_partial_preserves_markdown() {
  let slow = || {
    MockResponse::delayed(
      200,
      completion("{\"title\":\"Widget\",\"price\":9}"),
      Duration::from_millis(800),
    )
  };

  // Default timeout behavior: the scrape fails with SCRAPE_TIMEOUT.
  let server = MockServer::start(vec![slow()]).await;
  let started = tokio::time::Instant::now();
  let options = ScrapeOptions {
    timeout: Some(250),
    ..json_format(product_schema())
  };
  let error = scrape_html(&server, PRODUCT_HTML, options)
    .await
    .expect_err("timeout fails the scrape");
  assert!(matches!(error, ScrapeFailure::Timeout { .. }));
  assert!(
    started.elapsed() < Duration::from_millis(500),
    "scrape waited for the slow model instead of its deadline: {:?}",
    started.elapsed()
  );
  assert_eq!(server.request_count(), 1);

  // timeoutBehavior: "return-partial" keeps markdown and warns about json.
  let server = MockServer::start(vec![slow()]).await;
  let options = ScrapeOptions {
    timeout: Some(250),
    timeout_behavior: Some(TimeoutBehavior::ReturnPartial),
    ..json_format(product_schema())
  };
  let document = scrape_html(&server, PRODUCT_HTML, options)
    .await
    .expect("partial result");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Widget")),
    "markdown: {:?}",
    document.markdown
  );
  assert!(document.json.is_none());
  assert_eq!(document.metadata.partial, Some(true));
  assert_eq!(
    document.metadata.timed_out_formats,
    Some(vec!["json".to_string()])
  );
  assert!(
    document.warning.as_deref().is_some_and(
      |warning| warning.contains("Partial result returned: timed out while generating json.")
    ),
    "warning: {:?}",
    document.warning
  );
}

#[tokio::test]
async fn public_scrape_query_handles_valid_empty_and_invalid_model_output() {
  let html = "<html><body><main><p>The price is 42 dollars.</p></main></body></html>";
  let freeform = || ScrapeOptions {
    formats: vec![
      Format::markdown(),
      Format::Question {
        question: "What is the price?".to_string(),
      },
    ],
    ..ScrapeOptions::default()
  };

  let server = MockServer::start(vec![
    MockResponse::json(200, completion("42 dollars")),
    MockResponse::json(200, completion("")),
    MockResponse::json(200, "not a chat completion".to_string()),
  ])
  .await;

  let document = scrape_html(&server, html, freeform())
    .await
    .expect("valid query");
  assert_eq!(document.answer.as_deref(), Some("42 dollars"));
  assert!(
    document.warning.is_none(),
    "warning: {:?}",
    document.warning
  );
  let prompt = server.requests()[0].prompt();
  assert!(
    prompt.contains("<query>What is the price?</query>"),
    "{prompt}"
  );
  assert!(
    prompt.contains("<page url=\"https://parse.firecrawl.dev/uploads/page.html\">"),
    "{prompt}"
  );
  assert!(prompt.contains("The price is 42 dollars."), "{prompt}");

  // Empty model text is returned as an empty answer, not a failure.
  let document = scrape_html(&server, html, freeform())
    .await
    .expect("empty query answer");
  assert_eq!(document.answer.as_deref(), Some(""));
  assert!(
    document.warning.is_none(),
    "warning: {:?}",
    document.warning
  );

  // Malformed completion is a model failure -> warning, no answer field.
  let document = scrape_html(&server, html, freeform())
    .await
    .expect("invalid model output warns");
  assert!(document.answer.is_none());
  assert!(
    document
      .warning
      .as_deref()
      .is_some_and(|warning| warning.contains("Query generation failed after all models.")),
    "warning: {:?}",
    document.warning
  );
  assert_eq!(server.request_count(), 3);

  // directQuote validation policy through the legacy query format.
  let direct_quote = || ScrapeOptions {
    formats: vec![
      Format::markdown(),
      Format::Query {
        prompt: "What is the price?".to_string(),
        mode: QueryMode::DirectQuote,
      },
    ],
    ..ScrapeOptions::default()
  };
  let server = MockServer::start(vec![
    MockResponse::json(200, completion("[0]")),
    MockResponse::json(200, completion("[]")),
    MockResponse::json(200, completion("not json")),
  ])
  .await;

  let document = scrape_html(&server, html, direct_quote())
    .await
    .expect("direct quote valid");
  let answer = document.answer.unwrap_or_default();
  assert!(answer.contains("42 dollars"), "{answer}");
  assert!(
    document.warning.is_none(),
    "warning: {:?}",
    document.warning
  );

  let document = scrape_html(&server, html, direct_quote())
    .await
    .expect("direct quote empty indices");
  assert_eq!(document.answer.as_deref(), Some(""));
  assert!(
    document.warning.is_none(),
    "warning: {:?}",
    document.warning
  );

  let document = scrape_html(&server, html, direct_quote())
    .await
    .expect("direct quote invalid output");
  assert!(document.answer.is_none());
  assert!(
    document
      .warning
      .as_deref()
      .is_some_and(|warning| warning.contains("Query generation failed after all models.")),
    "warning: {:?}",
    document.warning
  );
  assert_eq!(server.request_count(), 3);
}
