//! The PDF engine, ported from
//! `apps/api/src/scraper/scrapeURL/engines/pdf/index.ts` and its helpers
//! (`pdfUtils.ts`, `pageCount.ts`, `types.ts`).
//!
//! This port keeps the self-host path: the browser-handoff prefetches, GCS
//! references and cloud OCR integrations are out of scope. Text comes from
//! the vendored pdf-inspector pipeline (through `firecrawl-core`), with an
//! isolated, bounded Poppler fallback. Scanned pages use [`crate::ocr`]. Raw (non-parsed) fetches still
//! return the file base64-encoded inline, and the anti-bot classification
//! (`EngineUnsuccessful` vs `PDFAntibot`) matches the original. Parsed
//! fetches render their markdown back to HTML for the `html` format via
//! [`crate::md_html`] — the port of `markdownToHtml.ts`.

use base64::Engine as _;
use firecrawl_types::options::{Parser, PdfMode};
use firecrawl_types::{ProxyUsed, ScrapeFailure};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::download;
use crate::meta::{FeatureFlag, ScrapeMeta};
use crate::{EngineScrapeResult, PdfMetadataSummary};

/// `PDF_DOWNLOAD_MAX_FILE_SIZE`: raw PDF fetches are capped at 50 MiB.
pub const PDF_DOWNLOAD_MAX_FILE_SIZE: u64 = 50 * 1024 * 1024;

/// `MILLISECONDS_PER_PAGE`: the processing budget one PDF page needs.
pub const MILLISECONDS_PER_PAGE: u64 = 150;

/// `PDF_SNIFF_WINDOW`: bytes inspected for the `%PDF` magic.
pub const PDF_SNIFF_WINDOW: usize = 1024;

const PDF_MAGIC: &[u8] = b"%PDF";
static NATIVE_PDF_SLOTS: Semaphore = Semaphore::const_new(4);

/// A temp file survives only as long as its extraction request, including
/// cancellation or a failed fallback.
pub(crate) struct TempPdf(pub String);

impl Drop for TempPdf {
  fn drop(&mut self) {
    if self.0.is_empty() {
      return;
    }
    if let Err(error) = std::fs::remove_file(&self.0) {
      tracing::debug!(%error, "Temporary PDF cleanup");
    }
  }
}

/// `isPdfBuffer`: the `%PDF` magic must appear within the first kilobyte.
pub fn is_pdf_buffer(buf: &[u8]) -> bool {
  let window_len = buf.len().min(PDF_SNIFF_WINDOW);
  buf
    .get(..window_len)
    .unwrap_or_default()
    .windows(PDF_MAGIC.len())
    .any(|window| window == PDF_MAGIC)
}

/// `reconcilePageCountWithPdfParse`: the page count can only come down to
/// what the extractor actually processed, and a failed native detection (0)
/// must never be raised by the extractor.
fn reconcile_page_count(current: i32, pages_processed: Option<i32>) -> i32 {
  match (pages_processed, current > 0) {
    (Some(processed), true) => current.min(processed),
    _ => current,
  }
}

/// `shouldParsePDF`: whether the request's parsers include the PDF parser.
/// An absent list defaults to parsing — the original prefaults `["pdf"]`.
pub(crate) fn should_parse_pdf(parsers: Option<&[Parser]>) -> bool {
  match parsers {
    None => true,
    Some(list) => list
      .iter()
      .any(|parser| matches!(parser, Parser::Pdf { .. })),
  }
}

/// `getPDFMaxPages`: the first PDF parser entry's cap, even when it carries
/// no `maxPages`, mirroring the original's early return.
pub(crate) fn pdf_max_pages(parsers: Option<&[Parser]>) -> Option<u32> {
  let list = parsers?;
  list
    .iter()
    .find(|parser| matches!(parser, Parser::Pdf { .. }))
    .and_then(|parser| match parser {
      Parser::Pdf { max_pages, .. } => *max_pages,
      Parser::Image => None,
    })
}

/// `getPDFMode`: the first PDF parser entry's mode, defaulting to `auto`.
pub(crate) fn pdf_mode(parsers: Option<&[Parser]>) -> PdfMode {
  match parsers.and_then(|list| {
    list
      .iter()
      .find(|parser| matches!(parser, Parser::Pdf { .. }))
  }) {
    Some(Parser::Pdf { mode, .. }) => *mode,
    _ => PdfMode::Auto,
  }
}

