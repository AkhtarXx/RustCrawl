//! Response envelope types, ported field-for-field from
//! `apps/api/src/controllers/v2/types.ts` (the `ErrorResponse`,
//! `ScrapeResponse`, `CrawlResponse`, `BatchScrapeResponse`, `MapResponse`,
//! `CrawlStatusResponse`, `OngoingCrawlsResponse`, `CrawlErrorsResponse`,
//! `ConcurrencyCheckResponse` unions, lines ~1121-1300). The SDKs depend on
//! these exact JSON key names, so every field keeps the original spelling —
//! including the mixed `sponsor_status`/`retry_after_seconds` (snake case)
//! next to `jobId`/`invalidURLs` (camel case) in the original type.
//!
//! Envelopes use [`firecrawl_types::document::True`]/[`False`], which
//! serialize as the JSON literals `true`/`false`, and every optional field
//! skips serialization when unset, matching the original's `undefined`
//! omission.

use std::fmt;

use firecrawl_types::Document;
use firecrawl_types::document::{False, True};
use serde::Serialize;

/// The API error body, ported from `ErrorResponse` in `controllers/v2/types.ts`.
/// Serialized as `{"success":false,"code":...,"error":...,...}` with every
/// optional field omitted when absent.
pub struct ErrorResponse {
  pub success: False,
  pub code: Option<String>,
  pub error: String,
  pub details: Option<serde_json::Value>,
  pub sponsor_status: Option<String>,
  pub login_url: Option<String>,
  pub replacement: Option<String>,
  pub documentation_url: Option<String>,
  pub retry_after_seconds: Option<u64>,
  pub job_id: Option<String>,
}

impl fmt::Debug for ErrorResponse {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("ErrorResponse")
      .field("code", &self.code)
      .field("error", &self.error)
      .field("job_id", &self.job_id)
      .finish()
  }
}

impl ErrorResponse {
  /// The minimal body most refusals use: success false plus a message.
  pub fn plain(error: impl Into<String>) -> Self {
    Self {
      success: False,
      code: None,
      error: error.into(),
      details: None,
      sponsor_status: None,
      login_url: None,
      replacement: None,
      documentation_url: None,
      retry_after_seconds: None,
      job_id: None,
    }
  }
}

/// Serializes exactly as `{"success":false,"code":...,"error":...}` with the
/// original's key spellings (`sponsor_status`, `login_url`, `replacement`,
/// `documentation_url`, `retry_after_seconds`, `jobId`).
impl Serialize for ErrorResponse {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Wire<'a> {
      success: False,
      #[serde(skip_serializing_if = "Option::is_none")]
      code: Option<&'a String>,
      error: &'a str,
      #[serde(skip_serializing_if = "Option::is_none")]
      details: Option<&'a serde_json::Value>,
      #[serde(skip_serializing_if = "Option::is_none", rename = "sponsor_status")]
      sponsor_status: Option<&'a String>,
      #[serde(skip_serializing_if = "Option::is_none", rename = "login_url")]
      login_url: Option<&'a String>,
      #[serde(skip_serializing_if = "Option::is_none", rename = "replacement")]
      replacement: Option<&'a String>,
      #[serde(skip_serializing_if = "Option::is_none", rename = "documentation_url")]
      documentation_url: Option<&'a String>,
      #[serde(
        skip_serializing_if = "Option::is_none",
        rename = "retry_after_seconds"
      )]
      retry_after_seconds: Option<u64>,
      #[serde(skip_serializing_if = "Option::is_none", rename = "jobId")]
      job_id: Option<&'a String>,
    }
    Wire {
      success: False,
      code: self.code.as_ref(),
      error: &self.error,
      details: self.details.as_ref(),
      sponsor_status: self.sponsor_status.as_ref(),
      login_url: self.login_url.as_ref(),
      replacement: self.replacement.as_ref(),
      documentation_url: self.documentation_url.as_ref(),
      retry_after_seconds: self.retry_after_seconds,
      job_id: self.job_id.as_ref(),
    }
    .serialize(serializer)
  }
}

