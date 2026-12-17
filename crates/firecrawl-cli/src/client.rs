//! Thin HTTP client for the Firecrawl v2 API.
//!
//! Ported from the request layer of `apps/rust-sdk/src/client.rs`: one shared
//! `reqwest::Client`, a Bearer token that is omitted entirely when no key is
//! configured, and error envelopes of the shape
//! `{"success": false, "code": ..., "error": ...}` turned into
//! [`CliError::Api`](crate::error::CliError::Api).

use reqwest::{Method, StatusCode};
use serde_json::Value;

use crate::error::CliError;

/// The version prefix every API route lives under.
const API_VERSION: &str = "/v2";

/// A configured client for one Firecrawl API endpoint.
#[derive(Debug)]
pub struct FirecrawlClient {
  client: reqwest::Client,
  api_url: String,
  api_key: Option<String>,
}

impl FirecrawlClient {
  /// Builds a client for `api_url`, sending `api_key` as a Bearer token
  /// whenever it is set to a non-empty string.
  pub fn new(api_url: &str, api_key: Option<&str>) -> Result<Self, CliError> {
    let api_url = api_url.trim_end_matches('/');
    let parsed =
      reqwest::Url::parse(api_url).map_err(|_| CliError::InvalidUrl(api_url.to_string()))?;
    if parsed.host_str().is_none() {
      return Err(CliError::InvalidUrl(api_url.to_string()));
    }

    Ok(Self {
      client: reqwest::Client::builder().build()?,
      api_url: api_url.to_string(),
      api_key: api_key
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string),
    })
  }

  /// The full URL for an API path such as `/scrape`.
  pub fn url(&self, path: &str) -> String {
    format!("{}{}{}", self.api_url, API_VERSION, path)
  }

  /// Sends a `GET` to an API path and returns the parsed response body.
  pub async fn get_json(&self, path: &str) -> Result<Value, CliError> {
    self.request_json(Method::GET, self.url(path), None).await
  }

  /// Sends a JSON `POST` to an API path and returns the parsed body.
  pub async fn post_json(&self, path: &str, body: &Value) -> Result<Value, CliError> {
    self
      .request_json(Method::POST, self.url(path), Some(body))
      .await
  }

  /// Follows a pagination `next` URL, pinned to the API's origin so a hostile
  /// or buggy response can never point the CLI at another server. Ported from
  /// the SDK's `pin_to_api_origin`.
  pub async fn get_next_page(&self, next: &str) -> Result<Value, CliError> {
    self
      .request_json(Method::GET, pin_to_origin(&self.api_url, next)?, None)
      .await
  }

  /// Sends one request and checks the response envelope, returning the body
  /// for every success and an error for non-success statuses, transport
  /// failures and `{"success": false}` envelopes alike.
  async fn request_json(
    &self,
    method: Method,
    url: String,
    body: Option<&Value>,
  ) -> Result<Value, CliError> {
    let mut request = self.client.request(method, url);
    if let Some(api_key) = self.api_key.as_deref() {
      request = request.bearer_auth(api_key);
    }
    if let Some(body) = body {
      request = request.json(body);
    }

    let response = request.send().await?;
    let status = response.status();
    let text = response.text().await?;
    let value: Value = serde_json::from_str(&text).map_err(|_| CliError::Api {
      status: status.as_u16(),
      message: fallback_message(status, &text),
    })?;

    if !status.is_success() || value.get("success").and_then(Value::as_bool) == Some(false) {
      return Err(api_error(status, &value));
    }
    Ok(value)
  }
}

/// Pins `next` (absolute, relative or protocol-relative) onto the API origin,
/// keeping only its path and query.
fn pin_to_origin(api_url: &str, next: &str) -> Result<String, CliError> {
  let mut pinned = reqwest::Url::parse(&format!("{api_url}/"))
    .ok()
    .filter(|url| url.host_str().is_some())
    .ok_or_else(|| CliError::InvalidUrl(api_url.to_string()))?;
  let resolved = pinned
    .join(next)
    .map_err(|_| CliError::InvalidUrl(next.to_string()))?;
  pinned.set_path(resolved.path());
  pinned.set_query(resolved.query());
  Ok(pinned.to_string())
}

/// Builds the error for an API error envelope, preferring its `error` field
/// and prefixing the stable `code` when the server sends one.
fn api_error(status: StatusCode, value: &Value) -> CliError {
  let message = value
    .get("error")
    .and_then(Value::as_str)
    .map(|error| error.to_string())
    .unwrap_or_else(|| fallback_message(status, &value.to_string()));
  let message = match value.get("code").and_then(Value::as_str) {
    Some(code) => format!("{code}: {message}"),
    None => message,
  };
  CliError::Api {
    status: status.as_u16(),
    message,
  }
}

/// A short human-readable message for bodies that carry no JSON error field.
fn fallback_message(status: StatusCode, text: &str) -> String {
  let trimmed = text.trim();
  let message = if trimmed.is_empty() {
    status.canonical_reason().unwrap_or("unknown error")
  } else {
    trimmed
  };
  message.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn url_building_trims_trailing_slashes() -> Result<(), CliError> {
    let client = FirecrawlClient::new("http://127.0.0.1:3002/", None::<&str>)?;
    assert_eq!(client.url("/scrape"), "http://127.0.0.1:3002/v2/scrape");
    assert_eq!(
      client.url("/crawl/some-id"),
      "http://127.0.0.1:3002/v2/crawl/some-id"
    );
    Ok(())
  }

  #[test]
  fn blank_api_keys_are_omitted() -> Result<(), CliError> {
    let client = FirecrawlClient::new("http://127.0.0.1:3002", Some("   "))?;
    assert_eq!(client.api_key, None);
    let client = FirecrawlClient::new("http://127.0.0.1:3002", Some("fc-key"))?;
    assert_eq!(client.api_key, Some("fc-key".to_string()));
    Ok(())
  }

  #[test]
  fn urls_without_hosts_are_rejected() {
    assert!(matches!(
      FirecrawlClient::new("not-a-url", None::<&str>),
      Err(CliError::InvalidUrl(_))
    ));
  }

  #[test]
  fn pin_to_origin_never_leaves_the_api_host() -> Result<(), CliError> {
    let pinned = pin_to_origin(
      "http://127.0.0.1:3002",
      "https://evil.example/v2/crawl/abc?skip=10",
    )?;
    assert_eq!(pinned, "http://127.0.0.1:3002/v2/crawl/abc?skip=10");

    let pinned = pin_to_origin("http://127.0.0.1:3002", "/v2/crawl/abc")?;
    assert_eq!(pinned, "http://127.0.0.1:3002/v2/crawl/abc");
    Ok(())
  }

  #[test]
  fn error_envelopes_render_with_code_and_message() -> Result<(), CliError> {
    let value: Value =
      serde_json::from_str(r#"{"success": false, "code": "BAD_REQUEST", "error": "boom"}"#)?;
    let error = api_error(StatusCode::BAD_REQUEST, &value);
    assert_eq!(
      error.to_string(),
      "api request failed with HTTP 400: BAD_REQUEST: boom"
    );
    Ok(())
  }

  #[test]
  fn non_json_bodies_fall_back_to_the_status_reason() {
    assert_eq!(
      fallback_message(StatusCode::BAD_GATEWAY, "   "),
      "Bad Gateway"
    );
    assert_eq!(
      fallback_message(StatusCode::BAD_GATEWAY, "<html>oops</html>"),
      "<html>oops</html>"
    );
  }
}