/// `scrapePDF`.
pub async fn scrape_pdf(meta: &ScrapeMeta) -> Result<EngineScrapeResult, ScrapeFailure> {
  let should_parse = should_parse_pdf(meta.options.parsers.as_deref());
  let max_pages = pdf_max_pages(meta.options.parsers.as_deref());
  let mode = pdf_mode(meta.options.parsers.as_deref());

  if should_parse {
    scrape_pdf_parsed(meta, max_pages, mode).await
  } else {
    scrape_pdf_unparsed(meta).await
  }
}

/// Raw PDF fetch (`shouldParsePDF` false): the file comes back
/// base64-encoded in both `html` and `markdown`, capped at
/// [`PDF_DOWNLOAD_MAX_FILE_SIZE`].
async fn scrape_pdf_unparsed(meta: &ScrapeMeta) -> Result<EngineScrapeResult, ScrapeFailure> {
  let file = download::fetch_file_to_buffer(meta, Some(PDF_DOWNLOAD_MAX_FILE_SIZE)).await?;
  if !is_pdf_buffer(&file.bytes) {
    return Err(not_pdf_failure(meta));
  }

  let content = base64::engine::general_purpose::STANDARD.encode(&file.bytes);
  Ok(EngineScrapeResult {
    url: file.url,
    raw_base64: meta
      .options
      .has_format("rawBase64")
      .then(|| content.clone()),
    html: content.clone(),
    markdown: Some(content),
    status_code: file.status_code,
    content_type: Some("application/pdf".to_string()),
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  })
}

/// The original's `!isPdfBuffer` branch: an engine that merely discovered the
/// file type declines (`EngineUnsuccessful`), while the flag-mandated handler
/// reports anti-bot so the retry loop can hand the URL to a browser engine.
fn not_pdf_failure(meta: &ScrapeMeta) -> ScrapeFailure {
  if meta.feature_flags.contains(&FeatureFlag::Pdf) {
    ScrapeFailure::PdfAntibot
  } else {
    ScrapeFailure::EngineUnsuccessful {
      engine: "pdf".to_string(),
    }
  }
}

/// Parsed PDF fetch: download to a temp file, then sniff, detect and
/// extract. The temp file is always cleaned up, like the original's
/// `finally` block.
async fn scrape_pdf_parsed(
  meta: &ScrapeMeta,
  max_pages: Option<u32>,
  mode: PdfMode,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  let temp = download::download_file_to_temp(meta, Some(PDF_DOWNLOAD_MAX_FILE_SIZE)).await?;
  let _cleanup = TempPdf(temp.path.clone());
  if let Some((restored, _cleanup_restored)) = crate::pdf_handoff::recover(meta, &temp).await {
    return extract_downloaded_pdf(meta, &restored, max_pages, mode).await;
  }
  extract_downloaded_pdf(meta, &temp, max_pages, mode).await
}

/// The sniff/detect/extract sequence of `scrapePDF`'s parse path.
async fn extract_downloaded_pdf(
  meta: &ScrapeMeta,
  temp: &download::DownloadedTempFile,
  max_pages: Option<u32>,
  mode: PdfMode,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  // Header sniff: the download must actually be a PDF, not an HTML response
  // dressed as one.
  if !is_pdf_buffer(&sniff_pdf_header(&temp.path)?) {
    return Err(not_pdf_failure(meta));
  }

  let (markdown, pdf_metadata, source_text) =
    extract_pdf_path(meta, &temp.path, max_pages, mode).await?;
  let raw_base64 = if meta.options.has_format("rawBase64") {
    let bytes = tokio::fs::read(&temp.path)
      .await
      .map_err(|err| ScrapeFailure::Unknown {
        inner: format!("could not read downloaded PDF: {err}"),
      })?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
  } else {
    None
  };
  Ok(EngineScrapeResult {
    raw_base64,
    url: temp.url.clone(),
    html: if meta.options.has_format("html") {
      pdf_html(markdown.as_deref(), source_text)
    } else {
      String::new()
    },
    markdown,
    status_code: temp.status_code,
    content_type: Some("application/pdf".to_string()),
    proxy_used: ProxyUsed::Basic,
    pdf_metadata: Some(pdf_metadata),
    ..EngineScrapeResult::default()
  })
}

