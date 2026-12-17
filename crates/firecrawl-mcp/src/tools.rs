//! The five Firecrawl MCP tools, ported from the npm `firecrawl-mcp` server
//! (<https://github.com/firecrawl/firecrawl-mcp-server>) and bound to the
//! Firecrawl v2 HTTP API routes of `apps/api/src/controllers/v2/types.ts`:
//!
//! | Tool                    | Route                  |
//! |-------------------------|------------------------|
//! | `firecrawl_scrape`      | `POST /v2/scrape`      |
//! | `firecrawl_search`      | `POST /v2/search`      |
//! | `firecrawl_crawl`       | `POST /v2/crawl`       |
//! | `firecrawl_crawl_status`| `GET /v2/crawl/{id}`   |
//! | `firecrawl_map`         | `POST /v2/map`         |
//!
//! Every tool returns the API's raw JSON as a single text content block, like
//! the npm server does. API failures (non-2xx, unreachable API) become
//! tool-level errors whose content is the API's own error payload; invalid
//! arguments are rejected before the request is sent.

use rmcp::{
  ErrorData as McpError, ServerHandler,
  handler::server::wrapper::Parameters,
  model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
  schemars::JsonSchema,
  tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::client::{ApiResponse, FirecrawlClient};

/// Input of `firecrawl_scrape`, mirroring the npm server's scrape options and
/// the flat shape of `scrapeRequestSchema` (`controllers/v2/types.ts`).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ScrapeArgs {
  /// The URL to scrape, with or without a protocol: "example.com" becomes
  /// "http://example.com".
  url: String,
  /// Output formats to request, e.g. ["markdown", "html", "rawHtml", "links",
  /// "screenshot"]. Defaults to ["markdown"] on the API side.
  formats: Option<Vec<String>>,
  /// Only extract the main content, dropping navigation, ads and footers.
  only_main_content: Option<bool>,
  /// Only extract content inside these CSS selectors.
  include_tags: Option<Vec<String>>,
  /// Remove content inside these CSS selectors.
  exclude_tags: Option<Vec<String>>,
  /// Maximum time in milliseconds the scrape may take.
  timeout: Option<u64>,
  /// Milliseconds to wait after load before scraping.
  wait_for: Option<u64>,
  /// Scrape as if from a mobile device.
  mobile: Option<bool>,
}

/// Input of `firecrawl_search`, from `searchRequestSchema`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct SearchArgs {
  /// The search query.
  query: String,
  /// Maximum number of results to return.
  limit: Option<u32>,
}

/// Input of `firecrawl_crawl`, from `crawlRequestSchema`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CrawlArgs {
  /// The start URL of the crawl.
  url: String,
  /// Maximum number of pages to crawl.
  limit: Option<u32>,
  /// Maximum link depth to follow away from the start URL; the v2 API calls
  /// this field `maxDiscoveryDepth`.
  max_depth: Option<u32>,
}

/// Input of `firecrawl_crawl_status`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CrawlStatusArgs {
  /// The crawl job id returned by `firecrawl_crawl`.
  job_id: String,
}

/// Input of `firecrawl_map`, from `mapRequestSchema`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct MapArgs {
  /// The base URL of the site to map.
  url: String,
  /// Only include URLs containing this text.
  search: Option<String>,
  /// Maximum number of URLs to return.
  limit: Option<u32>,
}

/// Insert `field` only when the caller provided a value, so the request body
/// carries exactly the options the tool call set, like the npm server.
fn set_opt<T: serde::Serialize>(body: &mut Map<String, Value>, field: &str, value: &Option<T>) {
  if let Some(value) = value {
    // Serializing plain option values cannot fail; Null is the total-function
    // fallback for the impossible path.
    body.insert(
      field.to_string(),
      serde_json::to_value(value).unwrap_or(Value::Null),
    );
  }
}

/// The `POST /v2/scrape` body: the URL validated by the v2 API's own schema
/// (`firecrawl_types::url::validate_request_url`) plus the provided options.
fn scrape_request(args: &ScrapeArgs) -> Result<Value, String> {
  let mut body = Map::new();
  body.insert(
    "url".into(),
    Value::String(firecrawl_types::url::validate_request_url(&args.url)?),
  );
  set_opt(&mut body, "formats", &args.formats);
  set_opt(&mut body, "onlyMainContent", &args.only_main_content);
  set_opt(&mut body, "includeTags", &args.include_tags);
  set_opt(&mut body, "excludeTags", &args.exclude_tags);
  set_opt(&mut body, "timeout", &args.timeout);
  set_opt(&mut body, "waitFor", &args.wait_for);
  set_opt(&mut body, "mobile", &args.mobile);
  Ok(Value::Object(body))
}

/// The `POST /v2/search` body.
fn search_request(args: &SearchArgs) -> Result<Value, String> {
  let query = args.query.trim();
  if query.is_empty() {
    return Err("query must not be empty".to_string());
  }
  let mut body = Map::new();
  body.insert("query".into(), Value::String(query.to_string()));
  set_opt(&mut body, "limit", &args.limit);
  Ok(Value::Object(body))
}

