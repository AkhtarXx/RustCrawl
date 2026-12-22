//! Raster image OCR for self-hosted deployments, including the OCR gate of
//! `lib/image-ocr-gate.ts`. Network downloads and uploads share signature
//! validation, size limits and the bounded Tesseract worker.

use firecrawl_types::options::Parser;
use firecrawl_types::{ProxyUsed, ScrapeFailure};

use crate::download;
use crate::formats::sniff_image_content_type;
use crate::meta::{Engine, ScrapeMeta};
use crate::{EngineScrapeResult, md_html};

pub const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;

/// `shouldParseImages`: whether the request's `parsers` allow raster image
/// OCR. An absent list defaults to including the image parser; a list without
/// `image` (for example only `pdf`) turns it off.
pub fn should_parse_images(parsers: Option<&[Parser]>) -> bool {
  parsers.is_none_or(|parsers| parsers.iter().any(|parser| matches!(parser, Parser::Image)))
}

/// `isImageOcrEnabled`: raster image OCR is available whenever the deployment
/// enables a non-cache engine with the `image` capability. In this port the
/// only image-capable engine is [`Engine::Image`], which is enabled exactly
/// when the deployment enables image OCR, so availability is read from the
/// enabled-engine list rather than re-checking configuration flags.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_image_ocr_enabled(enabled_engines: &[Engine]) -> bool {
  enabled_engines.contains(&Engine::Image)
}