/// Shared extraction for downloaded and uploaded content. The native parser
/// is preferred, with bounded subprocess recovery for missing or unreadable
/// text and targeted OCR for pages the parser flags as image-based.
pub(crate) async fn extract_pdf_path(
  meta: &ScrapeMeta,
  path: &str,
  max_pages: Option<u32>,
  mode: PdfMode,
) -> Result<(Option<String>, PdfMetadataSummary, bool), ScrapeFailure> {
  let mut total_page_count: Option<i32> = None;
  let mut effective_page_count = 0;
  let mut title: Option<String> = None;
  let mut pdf_kind: Option<String> = None;

  // detectPdf: classification and page count. Failures are logged and the
  // engine falls through to extraction, exactly like the original's
  // catch-and-warn.
  let detect_path = path.to_string();
  let permit = NATIVE_PDF_SLOTS
    .acquire()
    .await
    .map_err(|error| ScrapeFailure::Unknown {
      inner: error.to_string(),
    })?;
  match tokio::task::spawn_blocking(move || {
    let _permit = permit;
    firecrawl_core::parsers::pdf::detect_pdf_file(&detect_path)
  })
  .await
  {
    Ok(Ok(detection)) => {
      total_page_count = Some(detection.page_count);
      effective_page_count = match max_pages {
        Some(max) if max > 0 => detection
          .page_count
          .min(i32::try_from(max).unwrap_or(i32::MAX)),
        _ => detection.page_count,
      };
      title = detection.title;
      pdf_kind = Some(detection.pdf_type.clone());
      if mode == PdfMode::Fast
        && (detection.pdf_type == "Scanned" || detection.pdf_type == "ImageBased")
      {
        return Err(ScrapeFailure::PdfOcrRequired {
          pdf_kind: detection.pdf_type,
        });
      }
    }
    Ok(Err(error)) => tracing::warn!(%error, "detectPdf failed"),
    Err(join_error) => tracing::warn!(%join_error, "detectPdf task failed"),
  }

  if let Some(failure) = insufficient_time(effective_page_count, meta.options.timeout) {
    return Err(failure);
  }

  // The native extraction runs on the bounded blocking
  // pool so a large PDF cannot stall the async runtime.
  let mut markdown: Option<String> = None;
  let mut extracted_source_text = false;
  let mut pages_needing_ocr = Vec::new();
  let source_text = meta.pdf_source_text;
  let process_path = path.to_string();
  let permit = NATIVE_PDF_SLOTS
    .acquire()
    .await
    .map_err(|error| ScrapeFailure::Unknown {
      inner: error.to_string(),
    })?;
  match tokio::task::spawn_blocking(move || {
    let _permit = permit;
    let mut result = firecrawl_core::parsers::pdf::process_pdf_file(&process_path, max_pages)?;
    let text =
      if source_text && result.pdf_type == "TextBased" && result.pages_needing_ocr.is_empty() {
        source_order_text(&process_path, max_pages)
      } else {
        None
      };
    let extracted = text.is_some();
    if let Some(text) = text {
      result.markdown = Some(text);
    }
    Ok::<_, String>((result, extracted))
  })
  .await
  {
    Ok(Ok((processed, extracted))) => {
      extracted_source_text = extracted;
      effective_page_count = reconcile_page_count(effective_page_count, Some(processed.page_count));
      if total_page_count.is_none() {
        total_page_count = Some(processed.page_count);
        effective_page_count =
          max_pages
            .filter(|max| *max > 0)
            .map_or(processed.page_count, |max| {
              processed
                .page_count
                .min(i32::try_from(max).unwrap_or(i32::MAX))
            });
      }
      if title.is_none() {
        title = processed.title;
      }
      if pdf_kind.is_none() {
        pdf_kind = Some(processed.pdf_type);
      }
      pages_needing_ocr = processed.pages_needing_ocr;
      // The original's Rust extraction path applies no markdown
      // post-processing to PDF output, so neither does this one.
      markdown = processed.markdown;
    }
    Ok(Err(error)) => tracing::warn!(%error, "processPdf failed"),
    Err(join_error) => tracing::warn!(%join_error, "processPdf task failed"),
  }
  let scanned = matches!(pdf_kind.as_deref(), Some("Scanned" | "ImageBased"));
  if !scanned && !has_text(&markdown) {
    match isolated_fallback(path, max_pages).await {
      Ok(fallback) => {
        total_page_count = Some(fallback.total_pages);
        effective_page_count = fallback.pages;
        if title.is_none() {
          title = fallback.title;
        }
        if !fallback.markdown.is_empty() {
          markdown = Some(fallback.markdown);
        }
      }
      Err(error) => tracing::warn!(%error, "Isolated PDF fallback failed"),
    }
  }
  if mode != PdfMode::Fast {
    if scanned || !has_text(&markdown) {
      let pages = u32::try_from(effective_page_count).unwrap_or(0).max(1);
      if let Some(text) = crate::ocr::ocr_pdf(path, pages, &meta.ocr_languages).await {
        markdown = Some(text);
      }
    } else if pdf_kind.as_deref() == Some("Mixed") && !pages_needing_ocr.is_empty() {
      let mut pages: Vec<_> = pages_needing_ocr
        .into_iter()
        .filter_map(|page| u32::try_from(page).ok())
        .filter(|page| *page > 0 && *page <= u32::try_from(effective_page_count).unwrap_or(0))
        .collect();
      pages.sort_unstable();
      pages.dedup();
      if let Some(text) = markdown.as_mut() {
        for (page, content) in crate::ocr::ocr_pdf_pages(path, pages, &meta.ocr_languages).await {
          text.push_str(&format!("\n\n### OCR text from page {page}\n\n{content}"));
        }
      }
    }
  } else if !has_text(&markdown) {
    return Err(ScrapeFailure::PdfOcrRequired {
      pdf_kind: pdf_kind.unwrap_or_else(|| "Unknown".to_string()),
    });
  }
  Ok((
    markdown,
    PdfMetadataSummary {
      num_pages: Some(effective_page_count),
      total_pages: total_page_count,
      title,
    },
    extracted_source_text,
  ))
}

