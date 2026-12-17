//! HTTP client for the Firecrawl v2 API, the transport behind every MCP tool.
//!
//! Ported from the request layer of the npm `firecrawl-mcp` server
//! (<https://github.com/firecrawl/firecrawl-mcp-server>): one shared client,
//! an optional bearer token from `FIRECRAWL_API_KEY`, and the API base URL
//! from `FIRECRAWL_API_URL`.

use serde_json::Value;

/// The Firecrawl API base URL used when `FIRECRAWL_API_URL` is unset: the
/// port the self-hosted API and `firecrawl-local serve` listen on.
pub const DEFAULT_API_URL: &str = "http://127.0.0.1:3002";

/// One completed Firecrawl API round trip: the raw response body (the API
/// answers JSON) and the HTTP status it arrived with.
#[derive(Debug)]
pub struct ApiResponse {
  status: reqwest::StatusCode,
  body: String,
}

impl ApiResponse {
  /// Whether the API accepted the call (any 2xx).
  pub fn ok(&self) -> bool {
    self.status.is_success()
  }

  /// The raw JSON body of a successful call.
  pub fn into_body(self) -> String {
    self.body
  }

  /// The content to surface for a failed call: the API's own error payload
  /// when it sent one, otherwise the status line.
  pub fn into_error_text(self) -> String {
    if self.body.trim().is_empty() {
      format!("Firecrawl API returned {}", self.status)
    } else {
      self.body
    }
  }
}

/// A client for the Firecrawl v2 HTTP API.
#[derive(Debug, Clone)]
pub struct FirecrawlClient {
  http: reqwest::Client,
  /// API base URL without a trailing slash; tool paths are appended to it.
  base_url: String,
  /// Bearer token sent on every request when the API requires one.
  api_key: Option<String>,
}

impl FirecrawlClient {
  /// Builds a client for `base_url`, sending `api_key` as a bearer token on
  /// every request when it is set.
  pub fn new(base_url: String, api_key: Option<String>) -> Result<Self, reqwest::Error> {
    Ok(Self {
      http: reqwest::Client::builder()
        .user_agent(concat!("firecrawl-mcp/", env!("CARGO_PKG_VERSION")))
        .build()?,
      base_url: base_url.trim_end_matches('/').to_string(),
      api_key: api_key.map(|key| key.trim().to_string()),
    })
  }

  /// Reads `FIRECRAWL_API_URL` and `FIRECRAWL_API_KEY`; unset or blank values
  /// count as absent, as the npm server treats them.
  pub fn from_env() -> Result<Self, reqwest::Error> {
    let base_url =
      env_non_blank("FIRECRAWL_API_URL").unwrap_or_else(|| DEFAULT_API_URL.to_string());
    let api_key = env_non_blank("FIRECRAWL_API_KEY");
    Self::new(base_url, api_key)
  }

  /// The API base URL in use.
  pub fn base_url(&self) -> &str {
    &self.base_url
  }

  /// `POST path` with a JSON body, returning the raw response.
  pub async fn post_json(&self, path: &str, body: &Value) -> Result<ApiResponse, reqwest::Error> {
    self.send(self.http.post(self.url(path)).json(body)).await
  }

  /// `GET path`, returning the raw response.
  pub async fn get(&self, path: &str) -> Result<ApiResponse, reqwest::Error> {
    self.send(self.http.get(self.url(path))).await
  }

  fn url(&self, path: &str) -> String {
    format!("{}{path}", self.base_url)
  }

  async fn send(&self, builder: reqwest::RequestBuilder) -> Result<ApiResponse, reqwest::Error> {
    let builder = match &self.api_key {
      Some(key) => builder.bearer_auth(key),
      None => builder,
    };
    // No client-side timeout: like the npm server, long scrapes and crawl
    // status polls may take as long as the API's own timeouts allow.
    let response = builder.send().await?;
    let status = response.status();
    let body = response.text().await?;
    Ok(ApiResponse { status, body })
  }
}

/// An environment variable's trimmed value, or `None` when unset or blank.
fn env_non_blank(key: &str) -> Option<String> {
  std::env::var(key).ok().and_then(|value| {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
  })
}
