//! OCR for scanned PDFs. Upstream sends these to a cloud service; this port
//! renders the pages with `pdftoppm` (Poppler) and reads them with
//! `tesseract`, both of which the Docker image ships.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use futures::StreamExt;
use tokio::process::Command;

/// Dots per inch the pages are rendered at; Tesseract works best near 300,
/// and 200 halves the time with little loss on ordinary print.
const RENDER_DPI: &str = "200";

/// Pages read at once.
const PAGE_CONCURRENCY: usize = 2;

/// Reads the text of a scanned PDF, at most `pages` pages of it. `None` means
/// no text was found or the tools are not installed, which is logged.
pub async fn ocr_pdf(pdf: &str, pages: u32, languages: &str) -> Option<String> {
  let dir = std::env::temp_dir().join(format!("firecrawl-ocr-{}", uuid::Uuid::now_v7()));
  if let Err(error) = tokio::fs::create_dir(&dir).await {
    tracing::warn!(%error, "Failed to create the OCR directory");
    return None;
  }
  // Removes the pages even when the request times out mid-way.
  let dir = RemoveOnDrop(dir);
  match read_pages(pdf, pages, languages, &dir.0).await {
    Ok(text) => Some(text).filter(|text| !text.is_empty()),
    Err(error) => {
      tracing::warn!(error, "OCR failed");
      None
    }
  }
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
  fn drop(&mut self) {
    if let Err(error) = std::fs::remove_dir_all(&self.0) {
      tracing::warn!(%error, "Failed to remove the OCR directory");
    }
  }
}

async fn read_pages(pdf: &str, pages: u32, languages: &str, dir: &Path) -> Result<String, String> {
  let mut render = Command::new("pdftoppm");
  render
    .args(["-r", RENDER_DPI, "-gray", "-png", "-l", &pages.to_string()])
    .arg(pdf)
    .arg(dir.join("page"));
  run(render, "pdftoppm").await?;

  let mut images: Vec<PathBuf> = std::fs::read_dir(dir)
    .map_err(|error| error.to_string())?
    .filter_map(|entry| Some(entry.ok()?.path()))
    .collect();
  // pdftoppm pads the page numbers, so names sort in page order.
  images.sort();

  let texts: Vec<Result<String, String>> = futures::stream::iter(images)
    .map(|image| async move {
      let mut read = Command::new("tesseract");
      read
        .arg(image)
        .args(["stdout", "-l", languages])
        .env("OMP_THREAD_LIMIT", "1");
      run(read, "tesseract").await
    })
    .buffered(PAGE_CONCURRENCY)
    .collect()
    .await;
  let texts = texts.into_iter().collect::<Result<Vec<String>, String>>()?;
  let texts: Vec<&str> = texts
    .iter()
    .map(|text| text.trim_matches(|c: char| c.is_whitespace() || c == '\u{c}'))
    .filter(|text| !text.is_empty())
    .collect();
  Ok(texts.join("\n\n"))
}

/// Runs a tool to completion. It is killed if the scrape is cancelled.
async fn run(mut command: Command, name: &str) -> Result<String, String> {
  let output = command
    .stdin(Stdio::null())
    .kill_on_drop(true)
    .output()
    .await
    .map_err(|error| match error.kind() {
      ErrorKind::NotFound => {
        format!("{name} is not installed; scanned PDFs need poppler-utils and tesseract-ocr")
      }
      _ => format!("{name}: {error}"),
    })?;
  if !output.status.success() {
    let reason = String::from_utf8_lossy(&output.stderr);
    return Err(format!(
      "{name} failed ({}): {}",
      output.status,
      reason.trim()
    ));
  }
  Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_missing_tool_is_named() {
    let error = run(Command::new("no-such-tool-here"), "no-such-tool-here").await;
    assert!(error.is_err_and(|error| error.contains("not installed")));
  }
}