pub(crate) fn pdf_html(markdown: Option<&str>, source_text: bool) -> String {
  match markdown {
    Some(text) if source_text => crate::md_html::escape_html(text),
    Some(text) => crate::md_html::markdown_to_html(text),
    None => String::new(),
  }
}

/// Match the default upstream pdf-parse text renderer. Emit runs in
/// content-stream order with line breaks at changes of baseline. No inferred
/// headings, table delimiters, or spacing between adjacent runs.
fn source_order_text(path: &str, max_pages: Option<u32>) -> Option<String> {
  let n = max_pages.filter(|n| *n > 0).unwrap_or(1000).min(1000);
  let pages = (1..=n).collect();
  let mut items = pdf_inspector::extract_text_with_positions_pages(path, Some(&pages)).ok()?;
  // The position reader arranges runs by geometry. Use decoded page content
  // to restore stream order when it accounts for every positioned run.
  const STREAM_LIMIT: usize = 16 * 1024 * 1024;
  if let Ok(pdf) = lopdf::Document::load_with_options(
    path,
    lopdf::LoadOptions::with_max_decompressed_size(STREAM_LIMIT),
  ) {
    for page in items.chunk_by_mut(|left, right| left.page == right.page) {
      if page.len() <= 1 || page.len() > 8192 {
        continue;
      }
      let Some(first) = page.first() else { continue };
      let Ok(text) = pdf.extract_text_with_limit(&[first.page], STREAM_LIMIT) else {
        continue;
      };
      if let Some(order) = stream_order(page, &text) {
        let reordered: Vec<_> = order
          .into_iter()
          .filter_map(|index| page.get(index).cloned())
          .collect();
        if reordered.len() == page.len() {
          page.clone_from_slice(&reordered);
        }
      }
    }
  }
  let mut output = String::new();
  let mut previous = None;
  for item in items {
    if item.text.is_empty() {
      continue;
    }
    let position = (item.page, item.y.to_bits());
    if previous.is_some_and(|last| last != position) {
      output.push('\n');
    }
    previous = Some(position);
    output.push_str(&item.text);
    if output.len() > 16 * 1024 * 1024 {
      return None;
    }
  }
  (!output.trim().is_empty()).then_some(output)
}

