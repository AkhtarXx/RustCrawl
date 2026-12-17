//! `firecrawl-mcp`: the Firecrawl MCP server over stdio.
//!
//! Ported from the npm `firecrawl-mcp` package
//! (<https://github.com/firecrawl/firecrawl-mcp-server>), which
//! `firecrawl-local mcp` runs through `npx` (see `apps/local/README.md` in the
//! original repo): an MCP client launches this binary as a child process and
//! the five `firecrawl_*` tools proxy the Firecrawl v2 HTTP API.
//!
//! stdout is reserved for the MCP protocol itself, so every log is written to
//! stderr.
//!
//! Configuration, like the npm server:
//! - `FIRECRAWL_API_URL`: the Firecrawl API base URL; defaults to
//!   `http://127.0.0.1:3002`, where `firecrawl-local serve` and the
//!   self-hosted API listen.
//! - `FIRECRAWL_API_KEY`: optional bearer token, sent when the API requires
//!   authentication.
//! - `RUST_LOG`: tracing filter for the stderr log, defaulting to `info`.

mod client;
mod tools;

use rmcp::{ServiceExt, transport::stdio};
use tracing_subscriber::EnvFilter;

use crate::client::FirecrawlClient;

/// Errors that stop the server before or during an MCP session.
#[derive(Debug, thiserror::Error)]
enum StartupError {
  /// The HTTP client for the Firecrawl API could not be built.
  #[error("failed to build the Firecrawl API HTTP client")]
  HttpClient(#[from] reqwest::Error),
  /// The MCP session never started: the client closed stdin or the transport
  /// failed during the handshake.
  #[error("MCP server startup failed: {0}")]
  Startup(String),
  /// The serving task aborted mid-session.
  #[error("MCP server stopped unexpectedly")]
  Task(#[from] tokio::task::JoinError),
}

#[tokio::main]
async fn main() -> Result<(), StartupError> {
  // stdout carries the MCP protocol: tracing must write to stderr only.
  tracing_subscriber::fmt()
    .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
    .with_writer(std::io::stderr)
    .init();

  let client = FirecrawlClient::from_env()?;
  tracing::info!(
    api_url = client.base_url(),
    "firecrawl-mcp starting; waiting for an MCP client on stdio"
  );

  let service = tools::FirecrawlMcp::new(client);
  let server = service
    .serve(stdio())
    .await
    .map_err(|error| StartupError::Startup(error.to_string()))?;
  tracing::info!("firecrawl-mcp connected; serving firecrawl tools");

  let quit_reason = server.waiting().await?;
  tracing::info!(?quit_reason, "firecrawl-mcp stopped");
  Ok(())
}
