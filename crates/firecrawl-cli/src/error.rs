//! The CLI's error taxonomy. `main` renders every variant as
//! `error: <message>` on stderr and exits with status 1.

/// Every failure the CLI reports to the user.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
  /// A transport-level failure (connection refused, DNS, timeout).
  #[error("request failed: {0}")]
  Request(#[from] reqwest::Error),

  /// A filesystem failure while writing crawl output.
  #[error("io error: {0}")]
  Io(#[from] std::io::Error),

  /// A (de)serialization failure.
  #[error("json error: {0}")]
  Json(#[from] serde_json::Error),

  /// A URL that cannot be used, such as an `--api-url` without a host.
  #[error("invalid URL {0:?}")]
  InvalidUrl(String),

  /// A response envelope that does not match the API contract.
  #[error("invalid response: {0}")]
  InvalidResponse(String),

  /// The API answered with an error envelope or a non-success status.
  #[error("api request failed with HTTP {status}: {message}")]
  Api { status: u16, message: String },

  /// A `--format` entry that is not one of the CLI's supported formats.
  #[error(
    "unknown format {0:?}; expected one of markdown, html, rawHtml, rawBase64, links, images, summary"
  )]
  UnknownFormat(String),

  /// The scrape option refinements rejected the mapped arguments.
  #[error("{0}")]
  InvalidOptions(String),

  /// `--markdown` was asked for but the document carries none.
  #[error("the scrape returned no markdown; request it with --format markdown")]
  MissingMarkdown,

  /// A crawl ended in the `failed` or `cancelled` state.
  #[error("crawl {status}: {message}")]
  CrawlEnded { status: String, message: String },
}
