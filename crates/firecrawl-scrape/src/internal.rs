//! Per-job internal options, ported from the `InternalOptions` type in
//! `apps/api/src/scraper/scrapeURL/index.ts`. Self-host relevant fields only:
//! the original also carries cloud-only billing and safe-mode state.

use serde::{Deserialize, Serialize};

use crate::meta::Engine;

/// Options carried alongside [`firecrawl_types::ScrapeOptions`] by every job.
#[derive(Debug, Clone, Default)]
pub struct InternalOptions {
  /// Owning team; self-host uses the test key's team id.
  pub team_id: String,
  /// Parent crawl id when this scrape is part of a crawl or batch.
  pub crawl_id: Option<String>,
  /// Priority passed to the queue.
  pub priority: Option<u32>,
  /// Restrict the waterfall to these engines.
  pub force_engine: Vec<Engine>,
  /// Additional forced engine names, including contributed engines. Combined
  /// with `force_engine` when non-empty (self-host extension for the
  /// string-keyed `forceEngine` of the original).
  pub extra_force_engines: Vec<String>,
  /// Request context profile (`profile` option in the original): engines that
  /// cannot use an authenticated profile are excluded from selection.
  pub profile: Option<String>,
  /// `maxAge`: `None` (unset) allows cache engines; `Some(0)` asks for a
  /// fresh scrape and excludes cache engines.
  pub max_age: Option<u64>,
  /// `minAge`: requesting cached-only data for rawBase64/network fails with
  /// `NoCachedDataError` when set.
  pub min_age: Option<u64>,
  /// `lockdown`: serve only cache-backed engines; never touch the network.
  pub lockdown: bool,
  /// `agentIndexOnly`: serve only from cache-backed engines.
  pub agent_index_only: bool,
  /// `zeroDataRetention`: disable data-retaining side effects for this job.
  /// Mirrors upstream `internalOptions.zeroDataRetention` (and
  /// `ctx.zeroDataRetention`): image file hosting is blocked with a warning,
  /// TLS verification cannot be skipped, and SSL error hints stop suggesting
  /// `skipTlsVerification`.
  pub zero_data_retention: bool,
  /// Anti-bot solver flag (beta).
  pub atsv: bool,
  /// Whether this scrape originated from the parse endpoint.
  pub is_parse: bool,
  /// Whether this scrape is part of a precrawl.
  pub is_pre_crawl: bool,
  /// `ctx.checkRobotsOnScrape === true || ctx.flags?.checkRobotsOnScrape
  /// === true` — the per-scrape robots.txt enforcement opt-in consumed by
  /// [`crate::robots::should_check_robots`].
  pub check_robots: Option<bool>,
  /// The `robotsUserAgent` the per-scrape robots check matches rules for.
  pub robots_user_agent: Option<String>,
  /// The URL as the caller sent it, before normalization.
  pub unnormalized_source_url: Option<String>,
  /// v1 compatibility: original request format for extract/json responses.
  pub v1_original_format: Option<V1OriginalFormat>,
  /// Attributes LLM calls to the feature that asked for the scrape.
  pub llm_function_id: Option<String>,
  /// Per-request JSON grounding override. `None` reads the
  /// `JSON_GROUNDING_*` environment variables (the upstream process config).
  pub json_grounding: Option<crate::json_grounding::JsonGroundingConfig>,
  /// `uploadedFile`: the bytes a `/v2/parse` upload carried in-memory, from
  /// the `uploadedFile` field of `InternalOptions` in `scrapeURL/index.ts`.
  /// When set, the scrape runs the uploaded-file pipeline instead of the
  /// URL waterfall (see [`crate::scrape_uploaded`]).
  pub uploaded_file: Option<UploadedFile>,
}

/// `UploadedParseFileKind` from `controllers/v2/types.ts`: how the parse
/// endpoint classified an uploaded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UploadedFileKind {
  Html,
  Pdf,
  Document,
  Image,
}

impl UploadedFileKind {
  /// The wire spelling of `UploadedParseFileKind`.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Html => "html",
      Self::Pdf => "pdf",
      Self::Document => "document",
      Self::Image => "image",
    }
  }
}

/// `UploadedParseFile` from `controllers/v2/types.ts` — the in-memory
/// `uploadedFile` of `InternalOptions` in `scraper/scrapeURL/index.ts`:
/// `{ buffer, filename, contentType?, kind? }`. The buffer field is named
/// `data` here; it serializes as a JSON byte array.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadedFile {
  /// The original upload's file name (`filename`).
  pub filename: String,
  /// The upload's declared content type (`contentType`).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub content_type: Option<String>,
  /// The kind the parse endpoint classified the file as (`kind`).
  pub kind: UploadedFileKind,
  /// The file bytes (`buffer`).
  pub data: Vec<u8>,
}

/// Which v1 field the response must carry, ported from `v1OriginalFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum V1OriginalFormat {
  Extract,
  Json,
}

impl InternalOptions {
  /// Whether the scrape is a standalone request (not part of a crawl).
  pub fn is_standalone(&self) -> bool {
    self.crawl_id.is_none()
  }

  /// Effective zero-data-retention mode: the explicit `zeroDataRetention`
  /// flag, Safe Mode lockdown, or the cache-only agent index. Upstream reads
  /// `isLockdownOrIndexOnly(meta) || internalOptions.zeroDataRetention ||
  /// ctx.zeroDataRetention` at every ZDR-sensitive point.
  pub fn zero_data_retention_active(&self) -> bool {
    self.zero_data_retention || self.lockdown || self.agent_index_only
  }
}
