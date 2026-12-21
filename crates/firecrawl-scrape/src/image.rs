//! Raster image OCR for self-hosted deployments. Network downloads and uploads
//! share signature validation, size limits and the bounded Tesseract worker.

use firecrawl_types::{ProxyUsed, ScrapeFailure};

use crate::download;
use crate::meta::ScrapeMeta;
use crate::{EngineScrapeResult, md_html};

pub const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;

/// File signatures take precedence over server-provided MIME types and names.
pub(crate) fn image_content_type(data: &[u8]) -> Option<&'static str> {
  if data.starts_with(b"\x89PNG\r\n\x1a\n") {
    Some("image/png")
  } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
    Some("image/jpeg")
  } else if data.starts_with(b"II\x2a\x00") || data.starts_with(b"MM\x00\x2a") {
    Some("image/tiff")
  } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
    Some("image/gif")
  } else if data.starts_with(b"BM") {
    Some("image/bmp")
  } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
    Some("image/webp")
  } else if data.starts_with(b"\x00\x00\x00\x0cjP  \r\n\x87\n")
    || data.starts_with(&[0xff, 0x4f, 0xff, 0x51])
  {
    Some("image/jp2")
  } else if data.get(4..8) == Some(b"ftyp") && matches!(data.get(8..12), Some(b"avif" | b"avis")) {
    Some("image/avif")
  } else {
    None
  }
}

struct TemporaryImage(std::path::PathBuf);

impl Drop for TemporaryImage {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(&self.0);
  }
}

pub(crate) async fn recognize_image(
  meta: &ScrapeMeta,
  url: String,
  status_code: i32,
  data: &[u8],
) -> Result<EngineScrapeResult, ScrapeFailure> {
  if data.len() as u64 > MAX_IMAGE_BYTES {
    return Err(ScrapeFailure::unsupported_file(
      "image exceeds the 50 MiB file size limit",
    ));
  }
  let content_type = image_content_type(data)
    .ok_or_else(|| ScrapeFailure::unsupported_file("unrecognized raster image signature"))?;
  let extension =
    crate::formats::image_extension_from_content_type(Some(content_type)).unwrap_or(".image");
  let temp = TemporaryImage(std::env::temp_dir().join(format!(
    "firecrawl-image-{}{extension}",
    uuid::Uuid::now_v7()
  )));
  tokio::fs::write(&temp.0, data)
    .await
    .map_err(|error| ScrapeFailure::Unknown {
      inner: format!("could not write image: {error}"),
    })?;
  let text = crate::ocr::ocr_image(&temp.0, &meta.ocr_languages)
    .await
    .map_err(|inner| ScrapeFailure::Unknown { inner })?;
  if text.is_empty() {
    return Err(ScrapeFailure::EngineUnsuccessful {
      engine: "image".to_string(),
    });
  }
  use base64::Engine as _;
  Ok(EngineScrapeResult {
    url,
    raw_base64: meta
      .options
      .has_format("rawBase64")
      .then(|| base64::engine::general_purpose::STANDARD.encode(data)),
    html: md_html::markdown_to_html(&text),
    markdown: Some(text),
    status_code,
    content_type: Some(content_type.to_string()),
    proxy_used: ProxyUsed::Basic,
    ..Default::default()
  })
}

pub(crate) async fn scrape_image(meta: &ScrapeMeta) -> Result<EngineScrapeResult, ScrapeFailure> {
  if !meta.image_ocr_for_url {
    return Err(ScrapeFailure::unsupported_file(
      "image OCR is disabled for this request",
    ));
  }
  let file = download::fetch_file_to_buffer(meta, Some(MAX_IMAGE_BYTES)).await?;
  recognize_image(meta, file.url, file.status_code, &file.bytes).await
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn detects_raster_signatures_without_trusting_headers() {
    assert_eq!(image_content_type(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
    assert_eq!(
      image_content_type(b"RIFF\x00\x00\x00\x00WEBP"),
      Some("image/webp")
    );
    assert_eq!(image_content_type(b"<html>invalid image</html>"), None);
    assert_eq!(image_content_type(b"RIFF"), None);
  }
}
