//! The document engine, ported from
//! `apps/api/src/scraper/scrapeURL/engines/document/index.ts`.
//!
//! Self-host subset: browser-handoff prefetches are cloud-only, so the
//! engine always downloads directly and converts via anydoc (through
//! `firecrawl-core`). The original's anti-bot classification is preserved: a
//! non-document content type declines the page (`EngineUnsuccessful`) unless
//! the `document` feature flag was requested, in which case
//! [`ScrapeFailure::DocumentAntibot`] is reported so the retry loop can hand
//! the URL to a browser engine.

use firecrawl_types::{ProxyUsed, ScrapeFailure};

use crate::EngineScrapeResult;
use crate::download::{self, DownloadedFile};
use crate::formats::{
  document_content_type_from_extension, document_extension_from_content_type,
  document_extension_from_url_path,
};
use crate::meta::{FeatureFlag, ScrapeMeta};

/// `scrapeDocument`.
pub async fn scrape_document(meta: &ScrapeMeta) -> Result<EngineScrapeResult, ScrapeFailure> {
  use base64::Engine as _;
  let capture = meta.options.has_format("rawBase64");
  let limit = capture.then_some(crate::pdf::PDF_DOWNLOAD_MAX_FILE_SIZE);
  // Bound combined responses before encoding. The response
  // status is deliberately not checked: a 401/403/429 body comes back as an
  // HTML page and is classified by the content-type check below, exactly
  // like the original.
  let DownloadedFile {
    url,
    status_code,
    content_type,
    bytes,
  } = download::fetch_file_to_buffer(meta, limit).await?;

  // Validate the content type only on direct downloads (there are no
  // prefetches here). A server-declared non-document type means this engine
  // only reached the page as the tail of the fallback list.
  if let Some(content_type) = content_type.as_deref()
    && document_extension_from_content_type(Some(content_type)).is_none()
  {
    if meta.feature_flags.contains(&FeatureFlag::Document) {
      return Err(ScrapeFailure::DocumentAntibot);
    }
    return Err(ScrapeFailure::EngineUnsuccessful {
      engine: "document".to_string(),
    });
  }

  let extension = document_extension_from_content_type(content_type.as_deref())
    .or_else(|| document_extension_from_url(&url));

  let raw_base64 = capture.then(|| base64::engine::general_purpose::STANDARD.encode(&bytes));
  let hint = extension.map(str::to_string);
  let markdown = match tokio::task::spawn_blocking(move || {
    firecrawl_core::parsers::document::convert_document_bytes_to_markdown(&bytes, hint)
  })
  .await
  {
    Ok(Ok(markdown)) => markdown,
    Ok(Err(error)) => {
      return Err(conversion_error(
        error,
        content_type.as_deref(),
        meta.feature_flags.contains(&FeatureFlag::Document),
      ));
    }
    Err(join_error) => {
      return Err(ScrapeFailure::Unknown {
        inner: format!("document conversion task failed: {join_error}"),
      });
    }
  };

  Ok(EngineScrapeResult {
    url,
    raw_base64,
    html: crate::md_html::markdown_to_html(&markdown),
    markdown: Some(markdown),
    status_code,
    content_type: Some(content_type_to_report(content_type.as_deref(), extension)),
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  })
}

fn conversion_error(
  error: String,
  content_type: Option<&str>,
  known_document: bool,
) -> ScrapeFailure {
  if known_document && error.starts_with("unsupported input:") {
    ScrapeFailure::unsupported_file(&format!(
      "unrecognized document format (content type: {})",
      content_type.unwrap_or("none"),
    ))
  } else {
    ScrapeFailure::Unknown { inner: error }
  }
}

/// `documentExtensionFromUrlPath(new URL(response.url).pathname)`.
fn document_extension_from_url(url: &str) -> Option<&'static str> {
  let path = url::Url::parse(url).ok()?.path().to_ascii_lowercase();
  document_extension_from_url_path(&path)
}

/// The engine's content-type chain: the served header, else the type implied
/// by the extension, else `application/octet-stream`.
fn content_type_to_report(header: Option<&str>, extension: Option<&'static str>) -> String {
  if let Some(header) = header {
    return header.to_string();
  }
  if let Some(extension) = extension
    && let Some(content_type) = document_content_type_from_extension(extension)
  {
    return content_type.to_string();
  }
  "application/octet-stream".to_string()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_unrecognized_known_documents_are_reported_as_unsupported() {
    let kind = Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document");
    assert!(matches!(
      conversion_error("unsupported input: signature".into(), kind, true),
      ScrapeFailure::UnsupportedFile { reason, .. } if reason.contains("unrecognized document format")
    ));
    assert!(matches!(
      conversion_error("unsupported input: signature".into(), kind, false),
      ScrapeFailure::Unknown { .. }
    ));
    assert!(matches!(
      conversion_error("malformed ZIP directory".into(), kind, true),
      ScrapeFailure::Unknown { .. }
    ));
  }

  #[test]
  fn extension_falls_back_to_the_url_path() {
    assert_eq!(
      document_extension_from_url("https://example.com/files/report.xlsx?download=1"),
      Some(".xlsx")
    );
    assert_eq!(
      document_extension_from_url("https://example.com/docs/file.docx#page=2"),
      Some(".docx")
    );
    assert_eq!(
      document_extension_from_url("https://example.com/page"),
      None
    );
  }

  #[test]
  fn content_type_chain_matches_the_original() {
    assert_eq!(
      content_type_to_report(Some("application/msword; charset=utf-8"), Some(".doc")),
      "application/msword; charset=utf-8"
    );
    assert_eq!(
      content_type_to_report(None, Some(".doc")),
      "application/msword"
    );
    assert_eq!(
      content_type_to_report(None, Some(".rtf")),
      "application/rtf"
    );
    assert_eq!(
      content_type_to_report(None, None),
      "application/octet-stream"
    );
    assert_eq!(
      content_type_to_report(Some("application/octet-stream"), None),
      "application/octet-stream"
    );
  }

  #[test]
  fn downloaded_file_shape() {
    let file = DownloadedFile {
      url: "https://example.com/a.doc".to_string(),
      status_code: 200,
      content_type: Some("application/msword".to_string()),
      bytes: b"PK".to_vec(),
    };
    assert_eq!(file.status_code, 200);
    assert_eq!(file.content_type.as_deref(), Some("application/msword"));
  }
}