/// Manual `Debug` for every envelope: the marker types `True`/`False` are
/// foreign and do not implement `Debug`, so the literal boolean is printed.
macro_rules! envelope_debug {
  ($name:ident $(, $field:ident)* $(,)?) => {
    impl fmt::Debug for $name {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(stringify!($name))
          $(.field(stringify!($field), &self.$field))*
          .finish()
      }
    }
  };
}

/// `ScrapeResponse`, ported from `controllers/v2/types.ts`. The pinned type
/// extends `Document` with an optional `tools` array on `data`, so the field
/// is serialized inside `data` (and omitted when unset).
pub struct ScrapeResponse {
  pub success: True,
  pub warning: Option<String>,
  pub data: Document,
  pub tools: Option<Vec<serde_json::Value>>,
  pub scrape_id: Option<String>,
}
envelope_debug!(ScrapeResponse, warning, data, tools, scrape_id);

/// Serializes a `Document` with the optional `ScrapeResponse.data.tools`
/// extension merged into the same object, matching `Document & { tools?: ... }`.
struct ScrapeData<'a> {
  document: &'a Document,
  tools: &'a Option<Vec<serde_json::Value>>,
}

impl Serialize for ScrapeData<'_> {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    let mut value = serde_json::to_value(self.document).map_err(serde::ser::Error::custom)?;
    if let Some(tools) = self.tools
      && let Some(object) = value.as_object_mut()
    {
      object.insert(
        "tools".to_string(),
        serde_json::to_value(tools).map_err(serde::ser::Error::custom)?,
      );
    }
    value.serialize(serializer)
  }
}

impl Serialize for ScrapeResponse {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Wire<'a> {
      success: True,
      #[serde(skip_serializing_if = "Option::is_none")]
      warning: &'a Option<String>,
      data: ScrapeData<'a>,
      #[serde(skip_serializing_if = "Option::is_none", rename = "scrape_id")]
      scrape_id: &'a Option<String>,
    }
    Wire {
      success: True,
      warning: &self.warning,
      data: ScrapeData {
        document: &self.data,
        tools: &self.tools,
      },
      scrape_id: &self.scrape_id,
    }
    .serialize(serializer)
  }
}

/// `{success: true, data: Document}` — the body of `GET /v2/scrape/:jobId`,
/// from `controllers/v2/scrape-status.ts`.
pub struct ScrapeStatusResponse {
  pub success: True,
  pub data: Document,
}
envelope_debug!(ScrapeStatusResponse, data);

impl Serialize for ScrapeStatusResponse {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Wire<'a> {
      success: True,
      data: &'a Document,
    }
    Wire {
      success: True,
      data: &self.data,
    }
    .serialize(serializer)
  }
}

/// `CrawlResponse`, ported from `controllers/v2/crawl.ts`. When the request
/// carried a `prompt`, the original also attaches `promptGeneratedOptions`
/// and `finalCrawlerOptions` to the payload — optional here, both keeping
/// the original spelling.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlResponse {
  pub success: True,
  pub id: String,
  pub url: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub prompt_generated_options: Option<serde_json::Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub final_crawler_options: Option<serde_json::Value>,
}
envelope_debug!(
  CrawlResponse,
  id,
  url,
  prompt_generated_options,
  final_crawler_options
);

/// `BatchScrapeResponse`, ported from `controllers/v2/batch-scrape.ts`.
/// The invalid-URL list keeps the original `invalidURLs` spelling.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchScrapeResponse {
  pub success: True,
  pub id: String,
  pub url: String,
  #[serde(rename = "invalidURLs", skip_serializing_if = "Option::is_none")]
  pub invalid_urls: Option<Vec<String>>,
}
envelope_debug!(BatchScrapeResponse, id, url, invalid_urls);