/// Match the content stream against the complete set of runs. If the two
/// decoders disagree on glyphs or run boundaries, retain the position reader's
/// output. Matching only whitespace away preserves the rendered run text.
fn stream_order(items: &[pdf_inspector::TextItem], source: &str) -> Option<Vec<usize>> {
  use std::collections::{HashMap, VecDeque};

  let compact = |text: &str| {
    text
      .chars()
      .filter(|ch| !ch.is_whitespace())
      .collect::<String>()
  };
  let source = compact(source);
  if source.len() > 256 * 1024 {
    return None;
  }
  let mut index: HashMap<String, VecDeque<usize>> = HashMap::new();
  let mut length = 0usize;
  for (position, item) in items.iter().enumerate() {
    let text = compact(&item.text);
    if text.is_empty() {
      return None;
    }
    length = length.checked_add(text.len())?;
    if length > source.len() {
      return None;
    }
    index.entry(text).or_default().push_back(position);
  }
  if length != source.len() {
    return None;
  }
  let mut patterns: Vec<_> = index.into_iter().collect();
  patterns.sort_unstable_by(|left, right| left.0.cmp(&right.0));
  let matcher = aho_corasick::AhoCorasick::builder()
    .match_kind(aho_corasick::MatchKind::LeftmostLongest)
    .build(patterns.iter().map(|(text, _)| text))
    .ok()?;
  let mut results = Vec::with_capacity(items.len());
  let mut offset = 0;
  for hit in matcher.find_iter(&source) {
    if hit.start() != offset {
      return None;
    }
    offset = hit.end();
    results.push(patterns.get_mut(hit.pattern().as_usize())?.1.pop_front()?);
  }
  (offset == source.len() && results.len() == items.len()).then_some(results)
}

fn has_text(markdown: &Option<String>) -> bool {
  markdown
    .as_deref()
    .is_some_and(|text| !text.trim().is_empty())
}

struct FallbackPdf {
  markdown: String,
  total_pages: i32,
  pages: i32,
  title: Option<String>,
}

async fn isolated_fallback(path: &str, max_pages: Option<u32>) -> Result<FallbackPdf, String> {
  let mut info = Command::new("pdfinfo");
  info.arg(path).env("LC_ALL", "C");
  let info = crate::ocr::run(info, "pdfinfo").await?;
  let field = |key: &str| {
    info
      .lines()
      .find_map(|line| line.strip_prefix(key).map(str::trim))
  };
  let total_pages: i32 = field("Pages:")
    .and_then(|pages| pages.parse().ok())
    .filter(|pages| *pages > 0)
    .ok_or("pdfinfo returned no page count")?;
  let pages = max_pages.filter(|max| *max > 0).map_or(total_pages, |max| {
    total_pages.min(i32::try_from(max).unwrap_or(i32::MAX))
  });
  let mut extract = Command::new("pdftotext");
  extract
    .args([
      "-f",
      "1",
      "-l",
      &pages.to_string(),
      "-layout",
      "-enc",
      "UTF-8",
    ])
    .arg(path)
    .arg("-");
  let markdown = crate::ocr::run(extract, "pdftotext")
    .await?
    .split('\u{c}')
    .map(str::trim_end)
    .filter(|page| !page.trim().is_empty())
    .collect::<Vec<_>>()
    .join("\n\n");
  Ok(FallbackPdf {
    markdown,
    total_pages,
    pages,
    title: field("Title:")
      .filter(|title| !title.is_empty())
      .map(str::to_string),
  })
}

/// Reads the first [`PDF_SNIFF_WINDOW`] bytes of the temp file for the magic
/// check, like the original's `open`+`read` header sniff.
pub(crate) fn sniff_pdf_header(path: &str) -> Result<Vec<u8>, ScrapeFailure> {
  use std::io::Read;

  let file = std::fs::File::open(path).map_err(|error| ScrapeFailure::Unknown {
    inner: format!("Failed to open the temporary PDF file: {error}"),
  })?;
  let mut header = Vec::with_capacity(PDF_SNIFF_WINDOW);
  file
    .take(PDF_SNIFF_WINDOW as u64)
    .read_to_end(&mut header)
    .map_err(|error| ScrapeFailure::Unknown {
      inner: format!("Failed to read the temporary PDF file: {error}"),
    })?;
  Ok(header)
}

