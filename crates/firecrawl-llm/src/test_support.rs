//! Deterministic local HTTP fixture server for LLM client/extraction tests.
//!
//! Each accepted connection serves one scripted response; requests are
//! recorded (method, path, headers, body) so tests can assert the translated
//! provider request and count attempts without touching the network.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One scripted provider response.
#[derive(Debug, Clone)]
pub(crate) struct MockResponse {
  pub status: u16,
  pub body: String,
  pub delay: Duration,
}

impl MockResponse {
  pub fn json(status: u16, body: String) -> Self {
    Self {
      status,
      body,
      delay: Duration::ZERO,
    }
  }

  pub fn delayed(status: u16, body: String, delay: Duration) -> Self {
    Self {
      status,
      body,
      delay,
    }
  }
}

/// One recorded HTTP request.
#[derive(Debug, Clone)]
pub(crate) struct RecordedRequest {
  pub method: String,
  pub path: String,
  pub headers: BTreeMap<String, String>,
  pub body: String,
}

impl RecordedRequest {
  pub fn header(&self, name: &str) -> Option<String> {
    self.headers.get(&name.to_ascii_lowercase()).cloned()
  }

  pub fn json_body(&self) -> Option<serde_json::Value> {
    serde_json::from_str(&self.body).ok()
  }
}

/// A local scripted chat-completions provider.
pub(crate) struct MockServer {
  addr: std::net::SocketAddr,
  requests: Arc<Mutex<Vec<RecordedRequest>>>,
  handle: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for MockServer {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("MockServer")
      .field("addr", &self.addr)
      .finish()
  }
}

impl Drop for MockServer {
  fn drop(&mut self) {
    self.handle.abort();
  }
}

impl MockServer {
  pub async fn start(responses: Vec<MockResponse>) -> Self {
    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind local fixture server");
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

  /// `http://127.0.0.1:<port>` (without a `/v1` suffix).
  pub fn base_url(&self) -> String {
    format!("http://{}", self.addr)
  }

  pub fn requests(&self) -> Vec<RecordedRequest> {
    self
      .requests
      .lock()
      .map(|requests| requests.clone())
      .unwrap_or_default()
  }

  pub fn request_count(&self) -> usize {
    self
      .requests
      .lock()
      .map(|requests| requests.len())
      .unwrap_or_default()
  }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
  buffer.windows(4).position(|window| window == b"\r\n\r\n")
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
      Ok(read) => buffer.extend_from_slice(&temp[..read]),
      Err(_) => return,
    }
    if let Some(position) = find_header_end(&buffer) {
      break position;
    }
    if buffer.len() > 8 * 1024 * 1024 {
      return;
    }
  };

  let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
  let mut lines = header_text.split("\r\n");
  let request_line = lines.next().unwrap_or_default();
  let mut parts = request_line.split_whitespace();
  let method = parts.next().unwrap_or_default().to_string();
  let path = parts.next().unwrap_or_default().to_string();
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
      Ok(read) => buffer.extend_from_slice(&temp[..read]),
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
      method,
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
  let reason = match response.status {
    200 => "OK",
    400 => "Bad Request",
    401 => "Unauthorized",
    404 => "Not Found",
    429 => "Too Many Requests",
    500 => "Internal Server Error",
    503 => "Service Unavailable",
    _ => "Status",
  };
  let wire = format!(
    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
    response.status,
    reason,
    response.body.len(),
    response.body
  );
  let _ = stream.write_all(wire.as_bytes()).await;
  let _ = stream.shutdown().await;
}