/// `MapDocument`, from `controllers/v2/types.ts` — `/v2/map` returns link
/// objects, not bare strings.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MapDocument {
  pub url: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub description: Option<String>,
}

/// `MapResponse`, ported from `controllers/v2/map.ts`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MapResponse {
  pub success: True,
  pub id: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub links: Option<Vec<MapDocument>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub warning: Option<String>,
}
envelope_debug!(MapResponse, id, links, warning);

/// `CrawlStatusResponse` (the success variant), ported from
/// `controllers/v2/crawl-status.ts`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlStatusResponse {
  pub success: True,
  pub status: &'static str,
  pub completed: u64,
  pub total: u64,
  /// Self-host is unmetered: the original reports the job-store usage, which
  /// is `null` for the default queue-backed store and falls back to `-1`.
  pub credits_used: i64,
  pub expires_at: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub created_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub completed_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub duration: Option<f64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub next: Option<String>,
  pub data: Vec<Document>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub warning: Option<String>,
}
envelope_debug!(
  CrawlStatusResponse,
  status,
  completed,
  total,
  credits_used,
  expires_at,
  created_at,
  completed_at,
  duration,
  next,
  data,
  warning
);

/// The `success: false` + `status: "failed"` variant of `CrawlStatusResponse`
/// (a crawl that failed during kickoff), ported from `crawl-status.ts`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlStatusFailure {
  pub success: False,
  pub status: &'static str,
  pub error: String,
  pub completed: u64,
  pub total: u64,
  pub credits_used: i64,
  pub expires_at: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub created_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub completed_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub duration: Option<f64>,
  pub data: Vec<Document>,
}
envelope_debug!(
  CrawlStatusFailure,
  status,
  error,
  completed,
  total,
  credits_used,
  expires_at,
  data
);

/// One entry of `OngoingCrawlsResponse.crawls`, ported from
/// `controllers/v2/crawl-ongoing.ts`. Note the original spellings: `teamId`
/// camel case, `created_at` snake case.
#[derive(Serialize)]
pub struct OngoingCrawl {
  pub id: String,
  #[serde(rename = "teamId")]
  pub team_id: String,
  pub url: String,
  #[serde(rename = "created_at")]
  pub created_at: String,
  /// The v2 crawler options (from `toV2CrawlerOptions`) plus `scrapeOptions`.
  pub options: serde_json::Value,
}
envelope_debug!(OngoingCrawl, id, team_id, url, created_at, options);

/// `OngoingCrawlsResponse`, ported from `controllers/v2/crawl-ongoing.ts`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OngoingCrawlsResponse {
  pub success: True,
  pub crawls: Vec<OngoingCrawl>,
}
envelope_debug!(OngoingCrawlsResponse, crawls);

/// One entry of `CrawlErrorsResponse.errors`, ported from
/// `controllers/v2/crawl-errors.ts`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlErrorEntry {
  pub id: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub timestamp: Option<String>,
  pub url: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub code: Option<String>,
  pub error: String,
  #[serde(skip_serializing_if = "Option::is_none", rename = "requiresAction")]
  pub requires_action: Option<serde_json::Value>,
}
envelope_debug!(
  CrawlErrorEntry,
  id,
  timestamp,
  url,
  code,
  error,
  requires_action
);

/// `CrawlErrorsResponse`, ported from `controllers/v2/crawl-errors.ts`. The
/// original sends this without a `success` field; that shape is preserved.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlErrorsResponse {
  pub errors: Vec<CrawlErrorEntry>,
  pub robots_blocked: Vec<String>,
}
envelope_debug!(CrawlErrorsResponse, errors, robots_blocked);

/// `ConcurrencyCheckResponse`, ported from
/// `controllers/v2/concurrency-check.ts`. Self-host has no per-team
/// concurrency limit, so `maxConcurrency` is `null` (`noLimits()` in
/// `service/defaults.ts`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcurrencyCheckResponse {
  pub success: True,
  pub concurrency: i64,
  pub max_concurrency: Option<i64>,
}
envelope_debug!(ConcurrencyCheckResponse, concurrency, max_concurrency);