/// `PDFInsufficientTimeError`'s condition: the effective page count needs
/// more than the request's timeout budget. An unset timeout is the
/// original's `Infinity` and never triggers.
fn insufficient_time(page_count: i32, timeout_ms: Option<u64>) -> Option<ScrapeFailure> {
  if page_count <= 0 {
    return None;
  }
  let timeout_ms = timeout_ms?;
  let required = (page_count as u64).saturating_mul(MILLISECONDS_PER_PAGE);
  if required > timeout_ms {
    Some(ScrapeFailure::pdf_insufficient_time(
      page_count as u32,
      required.saturating_add(5_000),
    ))
  } else {
    None
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  // ---- isPdfBuffer, ported from __tests__/isPdfBuffer.test.ts ----------

  #[test]
  fn detects_a_standard_pdf_1_4_header() {
    assert!(is_pdf_buffer(b"%PDF-1.4 rest of file..."));
  }

  #[test]
  fn detects_a_pdf_2_0_header() {
    assert!(is_pdf_buffer(b"%PDF-2.0\n"));
  }

  #[test]
  fn detects_pdf_with_a_utf8_bom_prefix() {
    let mut buf = vec![0xef, 0xbb, 0xbf];
    buf.extend_from_slice(b"%PDF-1.7");
    assert!(is_pdf_buffer(&buf));
  }

  #[test]
  fn detects_pdf_preceded_by_whitespace_and_newlines() {
    assert!(is_pdf_buffer(b"  \n\r\n%PDF-1.5 data..."));
  }

  #[test]
  fn detects_pdf_preceded_by_junk_bytes_within_1kb() {
    let mut buf = vec![0u8; 500];
    buf.extend_from_slice(b"%PDF-1.4 rest...");
    assert!(is_pdf_buffer(&buf));
  }

  #[test]
  fn rejects_pdf_appearing_after_the_1kb_window() {
    let mut buf = vec![0x20; 1024];
    buf.extend_from_slice(b"%PDF-1.4");
    assert!(!is_pdf_buffer(&buf));
  }

  #[test]
  fn rejects_html_content() {
    assert!(!is_pdf_buffer(
      b"<html><head><title>404 Not Found</title></head><body>Not Found</body></html>"
    ));
  }

  #[test]
  fn rejects_plain_text_and_json() {
    assert!(!is_pdf_buffer(b"Hello, this is just a text file."));
    assert!(!is_pdf_buffer(b"{\"error\": \"not found\"}"));
  }

  #[test]
  fn rejects_empty_and_short_buffers() {
    assert!(!is_pdf_buffer(&[]));
    assert!(!is_pdf_buffer(b"%PD"));
    assert!(!is_pdf_buffer(b"%PD\0\0\0"));
  }

  #[test]
  fn handles_exactly_the_magic_bytes() {
    assert!(is_pdf_buffer(b"%PDF"));
  }

  #[test]
  fn detects_magic_ending_at_the_1kb_boundary() {
    let mut buf = vec![0x41; 1020];
    buf.extend_from_slice(b"%PDF");
    assert!(is_pdf_buffer(&buf));
  }

  // ---- reconcilePageCountWithPdfParse, from pageCount.test.ts -----------

  #[test]
  fn reconcile_keeps_a_failed_detection_at_zero() {
    assert_eq!(reconcile_page_count(0, Some(1000)), 0);
    assert_eq!(reconcile_page_count(0, Some(3)), 0);
  }

  #[test]
  fn reconcile_lowers_a_truncated_native_count() {
    assert_eq!(reconcile_page_count(5000, Some(1000)), 1000);
    assert_eq!(reconcile_page_count(300, Some(300)), 300);
    assert_eq!(reconcile_page_count(7, Some(10)), 7);
  }

  #[test]
  fn reconcile_leaves_the_count_alone_when_nothing_was_processed() {
    assert_eq!(reconcile_page_count(7, None), 7);
  }

  // ---- parser option helpers, from controllers/v2/types.ts --------------

  #[test]
  fn source_text_preserves_page_boundaries_and_avoids_inferred_headings() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/parity/fx");
    let run = |file: &str, cap| {
      source_order_text(root.join(file).to_str().unwrap_or_default(), cap).unwrap_or_default()
    };
    let field = run("parse-text.pdf", None);
    assert!(
      field.contains("Quarterly Field Notes")
        && field.contains("Observations")
        && !field.contains('#'),
      "{field}"
    );
    let tables = run("parse-tables.pdf", None);
    assert!(
      tables.contains("Region\nSales")
        && tables.contains("North120135")
        && tables.contains("Pears17"),
      "{tables}"
    );
    let first = run("parse-multipage.pdf", Some(1));
    assert!(!first.is_empty() && run("parse-multipage.pdf", Some(2)).len() > first.len());
  }

  #[test]
  fn source_pdf_escapes_only_the_html_output() {
    let body = "<A> \"B\" 'C' &amp;";
    assert_eq!(
      pdf_html(Some(body), true),
      "&lt;A&gt; &quot;B&quot; &#39;C&#39; &amp;amp;"
    );
  }

  #[test]
  fn parser_helpers_follow_the_original() {
    assert!(should_parse_pdf(None));
    assert!(should_parse_pdf(Some(&[Parser::Pdf {
      mode: PdfMode::Fast,
      max_pages: None,
    }])));
    assert!(!should_parse_pdf(Some(&[])));

    assert_eq!(pdf_max_pages(None), None);
    let two_entries = [
      Parser::Pdf {
        mode: PdfMode::Auto,
        max_pages: Some(10),
      },
      Parser::Pdf {
        mode: PdfMode::Fast,
        max_pages: Some(999),
      },
    ];
    assert_eq!(pdf_max_pages(Some(&two_entries)), Some(10));
    // The first entry wins even when it carries no cap.
    let first_without_cap = [
      Parser::Pdf {
        mode: PdfMode::Auto,
        max_pages: None,
      },
      Parser::Pdf {
        mode: PdfMode::Fast,
        max_pages: Some(10),
      },
    ];
    assert_eq!(pdf_max_pages(Some(&first_without_cap)), None);

    assert_eq!(pdf_mode(None), PdfMode::Auto);
    assert_eq!(pdf_mode(Some(&[])), PdfMode::Auto);
    assert_eq!(pdf_mode(Some(&two_entries)), PdfMode::Auto);
    let fast = [Parser::Pdf {
      mode: PdfMode::Fast,
      max_pages: None,
    }];
    assert_eq!(pdf_mode(Some(&fast)), PdfMode::Fast);
  }

  // ---- PDFInsufficientTimeError ------------------------------------------

  #[test]
  fn insufficient_time_matches_the_original_budget() {
    assert!(matches!(
      insufficient_time(10, Some(1_000)),
      Some(ScrapeFailure::PdfInsufficientTime {
        page_count: 10,
        min_timeout: 6_500,
        min_timeout_seconds: 7,
        generous_seconds: 11,
      })
    ));
    assert!(insufficient_time(5, Some(1_000)).is_none());
    assert!(insufficient_time(10, None).is_none());
    assert!(insufficient_time(0, Some(1)).is_none());
    assert!(insufficient_time(-3, Some(1)).is_none());
  }

  #[tokio::test]
  #[ignore = "requires Poppler pdfinfo and pdftotext"]
  async fn isolated_pdf_fallback_preserves_page_limit() -> Result<(), String> {
    let path = concat!(
      env!("CARGO_MANIFEST_DIR"),
      "/../../scripts/parity/fx/parse-multipage.pdf"
    );
    let fallback = isolated_fallback(path, Some(3)).await?;
    assert_eq!(fallback.total_pages, 24);
    assert_eq!(fallback.pages, 3);
    for page in 1..=3 {
      assert!(
        fallback
          .markdown
          .contains(&format!("PAGE-EVIDENCE-{page:03}"))
      );
    }
    assert!(!fallback.markdown.contains("PAGE-EVIDENCE-004"));
    Ok(())
  }

  #[test]
  fn not_pdf_failure_classifies_like_the_original() {
    use crate::internal::InternalOptions;
    use firecrawl_types::ScrapeOptions;

    // The .pdf path builds the flag into the meta, so a non-PDF body counts
    // as anti-bot for the flag-mandated handler...
    let mandated = ScrapeMeta::new(
      "id".to_string(),
      "https://example.com/doc.pdf".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    );
    assert!(matches!(
      not_pdf_failure(&mandated),
      ScrapeFailure::PdfAntibot
    ));

    // ...while an engine that merely discovered the type mid-waterfall
    // (flag stripped) declines instead.
    let mut discovered = mandated.clone();
    discovered.feature_flags.remove(&FeatureFlag::Pdf);
    assert!(matches!(
      not_pdf_failure(&discovered),
      ScrapeFailure::EngineUnsuccessful { engine } if engine == "pdf"
    ));
  }
}
