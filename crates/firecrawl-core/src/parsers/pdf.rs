use pdf_inspector::{PdfOptions, PdfType, process_pdf_with_options as rust_process_pdf};

#[derive(Debug, Clone)]
pub struct PdfProcessOutput {
  pub pdf_type: String,
  pub markdown: Option<String>,
  pub page_count: i32,
  pub processing_time_ms: f64,
  pub pages_needing_ocr: Vec<i32>,
  pub title: Option<String>,
  pub confidence: f64,
  pub is_complex: bool,
}

fn pdf_type_str(t: PdfType) -> &'static str {
  match t {
    PdfType::TextBased => "TextBased",
    PdfType::Scanned => "Scanned",
    PdfType::ImageBased => "ImageBased",
    PdfType::Mixed => "Mixed",
  }
}

fn to_output(result: pdf_inspector::PdfProcessResult) -> PdfProcessOutput {
  PdfProcessOutput {
    pdf_type: pdf_type_str(result.pdf_type).to_string(),
    markdown: result.markdown,
    page_count: result.page_count as i32,
    processing_time_ms: result.processing_time_ms as f64,
    pages_needing_ocr: result.pages_needing_ocr.iter().map(|&p| p as i32).collect(),
    title: result.title,
    confidence: result.confidence as f64,
    is_complex: result.layout.is_complex,
  }
}

pub fn process_pdf_file(path: &str, max_pages: Option<u32>) -> Result<PdfProcessOutput, String> {
  tracing::info!(max_pages = ?max_pages, "starting PDF processing");

  let mut opts = PdfOptions::new();
  // The header/footer heuristic groups lines with different page or record numbers.
  // On sparse documents it can remove the only text that identifies each page.
  opts.markdown.strip_headers_footers = false;
  let opts = match max_pages {
    Some(n) if n > 0 => opts.pages(1..=n),
    _ => opts,
  };

  let result = rust_process_pdf(path, opts).map_err(|e| {
    tracing::error!(error = %e, "PDF processing failed");
    format!("Failed to process PDF: {e}")
  })?;

  tracing::info!(
    pdf_type = pdf_type_str(result.pdf_type),
    page_count = result.page_count,
    confidence = %result.confidence,
    is_complex = result.layout.is_complex,
    "PDF processing complete"
  );

  Ok(to_output(result))
}

pub fn detect_pdf_file(path: &str) -> Result<PdfProcessOutput, String> {
  tracing::info!("starting PDF detection");

  let result = rust_process_pdf(path, PdfOptions::detect_only()).map_err(|e| {
    tracing::error!(error = %e, "PDF detection failed");
    format!("Failed to detect PDF: {e}")
  })?;

  tracing::info!(
    pdf_type = pdf_type_str(result.pdf_type),
    page_count = result.page_count,
    confidence = %result.confidence,
    "PDF detection complete"
  );

  Ok(to_output(result))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn keeps_numbered_content_on_each_pdf_page() -> Result<(), String> {
    let path = concat!(
      env!("CARGO_MANIFEST_DIR"),
      "/../../scripts/parity/fx/parse-multipage.pdf"
    );
    let full = process_pdf_file(path, None)?;
    assert_eq!(full.page_count, 24);
    let markdown = full.markdown.ok_or("full PDF Markdown missing")?;
    for page in 1..=24 {
      assert!(
        markdown.contains(&format!("PAGE-EVIDENCE-{page:03}")),
        "missing content from page {page}"
      );
    }
    let capped = process_pdf_file(path, Some(3))?;
    let markdown = capped.markdown.ok_or("capped PDF Markdown missing")?;
    for page in 1..=3 {
      assert!(markdown.contains(&format!("PAGE-EVIDENCE-{page:03}")));
    }
    assert!(!markdown.contains("PAGE-EVIDENCE-004"));
    Ok(())
  }

  #[test]
  fn scanned_pdf_reports_ocr_pages_and_titles_map_to_metadata() -> Result<(), String> {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/parity/fx");
    let scanned = process_pdf_file(&format!("{root}/parse-scanned.pdf"), None)?;
    assert_eq!(scanned.page_count, 1);
    assert!(
      scanned.pdf_type == "Scanned" || scanned.pdf_type == "ImageBased",
      "scanned type: {}",
      scanned.pdf_type
    );
    assert_eq!(scanned.pages_needing_ocr, vec![1]);

    let detected = detect_pdf_file(&format!("{root}/parse-tables.pdf"))?;
    assert_eq!(detected.page_count, 1);
    assert_eq!(detected.title.as_deref(), Some("parse-tables.pdf"));

    // The capped extraction still reports the document's total page count
    // while keeping only the requested pages in the markdown.
    let capped = process_pdf_file(&format!("{root}/parse-multipage.pdf"), Some(3))?;
    assert_eq!(capped.page_count, 24);
    assert_eq!(capped.title, None);
    Ok(())
  }
}