/// The `POST /v2/crawl` body. `maxDepth` is the npm server's tool-input
/// name; the v2 wire field is `maxDiscoveryDepth` (`crawlerOptions` in
/// `controllers/v2/types.ts`), so the proxy translates between the two.
fn crawl_request(args: &CrawlArgs) -> Result<Value, String> {
  let mut body = Map::new();
  body.insert(
    "url".into(),
    Value::String(firecrawl_types::url::validate_request_url(&args.url)?),
  );
  set_opt(&mut body, "limit", &args.limit);
  set_opt(&mut body, "maxDiscoveryDepth", &args.max_depth);
  Ok(Value::Object(body))
}

/// The path of the crawl-status request: `GET /v2/crawl/{id}`. Job ids are
/// opaque tokens, so anything that could escape the path is rejected.
fn crawl_status_path(args: &CrawlStatusArgs) -> Result<String, String> {
  let job_id = args.job_id.trim();
  if job_id.is_empty() {
    return Err("jobId must not be empty".to_string());
  }
  let valid = job_id
    .chars()
    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
  if !valid {
    return Err("jobId must contain only letters, digits, '-', '_' and '.'".to_string());
  }
  Ok(format!("/v2/crawl/{job_id}"))
}

/// The `POST /v2/map` body.
fn map_request(args: &MapArgs) -> Result<Value, String> {
  let mut body = Map::new();
  body.insert(
    "url".into(),
    Value::String(firecrawl_types::url::validate_request_url(&args.url)?),
  );
  set_opt(&mut body, "search", &args.search);
  set_opt(&mut body, "limit", &args.limit);
  Ok(Value::Object(body))
}

/// The invalid-arguments protocol error carrying the validation message.
fn invalid_params(message: String) -> McpError {
  McpError::invalid_params(message, None)
}

/// Wrap one Firecrawl API round trip as a tool result: 2xx bodies pass through
/// verbatim as JSON text, anything else becomes a tool-level error with the
/// API's error payload, like the npm server's isError responses.
fn to_tool_result(
  response: Result<ApiResponse, reqwest::Error>,
) -> Result<CallToolResult, McpError> {
  match response {
    Ok(response) if response.ok() => Ok(CallToolResult::success(vec![ContentBlock::text(
      response.into_body(),
    )])),
    Ok(response) => Ok(CallToolResult::error(vec![ContentBlock::text(
      response.into_error_text(),
    )])),
    Err(error) => {
      tracing::warn!(%error, "Firecrawl API request failed");
      Ok(CallToolResult::error(vec![ContentBlock::text(format!(
        "Firecrawl API request failed: {error}"
      ))]))
    }
  }
}

/// The MCP server: the five `firecrawl_*` tools proxying the Firecrawl v2 API
/// through a shared [`FirecrawlClient`].
#[derive(Clone)]
pub(crate) struct FirecrawlMcp {
  client: FirecrawlClient,
}

impl std::fmt::Debug for FirecrawlMcp {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("FirecrawlMcp")
      .field("client", &self.client)
      .finish()
  }
}

#[tool_router]
impl FirecrawlMcp {
  /// Wraps a Firecrawl API client in the MCP tool surface.
  pub(crate) fn new(client: FirecrawlClient) -> Self {
    Self { client }
  }

  /// POST `path` with `body`, wrapping the API response as a tool result.
  async fn post_tool_result(&self, path: &str, body: &Value) -> Result<CallToolResult, McpError> {
    to_tool_result(self.client.post_json(path, body).await)
  }

  #[tool(
    description = "Scrape a single URL and return the Firecrawl API's JSON response (markdown by default)"
  )]
  async fn firecrawl_scrape(
    &self,
    Parameters(args): Parameters<ScrapeArgs>,
  ) -> Result<CallToolResult, McpError> {
    let body = scrape_request(&args).map_err(invalid_params)?;
    self.post_tool_result("/v2/scrape", &body).await
  }

  #[tool(
    description = "Search the web and return the Firecrawl API's JSON response with ranked results"
  )]
  async fn firecrawl_search(
    &self,
    Parameters(args): Parameters<SearchArgs>,
  ) -> Result<CallToolResult, McpError> {
    let body = search_request(&args).map_err(invalid_params)?;
    self.post_tool_result("/v2/search", &body).await
  }

  #[tool(
    description = "Start a website crawl and return its job id; follow up with firecrawl_crawl_status"
  )]
  async fn firecrawl_crawl(
    &self,
    Parameters(args): Parameters<CrawlArgs>,
  ) -> Result<CallToolResult, McpError> {
    let body = crawl_request(&args).map_err(invalid_params)?;
    self.post_tool_result("/v2/crawl", &body).await
  }

  #[tool(description = "Check the status and results of a crawl job by its id")]
  async fn firecrawl_crawl_status(
    &self,
    Parameters(args): Parameters<CrawlStatusArgs>,
  ) -> Result<CallToolResult, McpError> {
    let path = crawl_status_path(&args).map_err(invalid_params)?;
    to_tool_result(self.client.get(&path).await)
  }

  #[tool(
    description = "Discover the URLs of a website without scraping them, returning the Firecrawl API's JSON response"
  )]
  async fn firecrawl_map(
    &self,
    Parameters(args): Parameters<MapArgs>,
  ) -> Result<CallToolResult, McpError> {
    let body = map_request(&args).map_err(invalid_params)?;
    self.post_tool_result("/v2/map", &body).await
  }
}