/// `imageOcrGate`: the per-scrape answer folding the request's parsers (or an
/// image upload, which always counts) with the enabled image engine.
#[cfg_attr(not(test), allow(dead_code))]
pub fn image_ocr_gate(
  parsers: Option<&[Parser]>,
  uploaded_image: bool,
  enabled_engines: &[Engine],
) -> bool {
  (should_parse_images(parsers) || uploaded_image) && is_image_ocr_enabled(enabled_engines)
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
  let content_type = sniff_image_content_type(data)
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
  if !meta.image_ocr_for_url || !should_parse_images(meta.options.parsers.as_deref()) {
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
  use crate::internal::{InternalOptions, UploadedFile, UploadedFileKind};
  use firecrawl_types::options::{PdfMode, ScrapeOptions};
  use firecrawl_types::{Config, Document};

  #[test]
  fn detects_raster_signatures_without_trusting_headers() {
    assert_eq!(
      sniff_image_content_type(b"\x89PNG\r\n\x1a\n"),
      Some("image/png")
    );
    assert_eq!(
      sniff_image_content_type(b"RIFF\x00\x00\x00\x00WEBP"),
      Some("image/webp")
    );
    assert_eq!(
      sniff_image_content_type(b"<html>invalid image</html>"),
      None
    );
    assert_eq!(sniff_image_content_type(b"RIFF"), None);
  }

  // ---- image-ocr-gate.ts -------------------------------------------------

  const PDF_PARSER: Parser = Parser::Pdf {
    mode: PdfMode::Auto,
    max_pages: None,
  };

  #[test]
  fn gate_resolves_engine_availability_and_request_parsers() {
    // `isImageOcrEnabled`: only an enabled image engine counts.
    assert!(!is_image_ocr_enabled(&[]));
    assert!(!is_image_ocr_enabled(&[Engine::Fetch, Engine::Pdf]));
    assert!(is_image_ocr_enabled(&[Engine::Fetch, Engine::Image]));

    // `shouldParseImages`: absent defaults on; a list must include `image`.
    assert!(should_parse_images(None));
    assert!(!should_parse_images(Some(&[])));
    assert!(!should_parse_images(Some(&[PDF_PARSER])));
    assert!(should_parse_images(Some(&[PDF_PARSER, Parser::Image])));
    assert!(should_parse_images(Some(&[Parser::Image])));

    let with_image = [Engine::Fetch, Engine::Image];
    let without_image = [Engine::Fetch];

    // `imageOcrGate`: parser gate AND engine availability.
    assert!(!image_ocr_gate(None, false, &without_image));
    assert!(image_ocr_gate(None, false, &with_image));
    assert!(image_ocr_gate(Some(&[Parser::Image]), false, &with_image));
    assert!(!image_ocr_gate(Some(&[PDF_PARSER]), false, &with_image));
    assert!(!image_ocr_gate(Some(&[]), false, &with_image));
    // An image upload counts even when the parser list omits `image`.
    assert!(image_ocr_gate(Some(&[]), true, &with_image));
    assert!(image_ocr_gate(Some(&[PDF_PARSER]), true, &with_image));
    // ...but still needs an enabled image engine.
    assert!(!image_ocr_gate(Some(&[]), true, &without_image));
  }

  // ---- public entry points: URL, upload and handoff ----------------------

  fn png_bytes() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&[0; 32]);
    bytes
  }

  fn config(image_ocr_enabled: bool) -> Config {
    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config.proxy_server = None;
    config.playwright_microservice_url = None;
    config.image_ocr_enabled = image_ocr_enabled;
    config
  }

  async fn serve_png(path: &str, connections: usize) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let addr = listener.local_addr().expect("fixture address");
    let url = format!("http://{addr}{path}");
    let body = png_bytes();
    let server = tokio::spawn(async move {
      for _ in 0..connections {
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
          "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
          body.len()
        )
        .into_bytes();
        response.extend_from_slice(&body);
        socket.write_all(&response).await.expect("write fixture");
      }
    });
    (url, server)
  }

  async fn scrape_image_url(
    path: &str,
    parsers: Option<Vec<Parser>>,
    config: &Config,
  ) -> Result<Document, ScrapeFailure> {
    // A handoff may fetch twice: once by the fetch engine, once by the image
    // engine. Unused accept loops end when the test runtime drops.
    let (url, server) = serve_png(path, 2).await;
    let result = crate::scrape(
      "image-url".to_string(),
      url,
      ScrapeOptions {
        parsers,
        ..ScrapeOptions::default()
      },
      InternalOptions::default(),
      config,
    )
    .await;
    drop(server);
    result
  }

  async fn scrape_image_upload(
    parsers: Option<Vec<Parser>>,
    config: &Config,
  ) -> Result<Document, ScrapeFailure> {
    crate::scrape(
      "image-upload".to_string(),
      "https://parse.firecrawl.dev/uploads/photo.png".to_string(),
      ScrapeOptions {
        parsers,
        ..ScrapeOptions::default()
      },
      InternalOptions {
        is_parse: true,
        unnormalized_source_url: Some("photo.png".to_string()),
        uploaded_file: Some(UploadedFile {
          filename: "photo.png".to_string(),
          content_type: Some("image/png".to_string()),
          kind: UploadedFileKind::Image,
          data: png_bytes(),
        }),
        ..InternalOptions::default()
      },
      config,
    )
    .await
  }

  fn rejected_by_gate(result: Result<Document, ScrapeFailure>) -> bool {
    matches!(result, Err(ScrapeFailure::UnsupportedFile { .. }))
  }

  fn passed_gate(result: Result<Document, ScrapeFailure>) -> bool {
    !rejected_by_gate(result)
  }

  #[tokio::test]
  async fn url_image_ocr_follows_engine_switch_and_image_parser() {
    // Deployment switch off: standard unsupported-file answer.
    for parsers in [None, Some(vec![Parser::Image]), Some(vec![PDF_PARSER])] {
      let result = scrape_image_url("/photo.png", parsers, &config(false)).await;
      assert!(rejected_by_gate(result));
    }
    // Switch on, parser omitted: on by default.
    assert!(passed_gate(
      scrape_image_url("/photo.png", None, &config(true)).await
    ));
    // Switch on, parser enabled.
    assert!(passed_gate(
      scrape_image_url("/photo.png", Some(vec![Parser::Image]), &config(true)).await
    ));
    // Switch on, parser list without `image`: off.
    for parsers in [Some(vec![PDF_PARSER]), Some(vec![])] {
      let result = scrape_image_url("/photo.png", parsers, &config(true)).await;
      assert!(rejected_by_gate(result));
    }
  }

  #[tokio::test]
  async fn handoff_from_fetch_to_image_engine_consults_the_same_gate() {
    // No image extension: the fetch engine discovers image/png and hands off.
    assert!(rejected_by_gate(
      scrape_image_url("/asset", None, &config(false)).await
    ));
    assert!(rejected_by_gate(
      scrape_image_url("/asset", Some(vec![PDF_PARSER]), &config(true)).await
    ));
    assert!(passed_gate(
      scrape_image_url("/asset", None, &config(true)).await
    ));
    assert!(passed_gate(
      scrape_image_url("/asset", Some(vec![Parser::Image]), &config(true)).await
    ));
  }

  #[tokio::test]
  async fn image_upload_counts_regardless_of_parsers_but_needs_the_engine() {
    // Deployment switch off: refused even with parsers asking for image.
    for parsers in [None, Some(vec![Parser::Image]), Some(vec![PDF_PARSER])] {
      let result = scrape_image_upload(parsers, &config(false)).await;
      assert!(rejected_by_gate(result));
    }
    // Switch on: a parse upload of an image always counts, even when the
    // parser list omits `image` or is empty.
    for parsers in [
      None,
      Some(vec![Parser::Image]),
      Some(vec![PDF_PARSER]),
      Some(vec![]),
    ] {
      let result = scrape_image_upload(parsers, &config(true)).await;
      assert!(passed_gate(result));
    }
  }
}
