//! OCR for scanned PDFs. Upstream sends these to a cloud service; this port
//! renders the pages with `pdftoppm` (Poppler) and reads them with
//! `tesseract`, both of which the Docker image ships.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use futures::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

/// Dots per inch the pages are rendered at; Tesseract works best near 300,
/// and 200 halves the time with little loss on ordinary print.
const RENDER_DPI: &str = "200";

/// Pages read at once.
const PAGE_CONCURRENCY: usize = 2;
// Shared by PDF rasterization, recognition and the isolated text fallback.
static DOCUMENT_TOOL_SLOTS: Semaphore = Semaphore::const_new(4);
const MAX_TOOL_STDOUT: u64 = 32 * 1024 * 1024;
const MAX_TOOL_STDERR: u64 = 1024 * 1024;

/// Reads the text of a scanned PDF, at most `pages` pages of it. `None` means
/// no text was found or the tools are not installed, which is logged.
pub async fn ocr_pdf(pdf: &str, pages: u32, languages: &str) -> Option<String> {
  let texts = ocr_pdf_pages(pdf, (1..=pages).collect(), languages).await;
  let text = texts
    .into_iter()
    .map(|(_, text)| text)
    .collect::<Vec<_>>()
    .join("\n\n");
  (!text.is_empty()).then_some(text)
}

/// Run OCR only on the specified one-based page numbers. Individual page
/// failures preserve the other results, and rendering is bounded across jobs.
pub(crate) async fn ocr_pdf_pages(
  pdf: &str,
  pages: Vec<u32>,
  languages: &str,
) -> Vec<(u32, String)> {
  let dir = std::env::temp_dir().join(format!("firecrawl-ocr-{}", uuid::Uuid::now_v7()));
  if let Err(error) = tokio::fs::create_dir(&dir).await {
    tracing::warn!(%error, "Failed to create the OCR directory");
    return Vec::new();
  }
  let dir = RemoveOnDrop(dir);
  let path = &dir.0;
  futures::stream::iter(pages)
    .map(|page| async move {
      match read_page(pdf, page, languages, path).await {
        Ok(text) if !text.is_empty() => Some((page, text)),
        Ok(_) => None,
        Err(error) => {
          tracing::warn!(page, %error, "OCR page failed");
          None
        }
      }
    })
    .buffered(PAGE_CONCURRENCY)
    .filter_map(|result| async move { result })
    .collect()
    .await
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
  fn drop(&mut self) {
    if let Err(error) = std::fs::remove_dir_all(&self.0) {
      tracing::warn!(%error, "Failed to remove the OCR directory");
    }
  }
}

async fn read_page(pdf: &str, page: u32, languages: &str, dir: &Path) -> Result<String, String> {
  let prefix = dir.join(format!("page-{page}"));
  let image = prefix.with_extension("png");
  let mut render = Command::new("pdftoppm");
  render
    .args([
      "-r",
      RENDER_DPI,
      "-gray",
      "-png",
      "-singlefile",
      "-f",
      &page.to_string(),
      "-l",
      &page.to_string(),
    ])
    .arg(pdf)
    .arg(prefix);
  run(render, "pdftoppm").await?;
  let text = ocr_image(&image, languages).await;
  let _ = tokio::fs::remove_file(&image).await;
  text
}

/// Read one raster image using the same bounded OCR process as scanned PDFs.
pub(crate) async fn ocr_image(image: &Path, languages: &str) -> Result<String, String> {
  let mut read = Command::new("tesseract");
  read
    .arg(image)
    .args(["stdout", "-l", languages])
    .env("OMP_THREAD_LIMIT", "1");
  let text = run(read, "tesseract").await?;
  Ok(
    text
      .trim_matches(|c: char| c.is_whitespace() || c == '\u{c}')
      .to_string(),
  )
}

/// Runs a tool to completion. It is killed if the scrape is cancelled.
pub(crate) async fn run(mut command: Command, name: &str) -> Result<String, String> {
  let _permit = DOCUMENT_TOOL_SLOTS
    .acquire()
    .await
    .map_err(|error| error.to_string())?;
  let mut child = command
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .map_err(|error| match error.kind() {
      ErrorKind::NotFound => {
        format!("{name} is not installed; scanned PDFs need poppler-utils and tesseract-ocr")
      }
      _ => format!("{name}: {error}"),
    })?;
  let stdout = child.stdout.take().ok_or("missing tool stdout")?;
  let stderr = child.stderr.take().ok_or("missing tool stderr")?;
  let (stdout, stderr, status) = tokio::try_join!(
    read_limited(stdout, MAX_TOOL_STDOUT),
    read_limited(stderr, MAX_TOOL_STDERR),
    async { child.wait().await.map_err(|error| error.to_string()) }
  )?;
  if !status.success() {
    let reason = String::from_utf8_lossy(&stderr);
    return Err(format!("{name} failed ({}): {}", status, reason.trim()));
  }
  Ok(String::from_utf8_lossy(&stdout).into_owned())
}

async fn read_limited(reader: impl AsyncRead + Unpin, limit: u64) -> Result<Vec<u8>, String> {
  let mut bytes = Vec::new();
  reader
    .take(limit.saturating_add(1))
    .read_to_end(&mut bytes)
    .await
    .map_err(|error| error.to_string())?;
  if bytes.len() as u64 > limit {
    return Err("document tool output exceeded its size limit".to_string());
  }
  Ok(bytes)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_missing_tool_is_named() {
    let error = run(Command::new("no-such-tool-here"), "no-such-tool-here").await;
    assert!(error.is_err_and(|error| error.contains("not installed")));
  }

  #[tokio::test]
  async fn captured_tool_output_is_bounded() {
    assert_eq!(
      read_limited(b"abc".as_slice(), 3).await.ok(),
      Some(b"abc".to_vec())
    );
    assert!(read_limited(b"abcd".as_slice(), 3).await.is_err());
  }
}