/// `QueueStatusResponse`, ported from `controllers/v2/queue-status.ts`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueStatusResponse {
  pub success: True,
  pub jobs_in_queue: i64,
  pub active_jobs_in_queue: i64,
  pub waiting_jobs_in_queue: i64,
  pub max_concurrency: Option<i64>,
  pub most_recent_success: Option<String>,
}
envelope_debug!(
  QueueStatusResponse,
  jobs_in_queue,
  active_jobs_in_queue,
  waiting_jobs_in_queue,
  max_concurrency,
  most_recent_success
);

/// `DELETE /v2/crawl/:id` success body: `{"status":"cancelled"}` — the
/// original `crawlCancelController` sends it without a `success` field.
#[derive(Serialize)]
pub struct CrawlCancelResponse {
  pub status: &'static str,
}
envelope_debug!(CrawlCancelResponse, status);

/// One entry of `/v2/parse/formats`, ported from `ParseFormat` in
/// `lib/parse-formats.ts`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParseFormat {
  pub format: String,
  pub kind: &'static str,
  pub extensions: Vec<String>,
  pub mime_types: Vec<String>,
  pub available: bool,
}

/// `ParseFormatsResponse`, ported from `controllers/v2/parse-formats.ts`.
#[derive(Serialize)]
pub struct ParseFormatsResponse {
  pub success: True,
  pub data: ParseFormatsData,
}
envelope_debug!(ParseFormatsResponse, data);

/// The `data` object of `ParseFormatsResponse`.
#[derive(Serialize)]
pub struct ParseFormatsData {
  pub formats: Vec<ParseFormat>,
}
envelope_debug!(ParseFormatsData, formats);

/// `ParseUploadUrlData` plus the `{success:true, data}` envelope, ported
/// from `controllers/v2/parse-upload.ts`.
#[derive(Serialize)]
pub struct ParseUploadUrlResponse {
  pub success: True,
  pub data: ParseUploadUrlData,
}
envelope_debug!(ParseUploadUrlResponse, data);

/// `ParseUploadUrlData`, field-for-field (camel case, `fields` omitted by
/// the local driver which has none).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParseUploadUrlData {
  pub upload_url: String,
  pub upload_ref: String,
  pub method: String,
  pub headers: std::collections::BTreeMap<String, String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub fields: Option<std::collections::BTreeMap<String, String>>,
  pub expires_at: String,
  pub max_size_bytes: u64,
}
envelope_debug!(
  ParseUploadUrlData,
  upload_url,
  upload_ref,
  method,
  headers,
  fields,
  expires_at,
  max_size_bytes
);

/// The `PUT /v2/parse/upload/:uploadId` success body: `{success:true}`.
#[derive(Serialize)]
pub struct ParseUploadStoredResponse {
  pub success: True,
}
envelope_debug!(ParseUploadStoredResponse);

/// `CrawlParamsPreviewResponse`, ported from
/// `controllers/v2/crawl-params-preview.ts` plus the deprecation annotation
/// `lib/crawl-params-preview-deprecation.ts` appends to 2xx bodies.
#[derive(Serialize)]
pub struct CrawlParamsPreviewResponse {
  pub success: True,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub data: Option<serde_json::Value>,
  pub warnings: Vec<String>,
  pub replacement: String,
}
envelope_debug!(CrawlParamsPreviewResponse, data, warnings, replacement);

#[cfg(test)]
mod tests {
  use super::*;

