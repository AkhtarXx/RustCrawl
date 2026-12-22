//! Shared types for the Firecrawl Rust port: configuration, the scrape error
//! taxonomy, request/response shapes and URL handling.
//!
//! Ports `apps/api/src/config.ts`, `lib/error.ts`,
//! `scraper/scrapeURL/error.ts` and `controllers/v2/types.ts`.

pub mod admission;
pub mod agent_interop;
pub mod config;
pub mod document;
pub mod error;
pub mod error_transport;
pub mod jsnum;
pub mod net;
pub mod options;
pub mod request_context;
pub mod url;

pub use config::Config;
pub use document::{Document, DocumentMetadata, ProxyUsed};
pub use error::{ErrorCode, ScrapeFailure};
pub use options::ScrapeOptions;
