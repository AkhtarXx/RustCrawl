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

use std::time::Duration;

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

/// `PDF_PARSE_MAX_PAGES`: the fallback parser caps how many pages it walks
/// when the request sets no `maxPages` of its own.
pub const PDF_PARSE_MAX_PAGES: u32 = 1000;

/// Decompressed stream ceiling per page for the pure-Rust fallback, matching
/// the content-stream order reader's bound.
const FALLBACK_STREAM_LIMIT: usize = 16 * 1024 * 1024;

/// `DEFAULT_TIMEOUT_MS` of `runPdfParseIsolated`: a fallback extraction may
/// not run forever on a malformed page tree.
const FALLBACK_TIMEOUT: Duration = Duration::from_secs(60);

/// The scrape pipeline's default request timeout, matching `lib.rs`'s
/// `DEFAULT_SCRAPE_TIMEOUT`.
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 300_000;

const PDF_MAGIC: &[u8] = b"%PDF";
static NATIVE_PDF_SLOTS: Semaphore = Semaphore::const_new(4);
static FALLBACK_PDF_SLOTS: Semaphore = Semaphore::const_new(2);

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

  // `meta.pdfPrefetch` of the original: a PDF body a browser engine already
  // captured. Recover a truncated handoff with one prefix-checked direct
  // refetch before parsing or base64-encoding the file.
  let had_prefetch = meta.has_pdf_prefetch();
  let prefetch = match meta.take_pdf_prefetch() {
    Some(slot) => match slot.into_handoff() {
      Some(handoff) => Some(crate::pdf_handoff::recover_prefetch(meta, handoff).await),
      None => None,
    },
    None => None,
  };

  if should_parse {
    scrape_pdf_parsed(meta, prefetch, had_prefetch, max_pages, mode).await
  } else {
    scrape_pdf_unparsed(meta, prefetch, had_prefetch).await
  }
}