  /// Serializes a value, degrading to JSON `null` on failure so the assertion
  /// still reports a mismatch instead of aborting the test.
  fn json<T: Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
  }

  #[test]
  fn error_response_matches_the_original_key_spellings() {
    let body = ErrorResponse {
      success: False,
      code: Some("SCRAPE_TIMEOUT".to_string()),
      error: "boom".to_string(),
      details: None,
      sponsor_status: None,
      login_url: None,
      replacement: None,
      documentation_url: None,
      retry_after_seconds: Some(42),
      job_id: Some("0193a2b0-0000-7000-8000-000000000000".to_string()),
    };
    assert_eq!(
      json(&body),
      serde_json::json!({
        "success": false,
        "code": "SCRAPE_TIMEOUT",
        "error": "boom",
        "retry_after_seconds": 42,
        "jobId": "0193a2b0-0000-7000-8000-000000000000",
      })
    );
  }

  #[test]
  fn error_response_omits_absent_fields() {
    let body = ErrorResponse::plain("Job not found");
    assert_eq!(
      json(&body),
      serde_json::json!({ "success": false, "error": "Job not found" })
    );
  }

  #[test]
  fn scrape_response_uses_scrape_id_snake_case() {
    let body = ScrapeResponse {
      success: True,
      warning: None,
      data: Document::default(),
      tools: None,
      scrape_id: Some("abc".to_string()),
    };
    let value = json(&body);
    assert_eq!(value.get("success"), Some(&serde_json::json!(true)));
    assert_eq!(value.get("scrape_id"), Some(&serde_json::json!("abc")));
    assert!(value.get("warning").is_none());
    assert!(
      value
        .get("data")
        .and_then(|data| data.get("tools"))
        .is_none()
    );
  }

  #[test]
  fn scrape_response_serializes_tools_inside_data_only_when_present() {
    let document = Document {
      url: Some("https://example.com".to_string()),
      markdown: Some("# Example".to_string()),
      ..Default::default()
    };
    let body = ScrapeResponse {
      success: True,
      warning: None,
      data: document,
      tools: Some(vec![serde_json::json!({
        "name": "extract",
        "result": { "ok": true }
      })]),
      scrape_id: None,
    };
    let value = json(&body);
    assert_eq!(
      value,
      serde_json::json!({
        "success": true,
        "data": {
          "url": "https://example.com",
          "markdown": "# Example",
          "metadata": { "statusCode": 0, "proxyUsed": "basic" },
          "tools": [{ "name": "extract", "result": { "ok": true } }],
        }
      })
    );
    assert!(value.get("tools").is_none());
  }

  #[test]
  fn crawl_status_response_keeps_original_fields() {
    let body = CrawlStatusResponse {
      success: True,
      status: "scraping",
      completed: 1,
      total: 2,
      credits_used: -1,
      expires_at: "2026-12-15T00:00:00.000Z".to_string(),
      created_at: None,
      completed_at: None,
      duration: Some(2.5),
      next: None,
      data: Vec::new(),
      warning: None,
    };
    let value = json(&body);
    assert_eq!(value.get("creditsUsed"), Some(&serde_json::json!(-1)));
    assert_eq!(
      value.get("expiresAt"),
      Some(&serde_json::json!("2026-12-15T00:00:00.000Z"))
    );
    assert_eq!(value.get("duration"), Some(&serde_json::json!(2.5)));
    assert!(value.get("createdAt").is_none());
    assert!(value.get("next").is_none());
  }

  #[test]
  fn ongoing_crawl_entry_uses_team_id_camel_and_created_at_snake() {
    let body = OngoingCrawl {
      id: "c".to_string(),
      team_id: "bypass".to_string(),
      url: "https://example.com".to_string(),
      created_at: "2026-12-15T00:00:00.000Z".to_string(),
      options: serde_json::json!({ "limit": 1 }),
    };
    let value = json(&body);
    assert_eq!(value.get("teamId"), Some(&serde_json::json!("bypass")));
    assert_eq!(
      value.get("created_at"),
      Some(&serde_json::json!("2026-12-15T00:00:00.000Z"))
    );
  }

  #[test]
  fn batch_response_keeps_invalid_urls_capitalization() {
    let body = BatchScrapeResponse {
      success: True,
      id: "b".to_string(),
      url: "http://x/v2/batch/scrape/b".to_string(),
      invalid_urls: Some(vec!["nope".to_string()]),
    };
    let value = json(&body);
    assert_eq!(value.get("invalidURLs"), Some(&serde_json::json!(["nope"])));
  }

  #[test]
  fn crawl_response_appends_the_prompt_fields_only_when_present() {
    let plain = CrawlResponse {
      success: True,
      id: "c".to_string(),
      url: "http://x/v2/crawl/c".to_string(),
      prompt_generated_options: None,
      final_crawler_options: None,
    };
    let value = json(&plain);
    assert!(value.get("promptGeneratedOptions").is_none());
    assert!(value.get("finalCrawlerOptions").is_none());

    let with_prompt = CrawlResponse {
      success: True,
      id: "c".to_string(),
      url: "http://x/v2/crawl/c".to_string(),
      prompt_generated_options: Some(serde_json::json!({ "limit": 3 })),
      final_crawler_options: Some(serde_json::json!({ "limit": 3 })),
    };
    let value = json(&with_prompt);
    assert_eq!(
      value.get("promptGeneratedOptions"),
      Some(&serde_json::json!({ "limit": 3 }))
    );
    assert_eq!(
      value.get("finalCrawlerOptions"),
      Some(&serde_json::json!({ "limit": 3 }))
    );
  }

  #[test]
  fn params_preview_response_carries_the_deprecation_annotation() {
    let body = CrawlParamsPreviewResponse {
      success: True,
      data: Some(serde_json::json!({ "url": "https://example.com", "limit": 5.0 })),
      warnings: vec!["deprecated!".to_string()],
      replacement: "/v2/crawl".to_string(),
    };
    let value = json(&body);
    assert_eq!(value.get("success"), Some(&serde_json::json!(true)));
    assert_eq!(
      value.get("data"),
      Some(&serde_json::json!({ "url": "https://example.com", "limit": 5.0 }))
    );
    assert_eq!(
      value.get("warnings"),
      Some(&serde_json::json!(["deprecated!"]))
    );
    assert_eq!(
      value.get("replacement"),
      Some(&serde_json::json!("/v2/crawl"))
    );
  }

  #[test]
  fn parse_uploads_use_their_envelopes() {
    let upload_url = ParseUploadUrlResponse {
      success: True,
      data: ParseUploadUrlData {
        upload_url: "http://x/v2/parse/upload/1?uploadRef=abc".to_string(),
        upload_ref: "abc".to_string(),
        method: "PUT".to_string(),
        headers: [("Content-Type".to_string(), "application/pdf".to_string())]
          .into_iter()
          .collect(),
        fields: None,
        expires_at: "2026-12-15T00:00:00.000Z".to_string(),
        max_size_bytes: 52_428_800,
      },
    };
    let value = json(&upload_url);
    assert_eq!(
      value.get("data").and_then(|data| data.get("uploadUrl")),
      Some(&serde_json::json!(
        "http://x/v2/parse/upload/1?uploadRef=abc"
      ))
    );
    assert_eq!(
      value.get("data").and_then(|data| data.get("maxSizeBytes")),
      Some(&serde_json::json!(52_428_800))
    );

    let formats = ParseFormatsResponse {
      success: True,
      data: ParseFormatsData {
        formats: vec![ParseFormat {
          format: "pdf".to_string(),
          kind: "document",
          extensions: vec![".pdf".to_string()],
          mime_types: vec!["application/pdf".to_string()],
          available: true,
        }],
      },
    };
    let value = json(&formats);
    assert_eq!(
      value.get("data").and_then(|data| data.get("formats")),
      Some(&serde_json::json!([{
        "format": "pdf",
        "kind": "document",
        "extensions": [".pdf"],
        "mimeTypes": ["application/pdf"],
        "available": true,
      }]))
    );
  }
}