#[tool_handler]
impl ServerHandler for FirecrawlMcp {
  fn get_info(&self) -> ServerConfig {
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
      .with_server_info(Implementation::new(
        "firecrawl-mcp",
        env!("CARGO_PKG_VERSION"),
      ))
      .with_instructions(
        "Firecrawl tools: firecrawl_scrape reads one URL as markdown; \
       firecrawl_search queries the web; firecrawl_crawl starts a site crawl \
       and returns its job id; firecrawl_crawl_status checks that job; \
       firecrawl_map lists a site's URLs."
          .to_string(),
      )
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn scrape_request_sends_the_v2_wire_fields() {
    let request = serde_json::from_value::<ScrapeArgs>(json!({
      "url": "example.com",
      "formats": ["markdown", "html"],
      "onlyMainContent": false,
      "includeTags": ["article"],
      "excludeTags": ["nav"],
      "timeout": 30_000,
      "waitFor": 500,
      "mobile": true
    }))
    .map_err(|error| error.to_string())
    .and_then(|args| scrape_request(&args));

    assert_eq!(
      request,
      Ok(json!({
        "url": "http://example.com",
        "formats": ["markdown", "html"],
        "onlyMainContent": false,
        "includeTags": ["article"],
        "excludeTags": ["nav"],
        "timeout": 30_000,
        "waitFor": 500,
        "mobile": true
      }))
    );
  }

  #[test]
  fn scrape_request_omits_unset_options() {
    let request = serde_json::from_value::<ScrapeArgs>(json!({"url": "https://example.com"}))
      .map_err(|error| error.to_string())
      .and_then(|args| scrape_request(&args));

    assert_eq!(request, Ok(json!({"url": "https://example.com"})));
  }

  #[test]
  fn scrape_request_rejects_invalid_urls() {
    let request = serde_json::from_value::<ScrapeArgs>(json!({"url": "not a url"}))
      .map_err(|error| error.to_string())
      .and_then(|args| scrape_request(&args));

    assert_eq!(request, Err("Invalid URL".to_string()));
  }

  #[test]
  fn search_request_maps_query_and_limit() {
    let request = serde_json::from_value::<SearchArgs>(json!({
      "query": "remote work",
      "limit": 5
    }))
    .map_err(|error| error.to_string())
    .and_then(|args| search_request(&args));

    assert_eq!(request, Ok(json!({"query": "remote work", "limit": 5})));
  }

  #[test]
  fn search_request_rejects_empty_queries() {
    let request = serde_json::from_value::<SearchArgs>(json!({"query": "  "}))
      .map_err(|error| error.to_string())
      .and_then(|args| search_request(&args));

    assert_eq!(request, Err("query must not be empty".to_string()));
  }

  #[test]
  fn crawl_request_maps_max_depth_to_max_discovery_depth() {
    let request = serde_json::from_value::<CrawlArgs>(json!({
      "url": "https://example.com",
      "limit": 100,
      "maxDepth": 2
    }))
    .map_err(|error| error.to_string())
    .and_then(|args| crawl_request(&args));

    assert_eq!(
      request,
      Ok(json!({
        "url": "https://example.com",
        "limit": 100,
        "maxDiscoveryDepth": 2
      }))
    );
  }

  #[test]
  fn crawl_status_path_builds_from_a_job_id() {
    let path = serde_json::from_value::<CrawlStatusArgs>(json!({
      "jobId": "6bce2c1c-6cd7-4b41-8e8f-6b2e1e26e9a3"
    }))
    .map_err(|error| error.to_string())
    .and_then(|args| crawl_status_path(&args));

    assert_eq!(
      path,
      Ok("/v2/crawl/6bce2c1c-6cd7-4b41-8e8f-6b2e1e26e9a3".to_string())
    );
  }

  #[test]
  fn crawl_status_path_rejects_traversal_characters() {
    let path = serde_json::from_value::<CrawlStatusArgs>(json!({
      "jobId": "../v1/crawl/other"
    }))
    .map_err(|error| error.to_string())
    .and_then(|args| crawl_status_path(&args));

    assert_eq!(
      path,
      Err("jobId must contain only letters, digits, '-', '_' and '.'".to_string())
    );
  }

  #[test]
  fn map_request_maps_search_and_limit() {
    let request = serde_json::from_value::<MapArgs>(json!({
      "url": "example.com",
      "search": "docs",
      "limit": 20
    }))
    .map_err(|error| error.to_string())
    .and_then(|args| map_request(&args));

    assert_eq!(
      request,
      Ok(json!({"url": "http://example.com", "search": "docs", "limit": 20}))
    );
  }
}