/// Raw PDF fetch (`shouldParsePDF` false): the file comes back
/// base64-encoded in both `html` and `markdown`, capped at
/// [`PDF_DOWNLOAD_MAX_FILE_SIZE`]. A browser prefetch is consumed directly.
async fn scrape_pdf_unparsed(
  meta: &ScrapeMeta,
  prefetch: Option<crate::pdf_handoff::PdfHandoff>,
  had_prefetch: bool,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  if let Some(prefetch) = prefetch {
    let _cleanup = TempPdf(prefetch.file_path.clone());
    let size = tokio::fs::metadata(&prefetch.file_path)
      .await
      .map(|metadata| metadata.len())
      .unwrap_or(0);
    if size > PDF_DOWNLOAD_MAX_FILE_SIZE {
      return Err(ScrapeFailure::unsupported_file(
        &download::file_size_limit_reason(PDF_DOWNLOAD_MAX_FILE_SIZE),
      ));
    }
    let bytes = tokio::fs::read(&prefetch.file_path)
      .await
      .map_err(|error| ScrapeFailure::Unknown {
        inner: format!("could not read the prefetched PDF: {error}"),
      })?;
    if !is_pdf_buffer(&bytes) {
      return Err(if had_prefetch {
        ScrapeFailure::PdfPrefetchFailed
      } else {
        not_pdf_failure(meta)
      });
    }
    let content = base64::engine::general_purpose::STANDARD.encode(&bytes);
    return Ok(EngineScrapeResult {
      url: if prefetch.url.is_empty() {
        meta.rewritten_url_or_url().to_string()
      } else {
        prefetch.url
      },
      raw_base64: meta
        .options
        .has_format("rawBase64")
        .then(|| content.clone()),
      html: content.clone(),
      markdown: Some(content),
      status_code: prefetch.status,
      content_type: Some("application/pdf".to_string()),
      proxy_used: prefetch.proxy_used,
      ..EngineScrapeResult::default()
    });
  }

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

/// Parsed PDF fetch: use the browser prefetch when present, else download to
/// a temp file, then sniff, detect and extract. The temp file is always
/// cleaned up, like the original's `finally` block.
async fn scrape_pdf_parsed(
  meta: &ScrapeMeta,
  prefetch: Option<crate::pdf_handoff::PdfHandoff>,
  had_prefetch: bool,
  max_pages: Option<u32>,
  mode: PdfMode,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  if let Some(prefetch) = prefetch {
    let _cleanup = TempPdf(prefetch.file_path.clone());
    if !is_pdf_buffer(&sniff_pdf_header(&prefetch.file_path)?) {
      // With a prefetch present, a body that is not a PDF reports
      // `PDFPrefetchFailed`, not the anti-bot classification.
      return Err(if had_prefetch {
        ScrapeFailure::PdfPrefetchFailed
      } else {
        not_pdf_failure(meta)
      });
    }
    let temp = download::DownloadedTempFile {
      url: if prefetch.url.is_empty() {
        meta.rewritten_url_or_url().to_string()
      } else {
        prefetch.url
      },
      status_code: prefetch.status,
      path: prefetch.file_path,
    };
    return extract_downloaded_pdf(meta, &temp, max_pages, mode).await;
  }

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
    let budget = fallback_budget(meta.options.timeout, meta.started.elapsed());
    match fallback_extract(path, max_pages, budget).await {
      Ok(fallback) => {
        // `pageCount.ts`: the fallback only lowers the native page count; a
        // failed native detection (0) stays 0, while a missing total count is
        // filled from the fallback's document page count.
        if total_page_count.is_none() {
          total_page_count = Some(fallback.total_pages);
        }
        effective_page_count = reconcile_page_count(effective_page_count, Some(fallback.pages));
        if title.is_none() {
          title = fallback.title;
        }
        if !fallback.markdown.is_empty() {
          markdown = Some(fallback.markdown);
        }
      }
      Err(error) => tracing::warn!(%error, "Independent PDF fallback failed"),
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

/// What an independent fallback extractor produced, mirroring the original's
/// `PDFProcessorResult`: the text, the pages it actually processed
/// (`pagesProcessed`, capped by `maxPages`), the document's total page count
/// (`pageCount`) and the title when the file carries one.
#[derive(Debug, Clone, PartialEq)]
struct FallbackPdf {
  markdown: String,
  total_pages: i32,
  pages: i32,
  title: Option<String>,
}

/// `getPDFMaxPages` over the fallback's cap: the request's cap when positive,
/// else [`PDF_PARSE_MAX_PAGES`], clamped to the document length.
fn fallback_page_limit(total_pages: i32, max_pages: Option<u32>) -> i32 {
  let max = max_pages
    .filter(|max| *max > 0)
    .unwrap_or(PDF_PARSE_MAX_PAGES);
  total_pages.min(i32::try_from(max).unwrap_or(i32::MAX))
}

/// Remaining request time for the independent fallback, capped at the
/// upstream 60-second worker timeout. Mirrors upstream passing
/// `meta.abort?.scrapeTimeout()` (the remaining scrape budget) to
/// `runPdfParseIsolated`.
fn fallback_budget(timeout_ms: Option<u64>, elapsed: Duration) -> Duration {
  let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS));
  timeout.saturating_sub(elapsed).min(FALLBACK_TIMEOUT)
}

/// The PDF's `/Info /Title` string, decoded the way PDF text strings are.
fn lopdf_title(document: &lopdf::Document) -> Option<String> {
  let info = document.trailer.get(b"Info").ok()?;
  let dictionary = match info {
    lopdf::Object::Reference(id) => document.get_dictionary(*id).ok()?,
    lopdf::Object::Dictionary(dictionary) => dictionary,
    _ => return None,
  };
  let title = lopdf::decode_text_string(dictionary.get(b"Title").ok()?).ok()?;
  let title = title.trim();
  (!title.is_empty()).then(|| title.to_string())
}

/// The pure-Rust independent fallback (lopdf), the analogue of upstream's
/// pdf-parse/pdf.js worker: it does not share the native pdf-inspector
/// extractor, runs with bounded stream decompression and handles PDFs
/// encrypted with an empty user password. It runs inside `spawn_blocking`
/// under a timeout in [`fallback_extract`].
fn lopdf_fallback(path: &str, max_pages: Option<u32>) -> Result<FallbackPdf, String> {
  let mut document = lopdf::Document::load_with_options(
    path,
    lopdf::LoadOptions::with_max_decompressed_size(FALLBACK_STREAM_LIMIT),
  )
  .map_err(|error| format!("lopdf could not load the PDF: {error}"))?;
  if document.is_encrypted() {
    document
      .decrypt("")
      .map_err(|error| format!("encrypted PDF requires a password: {error}"))?;
  }
  let total_pages = i32::try_from(document.get_pages().len()).unwrap_or(i32::MAX);
  if total_pages <= 0 {
    return Err("lopdf found no pages".to_string());
  }
  let pages = fallback_page_limit(total_pages, max_pages);
  let mut parts = Vec::new();
  let mut last_error = None;
  for page in 1..=u32::try_from(pages).unwrap_or(0) {
    match document.extract_text_with_limit(&[page], FALLBACK_STREAM_LIMIT) {
      Ok(text) => {
        let text = text.trim();
        if !text.is_empty() {
          parts.push(text.to_string());
        }
      }
      Err(error) => last_error = Some(format!("lopdf could not extract page {page}: {error}")),
    }
  }
  if parts.is_empty()
    && let Some(error) = last_error
  {
    return Err(error);
  }
  Ok(FallbackPdf {
    markdown: parts.join("\n\n"),
    total_pages,
    pages,
    title: lopdf_title(&document),
  })
}

/// Process-isolated Poppler fallback (`pdfinfo` + `pdftotext -layout`).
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
  let pages = fallback_page_limit(total_pages, max_pages);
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

/// Run the independent fallbacks when the native extractor failed or produced
/// no text. The pure-Rust lopdf pass runs first (deterministic and available
/// everywhere); Poppler runs when that fails or yields no text. Both share
/// `budget`, the remaining request budget capped at the upstream 60-second
/// worker timeout, so a slow lopdf pass cannot hand Poppler a fresh timeout.
async fn fallback_extract(
  path: &str,
  max_pages: Option<u32>,
  budget: Duration,
) -> Result<FallbackPdf, String> {
  if budget.is_zero() {
    return Err("PDF fallback timed out".to_string());
  }
  let started = tokio::time::Instant::now();
  let lopdf_path = path.to_string();
  let fallback_permit = FALLBACK_PDF_SLOTS
    .acquire()
    .await
    .map_err(|error| format!("lopdf fallback unavailable: {error}"))?;
  let lopdf_budget = budget.saturating_sub(started.elapsed());
  let lopdf_result = if lopdf_budget.is_zero() {
    drop(fallback_permit);
    Err("lopdf fallback timed out".to_string())
  } else {
    match tokio::time::timeout(
      lopdf_budget,
      tokio::task::spawn_blocking(move || {
        let _permit = fallback_permit;
        lopdf_fallback(&lopdf_path, max_pages)
      }),
    )
    .await
    {
      Ok(Ok(result)) => result,
      Ok(Err(join_error)) => Err(format!("lopdf fallback task failed: {join_error}")),
      Err(_) => Err("lopdf fallback timed out".to_string()),
    }
  };
  if let Ok(fallback) = &lopdf_result
    && !fallback.markdown.trim().is_empty()
  {
    return Ok(fallback.clone());
  }

  let poppler_budget = budget.saturating_sub(started.elapsed());
  let poppler_result = if poppler_budget.is_zero() {
    Err("Poppler fallback timed out".to_string())
  } else {
    match tokio::time::timeout(poppler_budget, isolated_fallback(path, max_pages)).await {
      Ok(result) => result,
      Err(_) => Err("Poppler fallback timed out".to_string()),
    }
  };
  match (lopdf_result, poppler_result) {
    (Ok(lopdf), Ok(poppler)) if !poppler.markdown.trim().is_empty() => Ok(FallbackPdf {
      title: poppler.title.or(lopdf.title),
      ..poppler
    }),
    (Ok(lopdf), _) => Ok(lopdf),
    (Err(_), Ok(poppler)) => Ok(poppler),
    (Err(lopdf_error), Err(poppler_error)) => Err(format!("{lopdf_error}; {poppler_error}")),
  }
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
  use std::path::{Path, PathBuf};

  fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("../../scripts/parity/fx")
      .join(name)
  }

  fn temp_pdf(name: &str, bytes: &[u8]) -> TempPdf {
    let path = std::env::temp_dir().join(format!("pdf-test-{}-{name}", uuid::Uuid::now_v7()));
    std::fs::write(&path, bytes).expect("write temp PDF");
    TempPdf(path.to_string_lossy().into_owned())
  }

  /// A minimal valid PDF with one text line per page and an optional title.
  fn build_pdf(pages: &[&str], title: Option<&str>) -> Vec<u8> {
    use lopdf::content::{Content, Operation};
    use lopdf::{Document, Object, Stream, dictionary};

    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
      "Type" => "Font",
      "Subtype" => "Type1",
      "BaseFont" => "Courier",
    });
    let resources_id = doc.add_object(dictionary! {
      "Font" => dictionary! { "F1" => font_id },
    });
    let mut page_ids = Vec::new();
    for text in pages {
      let content = Content {
        operations: vec![
          Operation::new("BT", vec![]),
          Operation::new("Tf", vec!["F1".into(), 12.into()]),
          Operation::new("Td", vec![72.into(), 720.into()]),
          Operation::new("Tj", vec![Object::string_literal(*text)]),
          Operation::new("ET", vec![]),
        ],
      };
      let content_id = doc.add_object(Stream::new(
        dictionary! {},
        content.encode().expect("encode content"),
      ));
      let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
      });
      page_ids.push(page_id);
    }
    let count = i64::try_from(page_ids.len()).expect("page count");
    doc.objects.insert(
      pages_id,
      Object::Dictionary(dictionary! {
        "Type" => "Pages",
        "Kids" => page_ids
          .into_iter()
          .map(Object::Reference)
          .collect::<Vec<_>>(),
        "Count" => count,
      }),
    );
    let catalog_id = doc.add_object(dictionary! {
      "Type" => "Catalog",
      "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.trailer.set(
      "ID",
      Object::Array(vec![
        Object::string_literal(b"PDFTEST000000001"),
        Object::string_literal(b"PDFTEST000000001"),
      ]),
    );
    if let Some(title) = title {
      let info_id = doc.add_object(dictionary! {
        "Title" => Object::string_literal(title),
      });
      doc.trailer.set("Info", info_id);
    }
    let mut bytes = Vec::new();
    // Classic xref table + trailer so corruption tests can target the table
    // while lopdf can still reconstruct it from the intact trailer.
    doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
    doc.save_to(&mut bytes).expect("save generated PDF");
    bytes
  }

  fn encrypt_pdf(bytes: &[u8], user_password: &str) -> Vec<u8> {
    use lopdf::{Document, EncryptionState, EncryptionVersion, Permissions};

    let mut doc = Document::load_mem(bytes).expect("load PDF to encrypt");
    let state = EncryptionState::try_from(EncryptionVersion::V1 {
      document: &doc,
      owner_password: "owner-secret",
      user_password,
      permissions: Permissions::default(),
    })
    .expect("build encryption state");
    doc.encrypt(&state).expect("encrypt PDF");
    let mut encrypted = Vec::new();
    doc.save_to(&mut encrypted).expect("save encrypted PDF");
    encrypted
  }

  fn test_meta(options: firecrawl_types::ScrapeOptions) -> ScrapeMeta {
    use crate::internal::InternalOptions;
    ScrapeMeta::new(
      "pdf-test".to_string(),
      "https://example.com/doc.pdf".to_string(),
      options,
      InternalOptions::default(),
    )
  }

  // ---- independent fallback (lopdf) --------------------------------------

  #[test]
  fn lopdf_fallback_reads_all_pages_and_caps_at_max_pages() {
    let bytes = build_pdf(
      &["ALPHA-PAGE", "BRAVO-PAGE", "CHARLIE-PAGE"],
      Some("Three Pages"),
    );
    let temp = temp_pdf("three.pdf", &bytes);

    let full = lopdf_fallback(&temp.0, None).expect("read three-page PDF");
    assert_eq!(full.total_pages, 3);
    assert_eq!(full.pages, 3);
    assert_eq!(full.title.as_deref(), Some("Three Pages"));
    assert!(full.markdown.contains("ALPHA-PAGE"), "{}", full.markdown);
    assert!(full.markdown.contains("BRAVO-PAGE"), "{}", full.markdown);
    assert!(full.markdown.contains("CHARLIE-PAGE"), "{}", full.markdown);

    let capped = lopdf_fallback(&temp.0, Some(2)).expect("read capped PDF");
    assert_eq!(capped.total_pages, 3);
    assert_eq!(capped.pages, 2);
    assert!(capped.markdown.contains("ALPHA-PAGE"));
    assert!(capped.markdown.contains("BRAVO-PAGE"));
    assert!(
      !capped.markdown.contains("CHARLIE-PAGE"),
      "{}",
      capped.markdown
    );

    // A zero cap is the invalid "no cap" value, like the original's falsy check.
    let uncapped = lopdf_fallback(&temp.0, Some(0)).expect("read uncapped PDF");
    assert_eq!(uncapped.pages, 3);
    assert!(uncapped.markdown.contains("CHARLIE-PAGE"));
  }

  #[test]
  fn lopdf_fallback_handles_empty_password_encryption_and_rejects_passwords() {
    let plain = build_pdf(&["ENCRYPTED-TEXT"], Some("Encrypted"));
    let open = temp_pdf("encrypted-open.pdf", &encrypt_pdf(&plain, ""));
    let fallback = lopdf_fallback(&open.0, None).expect("empty-password PDF opens");
    assert!(
      fallback.markdown.contains("ENCRYPTED-TEXT"),
      "{}",
      fallback.markdown
    );
    assert_eq!(fallback.title.as_deref(), Some("Encrypted"));

    let locked = temp_pdf("encrypted-locked.pdf", &encrypt_pdf(&plain, "secret"));
    let error = lopdf_fallback(&locked.0, None).expect_err("password-protected PDF fails");
    assert!(error.contains("password"), "{error}");
  }

  #[test]
  fn fallback_page_limit_matches_pdf_parse_max_pages() {
    assert_eq!(fallback_page_limit(24, Some(3)), 3);
    assert_eq!(fallback_page_limit(24, None), 24);
    assert_eq!(fallback_page_limit(24, Some(0)), 24);
    assert_eq!(fallback_page_limit(5000, None), PDF_PARSE_MAX_PAGES as i32);
    assert_eq!(fallback_page_limit(5000, Some(1001)), 1001);
    assert_eq!(fallback_page_limit(0, Some(3)), 0);
  }

  #[tokio::test]
  async fn extraction_reports_one_and_three_page_counts_with_max_pages() {
    let one = temp_pdf("one.pdf", &build_pdf(&["ONLY-PAGE"], Some("One Page")));
    let (markdown, metadata, _) =
      extract_pdf_path(&test_meta(Default::default()), &one.0, None, PdfMode::Auto)
        .await
        .expect("extract one-page PDF");
    assert!(markdown.unwrap_or_default().contains("ONLY-PAGE"));
    assert_eq!(metadata.num_pages, Some(1));
    assert_eq!(metadata.total_pages, Some(1));
    assert_eq!(metadata.title.as_deref(), Some("One Page"));

    let three_bytes = build_pdf(
      &["FIRST-PAGE", "SECOND-PAGE", "THIRD-PAGE"],
      Some("Three Pages"),
    );
    let three = temp_pdf("three-extract.pdf", &three_bytes);
    let (markdown, metadata, _) = extract_pdf_path(
      &test_meta(Default::default()),
      &three.0,
      None,
      PdfMode::Auto,
    )
    .await
    .expect("extract three-page PDF");
    let markdown = markdown.expect("three-page markdown");
    assert!(markdown.contains("FIRST-PAGE"));
    assert!(markdown.contains("SECOND-PAGE"));
    assert!(markdown.contains("THIRD-PAGE"));
    assert_eq!(metadata.num_pages, Some(3));
    assert_eq!(metadata.total_pages, Some(3));
    assert_eq!(metadata.title.as_deref(), Some("Three Pages"));

    // maxPages below the document length caps numPages but keeps totalPages.
    let (markdown, metadata, _) = extract_pdf_path(
      &test_meta(Default::default()),
      &three.0,
      Some(2),
      PdfMode::Auto,
    )
    .await
    .expect("extract capped three-page PDF");
    let markdown = markdown.expect("capped markdown");
    assert!(markdown.contains("FIRST-PAGE"));
    assert!(markdown.contains("SECOND-PAGE"));
    assert!(!markdown.contains("THIRD-PAGE"), "{markdown}");
    assert_eq!(metadata.num_pages, Some(2));
    assert_eq!(metadata.total_pages, Some(3));

    // An invalid zero cap behaves like no cap.
    let (_, metadata, _) = extract_pdf_path(
      &test_meta(Default::default()),
      &three.0,
      Some(0),
      PdfMode::Auto,
    )
    .await
    .expect("extract with zero cap");
    assert_eq!(metadata.num_pages, Some(3));
    assert_eq!(metadata.total_pages, Some(3));
  }

  #[test]
  fn reconcile_rejects_invalid_fallback_counts() {
    // A fallback that reports zero or negative pages processed can only lower
    // the count, never raise or keep it.
    assert_eq!(reconcile_page_count(3, Some(0)), 0);
    assert_eq!(reconcile_page_count(3, Some(-2)), -2);
    assert_eq!(reconcile_page_count(1, Some(3)), 1);
    assert_eq!(reconcile_page_count(3, Some(2)), 2);
  }

  #[tokio::test]
  async fn independent_fallback_recovers_a_pdf_with_a_damaged_xref_table() {
    // Damage every cross-reference entry while leaving the indirect objects
    // and trailer dictionary intact: the independent lopdf fallback rebuilds
    // the reference table by scanning objects.
    let valid = build_pdf(&["RECOVERED-BY-FALLBACK"], Some("Broken Xref"));
    let startxref = valid
      .windows(9)
      .rposition(|window| window == b"startxref")
      .expect("generated PDF has startxref");
    let trailer = valid[..startxref]
      .windows(7)
      .rposition(|window| window == b"trailer")
      .expect("generated PDF has a trailer");
    let xref = valid[..trailer]
      .windows(4)
      .rposition(|window| window == b"xref")
      .expect("generated PDF has an xref table");
    let mut damaged = valid.clone();
    for byte in &mut damaged[xref + 4..trailer] {
      *byte = b'X';
    }
    let broken = temp_pdf("broken-xref.pdf", &damaged);

    let fallback = fallback_extract(&broken.0, None, Duration::from_millis(5_000))
      .await
      .expect("independent fallback recovers the damaged-xref PDF");
    assert_eq!(fallback.total_pages, 1);
    assert_eq!(fallback.pages, 1);
    assert!(
      fallback.markdown.contains("RECOVERED-BY-FALLBACK"),
      "{}",
      fallback.markdown
    );

    let (markdown, metadata, _) = extract_pdf_path(
      &test_meta(Default::default()),
      &broken.0,
      None,
      PdfMode::Auto,
    )
    .await
    .expect("extract damaged-xref PDF");
    assert!(
      markdown
        .unwrap_or_default()
        .contains("RECOVERED-BY-FALLBACK")
    );
    assert_eq!(metadata.total_pages, Some(1));
  }

  #[tokio::test]
  async fn malformed_garbage_fails_both_native_and_fallback() {
    let garbage = temp_pdf("garbage.pdf", b"%PDF-1.4\nthis is not a PDF body\n");
    assert!(firecrawl_core::parsers::pdf::process_pdf_file(&garbage.0, None).is_err());
    assert!(
      fallback_extract(&garbage.0, None, Duration::from_millis(5_000))
        .await
        .is_err()
    );
    // An exhausted request budget fails immediately without running a parser.
    let expired = fallback_extract(&garbage.0, None, Duration::ZERO)
      .await
      .expect_err("zero fallback budget times out");
    assert!(expired.contains("timed out"));
    // Auto extraction does not panic or invent text; it reports no pages.
    let (markdown, metadata, _) = extract_pdf_path(
      &test_meta(Default::default()),
      &garbage.0,
      None,
      PdfMode::Auto,
    )
    .await
    .expect("malformed extraction returns an empty result");
    assert!(markdown.is_none());
    assert_eq!(metadata.total_pages, None);
  }

  #[tokio::test]
  async fn encrypted_pdf_is_extracted_when_the_user_password_is_empty() {
    let plain = build_pdf(&["SECRET-PAGE"], Some("Encrypted"));
    let open = temp_pdf("open-encrypted.pdf", &encrypt_pdf(&plain, ""));
    let (markdown, metadata, _) =
      extract_pdf_path(&test_meta(Default::default()), &open.0, None, PdfMode::Auto)
        .await
        .expect("extract empty-password encrypted PDF");
    assert!(markdown.unwrap_or_default().contains("SECRET-PAGE"));
    assert_eq!(metadata.num_pages, Some(1));
    assert_eq!(metadata.total_pages, Some(1));
    assert_eq!(metadata.title.as_deref(), Some("Encrypted"));

    let locked = temp_pdf("locked-encrypted.pdf", &encrypt_pdf(&plain, "secret"));
    let (markdown, metadata, _) = extract_pdf_path(
      &test_meta(Default::default()),
      &locked.0,
      None,
      PdfMode::Auto,
    )
    .await
    .expect("password-protected extraction returns an empty result");
    assert!(markdown.is_none());
    assert_eq!(metadata.total_pages, None);
  }

  #[tokio::test]
  async fn scanned_pdf_requires_ocr_in_fast_mode() {
    let path = fixture("parse-scanned.pdf");
    let path = path.to_str().expect("fixture path");
    let failure = extract_pdf_path(&test_meta(Default::default()), path, None, PdfMode::Fast)
      .await
      .expect_err("fast mode refuses scanned PDFs");
    assert!(matches!(
      failure,
      ScrapeFailure::PdfOcrRequired { ref pdf_kind }
        if pdf_kind == "Scanned" || pdf_kind == "ImageBased"
    ));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_PDF_OCR_REQUIRED")
    );

    // The pure-Rust text fallback finds no text in an image-only PDF; the
    // scanned path goes to OCR instead of treating it as text-based.
    let fallback = lopdf_fallback(path, None).expect("lopdf loads scanned PDF");
    assert!(fallback.markdown.trim().is_empty());
    assert_eq!(fallback.total_pages, 1);
  }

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
  fn fallback_budget_uses_remaining_request_time() {
    // Remaining request budget, not the original timeout, bounds the
    // fallback.
    assert_eq!(
      fallback_budget(Some(5_000), Duration::from_millis(2_000)),
      Duration::from_millis(3_000)
    );
    // Exhausted or overrun request budgets collapse to zero.
    assert_eq!(
      fallback_budget(Some(5_000), Duration::from_millis(5_000)),
      Duration::ZERO
    );
    assert_eq!(
      fallback_budget(Some(5_000), Duration::from_millis(9_000)),
      Duration::ZERO
    );
    // Long request timeouts still cap at the upstream 60-second worker
    // timeout.
    assert_eq!(
      fallback_budget(Some(120_000), Duration::ZERO),
      FALLBACK_TIMEOUT
    );
    // An unset timeout uses the pipeline's 5-minute default, minus elapsed.
    assert_eq!(fallback_budget(None, Duration::ZERO), FALLBACK_TIMEOUT);
    assert_eq!(
      fallback_budget(None, Duration::from_millis(250_000)),
      Duration::from_secs(50)
    );
    assert_eq!(
      fallback_budget(None, Duration::from_millis(280_000)),
      Duration::from_secs(20)
    );
  }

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

  // ---- public entry points: upload and URL PDF inputs ---------------------

  use crate::internal::{InternalOptions, UploadedFile, UploadedFileKind};
  use firecrawl_types::options::{Format, ScrapeOptions};
  use firecrawl_types::{Config, Document};

  fn pdf_config() -> Config {
    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config.proxy_server = None;
    config.playwright_microservice_url = None;
    config
  }

  fn uploaded_pdf(filename: &str, bytes: &[u8]) -> InternalOptions {
    InternalOptions {
      is_parse: true,
      unnormalized_source_url: Some(filename.to_string()),
      uploaded_file: Some(UploadedFile {
        filename: filename.to_string(),
        content_type: Some("application/pdf".to_string()),
        kind: UploadedFileKind::Pdf,
        data: bytes.to_vec(),
      }),
      ..InternalOptions::default()
    }
  }

  async fn serve_pdf_once(bytes: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let addr = listener.local_addr().expect("fixture address");
    let url = format!("http://{addr}/doc.pdf");
    let server = tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.expect("accept request");
      let mut request = Vec::new();
      let mut buf = [0u8; 1024];
      while !request.ends_with(b"\r\n\r\n") {
        let received = socket.read(&mut buf).await.expect("read request");
        if received == 0 {
          break;
        }
        request.extend_from_slice(&buf[..received]);
      }
      let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
      )
      .into_bytes();
      response.extend_from_slice(&bytes);
      socket.write_all(&response).await.expect("write fixture");
    });
    (url, server)
  }

  async fn scrape_pdf_url(
    bytes: Vec<u8>,
    options: ScrapeOptions,
    config: &Config,
  ) -> Result<Document, ScrapeFailure> {
    let (url, server) = serve_pdf_once(bytes).await;
    let result = crate::scrape(
      "pdf-url".to_string(),
      url,
      options,
      InternalOptions::default(),
      config,
    )
    .await;
    server.await.expect("fixture response");
    result
  }

  async fn scrape_pdf_upload(
    filename: &str,
    bytes: &[u8],
    options: ScrapeOptions,
    config: &Config,
  ) -> Result<Document, ScrapeFailure> {
    crate::scrape(
      "pdf-upload".to_string(),
      format!("https://parse.firecrawl.dev/uploads/{filename}"),
      options,
      uploaded_pdf(filename, bytes),
      config,
    )
    .await
  }

  fn markdown_only() -> ScrapeOptions {
    ScrapeOptions {
      formats: vec![Format::markdown()],
      ..ScrapeOptions::default()
    }
  }

  #[tokio::test]
  async fn readable_pdf_upload_and_url_share_extraction_and_metadata() {
    let config = pdf_config();
    let text = std::fs::read(fixture("parse-text.pdf")).expect("read fixture");
    let expected_title = firecrawl_core::parsers::pdf::detect_pdf_file(
      fixture("parse-text.pdf").to_str().expect("path"),
    )
    .ok()
    .and_then(|detected| detected.title);

    let upload = scrape_pdf_upload("parse-text.pdf", &text, markdown_only(), &config)
      .await
      .expect("readable PDF upload");
    assert!(
      upload
        .markdown
        .as_deref()
        .is_some_and(|markdown| markdown.contains("Quarterly Field Notes"))
    );
    assert_eq!(upload.metadata.num_pages, Some(1));
    assert_eq!(upload.metadata.total_pages, Some(1));
    assert_eq!(upload.metadata.title, expected_title);
    assert_eq!(
      upload.metadata.content_type.as_deref(),
      Some("application/pdf")
    );

    let url = scrape_pdf_url(text, markdown_only(), &config)
      .await
      .expect("readable PDF URL");
    assert!(
      url
        .markdown
        .as_deref()
        .is_some_and(|markdown| markdown.contains("Quarterly Field Notes"))
    );
    assert_eq!(url.metadata.num_pages, Some(1));
    assert_eq!(url.metadata.total_pages, Some(1));
    assert_eq!(url.metadata.title, expected_title);
  }

  #[tokio::test]
  async fn grouped_header_order_and_numeric_cells_survive_public_scrape() {
    let config = Config {
      pdf_source_text: true,
      ..pdf_config()
    };
    let tables = std::fs::read(fixture("parse-tables.pdf")).expect("read tables fixture");
    for document in [
      scrape_pdf_upload("parse-tables.pdf", &tables, markdown_only(), &config)
        .await
        .expect("tables upload"),
      scrape_pdf_url(tables, markdown_only(), &config)
        .await
        .expect("tables URL"),
    ] {
      let markdown = document.markdown.as_deref().expect("tables markdown");
      let region = markdown.find("Region").expect("Region header");
      let sales = markdown.find("Sales").expect("Sales header");
      let north = markdown.find("North").expect("North row");
      assert!(region < sales, "Region must precede Sales: {markdown}");
      assert!(
        sales < north,
        "headers must precede numeric rows: {markdown}"
      );
      assert!(
        markdown.contains("Region\nSales"),
        "grouped header order: {markdown}"
      );
      assert!(
        markdown.contains("North120135"),
        "numeric cells preserved: {markdown}"
      );
      assert!(markdown.contains("Pears17"), "numeric cells: {markdown}");
      assert_eq!(document.metadata.title.as_deref(), Some("parse-tables.pdf"));
      assert_eq!(document.metadata.num_pages, Some(1));
      assert_eq!(document.metadata.total_pages, Some(1));
    }
  }

  #[tokio::test]
  async fn encrypted_and_malformed_pdf_uploads_and_urls_match_error_variants() {
    let config = pdf_config();
    let plain = build_pdf(&["FALLBACK-SECRET"], Some("Encrypted"));
    let open = encrypt_pdf(&plain, "");
    let locked = encrypt_pdf(&plain, "secret");
    let garbage = b"%PDF-1.4\nthis is not a PDF body\n".to_vec();

    // Empty user password: both input paths extract through the independent
    // parser when the native one cannot read the encryption.
    for document in [
      scrape_pdf_upload("open.pdf", &open, markdown_only(), &config)
        .await
        .expect("empty-password encrypted upload"),
      scrape_pdf_url(open, markdown_only(), &config)
        .await
        .expect("empty-password encrypted URL"),
    ] {
      assert!(
        document
          .markdown
          .as_deref()
          .is_some_and(|markdown| markdown.contains("FALLBACK-SECRET")),
        "encrypted markdown: {:?}",
        document.markdown
      );
      assert_eq!(document.metadata.num_pages, Some(1));
      assert_eq!(document.metadata.total_pages, Some(1));
      assert_eq!(document.metadata.title.as_deref(), Some("Encrypted"));
    }

    // Password-protected and malformed inputs exhaust the PDF engine.
    for (filename, bytes) in [("locked.pdf", locked), ("garbage.pdf", garbage)] {
      let upload = scrape_pdf_upload(filename, &bytes, markdown_only(), &config)
        .await
        .expect_err("invalid upload must fail");
      assert!(
        matches!(upload, ScrapeFailure::NoEnginesLeft { .. }),
        "{filename} upload: {upload:?}"
      );
      let url = scrape_pdf_url(bytes, markdown_only(), &config)
        .await
        .expect_err("invalid URL must fail");
      assert!(
        matches!(url, ScrapeFailure::NoEnginesLeft { .. }),
        "{filename} URL: {url:?}"
      );
    }
  }

  #[tokio::test]
  async fn scanned_pdf_uploads_and_urls_report_ocr_required_in_fast_mode() {
    let config = pdf_config();
    let scanned = std::fs::read(fixture("parse-scanned.pdf")).expect("read scanned fixture");
    let options = ScrapeOptions {
      parsers: Some(vec![Parser::Pdf {
        mode: PdfMode::Fast,
        max_pages: None,
      }]),
      formats: vec![Format::markdown()],
      ..ScrapeOptions::default()
    };
    for result in [
      scrape_pdf_upload("parse-scanned.pdf", &scanned, options.clone(), &config).await,
      scrape_pdf_url(scanned, options, &config).await,
    ] {
      let failure = result.expect_err("fast mode must require OCR for scanned PDFs");
      assert!(matches!(
        failure,
        ScrapeFailure::PdfOcrRequired { ref pdf_kind }
          if pdf_kind == "Scanned" || pdf_kind == "ImageBased"
      ));
      assert_eq!(
        failure.code().map(|code| code.as_str()),
        Some("SCRAPE_PDF_OCR_REQUIRED")
      );
    }
  }

  #[tokio::test]
  async fn pdf_metadata_serializes_absent_fields_as_omitted_and_tracks_page_caps() {
    let config = pdf_config();
    let three = build_pdf(&["PAGE-A", "PAGE-B", "PAGE-C"], Some("Metadata Pages"));
    let options = ScrapeOptions {
      parsers: Some(vec![Parser::Pdf {
        mode: PdfMode::Auto,
        max_pages: Some(2),
      }]),
      formats: vec![Format::markdown()],
      ..ScrapeOptions::default()
    };
    let document = scrape_pdf_upload("three.pdf", &three, options, &config)
      .await
      .expect("three-page upload");
    let json = serde_json::to_value(&document).expect("serialize document");
    let metadata = json.get("metadata").expect("metadata object");
    assert_eq!(metadata.get("numPages"), Some(&serde_json::json!(2)));
    assert_eq!(metadata.get("totalPages"), Some(&serde_json::json!(3)));
    assert_eq!(
      metadata.get("title"),
      Some(&serde_json::json!("Metadata Pages"))
    );
    assert!(
      !metadata
        .as_object()
        .expect("metadata")
        .contains_key("error"),
      "absent error must be omitted, not null: {metadata}"
    );

    // A PDF without /Info /Title leaves title absent rather than empty.
    let untitled = build_pdf(&["NO-TITLE"], None);
    let document = scrape_pdf_upload("untitled.pdf", &untitled, markdown_only(), &config)
      .await
      .expect("untitled upload");
    let json = serde_json::to_value(&document).expect("serialize document");
    let metadata = json.get("metadata").expect("metadata object");
    assert!(
      !metadata
        .as_object()
        .expect("metadata")
        .contains_key("title"),
      "absent title must be omitted, not null: {metadata}"
    );
    assert_eq!(metadata.get("numPages"), Some(&serde_json::json!(1)));
    assert_eq!(metadata.get("totalPages"), Some(&serde_json::json!(1)));
  }

  #[tokio::test]
  async fn pdf_engine_prefetch_error_variants_are_preserved() {
    // Non-PDF bytes behind a PDF upload name keep PDFPrefetchFailed.
    let config = pdf_config();
    let failure = scrape_pdf_upload(
      "spoof.pdf",
      b"<html>not a pdf</html>",
      markdown_only(),
      &config,
    )
    .await
    .expect_err("spoof upload fails");
    assert!(matches!(failure, ScrapeFailure::PdfPrefetchFailed));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_PDF_PREFETCH_FAILED")
    );

    // A PDF whose page budget exceeds the request timeout reports
    // PDFInsufficientTime with the page-derived minimum.
    let pages: Vec<&str> = vec!["BUDGET-PAGE"; 10];
    let ten = build_pdf(&pages, None);
    let options = ScrapeOptions {
      timeout: Some(500),
      formats: vec![Format::markdown()],
      ..ScrapeOptions::default()
    };
    let failure = scrape_pdf_upload("ten.pdf", &ten, options, &config)
      .await
      .expect_err("insufficient timeout");
    assert!(matches!(
      failure,
      ScrapeFailure::PdfInsufficientTime {
        page_count: 10,
        min_timeout: 6_500,
        min_timeout_seconds: 7,
        generous_seconds: 11,
      }
    ));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_PDF_INSUFFICIENT_TIME_ERROR")
    );
  }
}
