//! Image enrichment, ported from
//! `apps/api/src/scraper/scrapeURL/lib/enrichImages.ts`: dimensions,
//! classification, visual deduplication and the provider-backed file-hosting
//! policy (`enrich: ["file"]`).
use crate::meta::ScrapeMeta;
use firecrawl_types::{
  Config, Document,
  net::GuardedClient,
  options::{Dedupe, Enrichment, Format, ImagesOptions},
};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
  collections::{HashMap, HashSet},
  future::Future,
  pin::Pin,
  time::Duration,
};
use tokio::time::Instant;

#[path = "image_analysis.rs"]
mod analysis;
#[path = "images.rs"]
mod images;

use analysis::{
  BrandingSignals, ClassifyDetails, DEFAULT_DIMENSION_PROBE_BYTES, DEFAULT_IMAGE_MAX_BYTES,
  DedupeItem, FetchedBytes, PixelStats, VisualFingerprint, classify_image,
  compute_visual_fingerprint, decode_data_image_uri, dedupe_visual_images,
  extract_image_dimensions, sniff_extended_content_type,
};
use images::{ImageCandidate, extract_image_candidates};

const IMAGE_ENRICH_CONCURRENCY: usize = 6;
const MAX_ENRICHED_FETCH_IMAGES: usize = 50;
const MAX_CLASSIFIER_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const IMAGE_FETCH_TIMEOUT_MS: u64 = 8_000;

pub(crate) const IMAGE_FILE_ZDR_WARNING: &str = "Image file hosting (enrich: 'file') is disabled under zero data retention or restricted scrape modes.";
pub(crate) const IMAGE_FILE_UNCONFIGURED_WARNING: &str =
  "Image file hosting (enrich: 'file') is not configured on this instance.";

/// Plain `images` extraction: candidate URLs in document order.
pub(crate) fn extract_image_urls(html: &str, base_url: &str) -> Vec<String> {
  images::extract_image_urls(html, base_url)
}

pub(crate) fn is_plain_images_format(format: &ImagesOptions) -> bool {
  format.detailed != Some(true) && format.enrich.is_empty() && format.dedupe != Some(Dedupe::Visual)
}

pub(crate) fn append_warning(document: &mut Document, message: &str) {
  match document.warning.as_mut() {
    None => document.warning = Some(message.to_string()),
    Some(existing) => {
      if !existing.contains(message) {
        existing.push(' ');
        existing.push_str(message);
      }
    }
  }
}

/// `coerceFieldsToFormats`'s image file-hosting gate. Under zero data
/// retention (or restricted scrape modes) any `fileUrl` is stripped and the
/// ZDR warning is emitted; otherwise `enrich: ["file"]` with no hosted file
/// URL and no file-hosting hook configured on this instance warns that file
/// hosting is unconfigured.
pub(crate) fn apply_coercion_warning(meta: &ScrapeMeta, document: &mut Document) {
  let options = &meta.options;
  let Some(Format::Images(format)) = options.format_of_type("images") else {
    return;
  };
  let wants_file = format.enrich.contains(&Enrichment::File);
  let zero_data_retention = meta.internal.zero_data_retention_active();
  let Some(details) = document.image_details.as_mut() else {
    return;
  };
  let has_details = !details.is_empty();
  let mut any_file = false;
  if zero_data_retention {
    for detail in details.iter_mut() {
      if let Some(object) = detail.as_object_mut() {
        object.remove("fileUrl");
      }
    }
  } else if has_details {
    any_file = details
      .iter()
      .any(|detail| detail.get("fileUrl").is_some_and(|value| !value.is_null()));
  }
  if zero_data_retention {
    if wants_file {
      append_warning(document, IMAGE_FILE_ZDR_WARNING);
    }
  } else if wants_file && has_details && !any_file {
    append_warning(document, IMAGE_FILE_UNCONFIGURED_WARNING);
  }
}

/// Provider hook for `enrich: ["file"]`: uploads fetched bytes and returns the
/// hosted file reference. The self-host pipeline installs none, so the
/// coercion warning is emitted instead; a provider-backed deployment or test
/// can pass an implementation to [`enrich_images`].
pub(crate) trait ImageFileUploader: Send + Sync {
  fn upload<'a>(
    &'a self,
    url: &'a str,
    bytes: &'a [u8],
    content_type: &'a str,
  ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;
}

#[derive(Debug, Clone)]
pub(crate) struct FetchedImageFileBuffer {
  pub bytes: Vec<u8>,
  pub content_type: String,
}

pub(crate) struct EnrichImagesOptions<'a> {
  pub html: &'a str,
  pub base_url: &'a str,
  pub format: &'a ImagesOptions,
  pub zero_data_retention: bool,
  pub allow_network_fetch: bool,
  pub enable_file_buffering: bool,
  pub skip_tls_verification: bool,
  pub config: &'a Config,
  pub deadline: Option<Instant>,
  pub max_fetched_images: Option<usize>,
  pub max_image_bytes: Option<usize>,
  pub upload_file: Option<&'a dyn ImageFileUploader>,
  pub branding: Option<&'a BrandingSignals>,
}

#[derive(Debug)]
pub(crate) struct EnrichImagesResult {
  pub images: Vec<String>,
  pub image_details: Option<Vec<Value>>,
  /// In-memory buffers handed to a downstream file-host hook; self-host has
  /// none, so this stays `None` in the public pipeline.
  #[allow(dead_code)]
  pub fetched_files: Option<HashMap<String, FetchedImageFileBuffer>>,
  /// URLs attempted during enrichment, for downstream hooks to skip re-fetch.
  #[allow(dead_code)]
  pub attempted_urls: Option<HashSet<String>>,
  pub warnings: Vec<String>,
}

#[derive(Clone)]
struct AnalyzedImage {
  url: String,
  alt: Option<String>,
  width: Option<u32>,
  height: Option<u32>,
  byte_length: Option<u64>,
  candidate: ImageCandidate,
  content_type: Option<String>,
  fingerprint: Option<VisualFingerprint>,
  classification: Option<&'static str>,
  file_url: Option<String>,
  fetched_buffer: Option<FetchedImageFileBuffer>,
}

fn is_visual_classifier_format(content_type: &str) -> bool {
  let mime = content_type
    .split(';')
    .next()
    .unwrap_or_default()
    .trim()
    .to_ascii_lowercase();
  matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/jpg")
}

async fn fetch_image_bytes(
  client: &GuardedClient,
  url: &str,
  max_bytes: usize,
  range_probe: bool,
  timeout: Duration,
  deadline: Option<Instant>,
) -> Option<FetchedBytes> {
  if url.to_ascii_lowercase().starts_with("data:") {
    return decode_data_image_uri(url, max_bytes);
  }
  let effective_timeout = match deadline {
    Some(deadline) => {
      let now = Instant::now();
      if now >= deadline {
        return None;
      }
      timeout.min(deadline.saturating_duration_since(now))
    }
    None => timeout,
  };
  if effective_timeout.is_zero() {
    return None;
  }
  let mut request = client
    .get(url)
    .await
    .ok()?
    .timeout(effective_timeout)
    .header("Accept", "image/*,*/*;q=0.8")
    .header("User-Agent", "Firecrawl-ImageProbe/1.0");
  if range_probe {
    request = request.header("Range", format!("bytes=0-{}", max_bytes.saturating_sub(1)));
  }
  let work = async {
    let mut response = request.send().await.ok()?;
    let status = response.status().as_u16();
    if status != 200 && status != 206 {
      return None;
    }
    let declared_length = response
      .headers()
      .get("content-length")
      .and_then(|value| value.to_str().ok())
      .and_then(|value| value.trim().parse::<u64>().ok());
    if !range_probe && declared_length.is_some_and(|len| len > max_bytes as u64) {
      return None;
    }
    let content_range = response
      .headers()
      .get("content-range")
      .and_then(|value| value.to_str().ok())
      .map(str::to_string);
    let mut bytes: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
      match response.chunk().await {
        Ok(Some(chunk)) => {
          if bytes.len().saturating_add(chunk.len()) > max_bytes {
            if range_probe {
              let remaining = max_bytes.saturating_sub(bytes.len());
              if remaining > 0 {
                bytes.extend_from_slice(chunk.get(..remaining).unwrap_or_else(|| chunk.as_ref()));
              }
              truncated = true;
              break;
            }
            return None;
          }
          bytes.extend_from_slice(&chunk);
        }
        Ok(None) => break,
        Err(_) => return None,
      }
    }
    if bytes.is_empty() {
      return None;
    }
    let content_type = sniff_extended_content_type(&bytes)?;
    let total_from_range = content_range
      .as_deref()
      .and_then(|value| value.rsplit('/').next())
      .and_then(|value| value.trim().parse::<u64>().ok());
    let byte_length = total_from_range
      .filter(|value| *value > 0)
      .or_else(|| declared_length.filter(|value| *value > 0))
      .unwrap_or(bytes.len() as u64);
    Some(FetchedBytes {
      bytes,
      content_type: content_type.to_string(),
      byte_length,
      is_partial: status == 206 || truncated,
    })
  };
  work.await
}

pub(crate) async fn enrich_images(options: EnrichImagesOptions<'_>) -> EnrichImagesResult {
  let format = options.format;
  let mut warnings: Vec<String> = Vec::new();
  let wants_dimensions = format.enrich.contains(&Enrichment::Dimensions);
  let wants_classification = format.enrich.contains(&Enrichment::Classification);
  let wants_file_requested = format.enrich.contains(&Enrichment::File);
  let wants_visual_dedupe = format.dedupe == Some(Dedupe::Visual);
  let wants_detailed = format.detailed == Some(true)
    || !format.enrich.is_empty()
    || (wants_visual_dedupe && format.detailed != Some(false));

  let mut wants_file = wants_file_requested;
  if wants_file_requested && options.zero_data_retention {
    wants_file = false;
    warnings.push(IMAGE_FILE_ZDR_WARNING.to_string());
  }

  let candidates = extract_image_candidates(options.html, options.base_url);
  let mut analyzed: Vec<AnalyzedImage> = candidates
    .into_iter()
    .map(|candidate| AnalyzedImage {
      url: candidate.url.clone(),
      alt: candidate.alt.clone(),
      width: candidate.html_width,
      height: candidate.html_height,
      byte_length: None,
      candidate,
      content_type: None,
      fingerprint: None,
      classification: None,
      file_url: None,
      fetched_buffer: None,
    })
    .collect();

  let can_host_files = wants_file
    && !options.zero_data_retention
    && (options.upload_file.is_some() || options.enable_file_buffering);
  let buffer_for_file_host = can_host_files && options.upload_file.is_none();
  let buffer_for_visual_classifier = !buffer_for_file_host
    && wants_classification
    && options.enable_file_buffering
    && options.allow_network_fetch;
  let should_buffer_for_downstream = buffer_for_file_host || buffer_for_visual_classifier;
  let needs_full_bytes = wants_visual_dedupe || can_host_files || wants_classification;
  let needs_any_fetch = needs_full_bytes || wants_dimensions;
  let mut attempted_urls: HashSet<String> = HashSet::new();

  if needs_any_fetch && !analyzed.is_empty() {
    let max_allowed = options
      .max_fetched_images
      .unwrap_or(MAX_ENRICHED_FETCH_IMAGES);
    let fetch_limit = analyzed.len().min(max_allowed);
    if analyzed.len() > fetch_limit {
      warnings.push(format!(
        "Only the first {fetch_limit} images were fetched for enrichment; remaining images use HTML metadata only."
      ));
    }
    let range_probe_only = wants_dimensions && !needs_full_bytes;
    let full_max_bytes = options.max_image_bytes.unwrap_or(DEFAULT_IMAGE_MAX_BYTES);
    let client = GuardedClient::new(
      options.config,
      5,
      options.skip_tls_verification,
      |builder| builder,
    );
    let urls: Vec<String> = analyzed
      .iter()
      .take(fetch_limit)
      .map(|item| item.url.clone())
      .collect();
    let deadline = options.deadline;
    let allow_network_fetch = options.allow_network_fetch;
    let results: Vec<(usize, String, Option<FetchedBytes>)> =
      stream::iter(urls.into_iter().enumerate().map(|(idx, url)| {
        let client = client.clone();
        async move {
          let is_data_uri = url.to_ascii_lowercase().starts_with("data:");
          if !allow_network_fetch && !is_data_uri {
            return (idx, url, None);
          }
          let max_bytes = if range_probe_only && !is_data_uri {
            DEFAULT_DIMENSION_PROBE_BYTES
          } else {
            full_max_bytes
          };
          let fetched = fetch_image_bytes(
            &client,
            &url,
            max_bytes,
            range_probe_only && !is_data_uri,
            Duration::from_millis(IMAGE_FETCH_TIMEOUT_MS),
            deadline,
          )
          .await;
          (idx, url, fetched)
        }
      }))
      .buffered(IMAGE_ENRICH_CONCURRENCY)
      .collect()
      .await;

    for (idx, url, fetched) in results {
      let is_data_uri = url.to_ascii_lowercase().starts_with("data:");
      if !options.allow_network_fetch && !is_data_uri {
        continue;
      }
      attempted_urls.insert(url);
      let Some(fetched) = fetched else {
        continue;
      };
      if let Some(deadline) = options.deadline
        && Instant::now() >= deadline
      {
        break;
      }
      let Some(item) = analyzed.get_mut(idx) else {
        continue;
      };
      let analyze_fingerprint = wants_visual_dedupe || wants_classification;
      let retain_buffer = buffer_for_visual_classifier;
      let analysis = tokio::task::spawn_blocking(move || {
        let dims = extract_image_dimensions(&fetched.bytes, Some(&fetched.content_type));
        let fingerprint = (analyze_fingerprint && !fetched.is_partial)
          .then(|| compute_visual_fingerprint(&fetched.bytes, Some(&fetched.content_type)));
        let retain_buffer_for_classifier = retain_buffer
          && is_visual_classifier_format(&fetched.content_type)
          && fetched.bytes.len() <= MAX_CLASSIFIER_BUFFER_BYTES;
        let buffer = if (can_host_files || retain_buffer_for_classifier) && !fetched.is_partial {
          Some(FetchedImageFileBuffer {
            bytes: fetched.bytes,
            content_type: fetched.content_type.clone(),
          })
        } else {
          None
        };
        (
          dims,
          fingerprint,
          buffer,
          fetched.content_type,
          fetched.byte_length,
        )
      })
      .await;
      let Ok((dims, fingerprint, buffer, content_type, byte_length)) = analysis else {
        continue;
      };
      item.content_type = Some(content_type);
      item.byte_length = Some(byte_length);
      if let Some(dims) = dims {
        item.width = Some(dims.width);
        item.height = Some(dims.height);
      }
      if let Some(fingerprint) = fingerprint {
        item.fingerprint = Some(fingerprint);
      }
      if let Some(buffer) = buffer {
        item.fetched_buffer = Some(buffer);
      }
    }
  }

  let mut kept: Vec<AnalyzedImage> = if wants_visual_dedupe {
    let order: Vec<String> = analyzed.iter().map(|item| item.url.clone()).collect();
    let by_url: HashMap<String, AnalyzedImage> = analyzed
      .into_iter()
      .map(|item| (item.url.clone(), item))
      .collect();
    let ordered: Vec<DedupeItem> = order
      .iter()
      .filter_map(|url| {
        by_url.get(url).map(|item| DedupeItem {
          url: item.url.clone(),
          alt: item.alt.clone(),
          width: item.width,
          height: item.height,
          byte_length: item.byte_length,
          fingerprint: item.fingerprint.clone(),
        })
      })
      .collect();
    let winners = dedupe_visual_images(ordered);
    winners
      .into_iter()
      .filter_map(|winner| {
        let original = by_url.get(&winner.url)?;
        let mut item = original.clone();
        item.alt = winner.alt;
        Some(item)
      })
      .collect()
  } else {
    analyzed
  };

  if wants_classification {
    for item in &mut kept {
      let stats: Option<&PixelStats> = item
        .fingerprint
        .as_ref()
        .and_then(|fingerprint| fingerprint.pixel_stats.as_ref());
      item.classification = Some(classify_image(
        &item.candidate,
        &ClassifyDetails {
          width: item.width,
          height: item.height,
          content_type: item.content_type.as_deref(),
          pixel_stats: stats,
        },
        options.branding,
      ));
    }
  }

  let mut fetched_files: Option<HashMap<String, FetchedImageFileBuffer>> = None;
  if can_host_files && let Some(uploader) = options.upload_file {
    // Move each fetched buffer out of `kept` into the upload stream instead
    // of cloning the image bytes, keeping peak memory at one copy. The
    // buffers are not needed after upload: details only carry `fileUrl`.
    let pending: Vec<(usize, Option<FetchedImageFileBuffer>, String)> = kept
      .iter_mut()
      .enumerate()
      .map(|(idx, item)| (idx, item.fetched_buffer.take(), item.url.clone()))
      .collect();
    let uploads: Vec<(usize, Option<String>)> =
      stream::iter(pending.into_iter().map(|(idx, buffer, url)| async move {
        let Some(buffer) = buffer else {
          return (idx, None);
        };
        let uploaded = uploader
          .upload(&url, &buffer.bytes, &buffer.content_type)
          .await;
        (idx, uploaded)
      }))
      .buffered(IMAGE_ENRICH_CONCURRENCY)
      .collect()
      .await;
    for (idx, uploaded) in uploads {
      if let Some(uploaded) = uploaded
        && let Some(item) = kept.get_mut(idx)
      {
        item.file_url = Some(uploaded);
      }
    }
  } else if should_buffer_for_downstream {
    let mut files_map = HashMap::new();
    for item in &kept {
      if let Some(buffer) = item.fetched_buffer.as_ref() {
        files_map.insert(item.url.clone(), buffer.clone());
      }
    }
    if !files_map.is_empty() {
      fetched_files = Some(files_map);
    }
  }

  let image_urls: Vec<String> = kept.iter().map(|item| item.url.clone()).collect();
  let attempted =
    (should_buffer_for_downstream && !attempted_urls.is_empty()).then_some(attempted_urls);
  if !wants_detailed {
    return EnrichImagesResult {
      images: image_urls,
      image_details: None,
      fetched_files,
      attempted_urls: attempted,
      warnings,
    };
  }

  let image_details: Vec<Value> = kept
    .iter()
    .map(|item| {
      let mut entry = serde_json::Map::new();
      entry.insert("url".into(), json!(item.url));
      entry.insert("alt".into(), json!(item.alt));
      if wants_dimensions {
        if let Some(width) = item.width {
          entry.insert("width".into(), json!(width));
        }
        if let Some(height) = item.height {
          entry.insert("height".into(), json!(height));
        }
      }
      if wants_classification && let Some(classification) = item.classification {
        entry.insert("classification".into(), json!(classification));
      }
      if wants_file
        && !options.zero_data_retention
        && let Some(file_url) = item.file_url.as_ref()
      {
        entry.insert("fileUrl".into(), json!(file_url));
      }
      Value::Object(entry)
    })
    .collect();

  EnrichImagesResult {
    images: image_urls,
    image_details: Some(image_details),
    fetched_files,
    attempted_urls: attempted,
    warnings,
  }
}

pub(crate) async fn enrich(meta: &ScrapeMeta, config: &Config, document: &mut Document) {
  let Some(Format::Images(opts)) = meta.options.format_of_type("images") else {
    return;
  };
  if is_plain_images_format(opts) {
    return;
  }
  let html = document.html.clone().unwrap_or_default();
  let base_url = document
    .metadata
    .url
    .clone()
    .or_else(|| document.metadata.source_url.clone())
    .unwrap_or_else(|| meta.rewritten_url_or_url().to_string());
  let deadline = meta.started.checked_add(Duration::from_millis(
    meta.options.timeout.unwrap_or(300_000),
  ));
  let lockdown_only = meta.internal.lockdown || meta.internal.agent_index_only;
  let result = enrich_images(EnrichImagesOptions {
    html: &html,
    base_url: &base_url,
    format: opts,
    zero_data_retention: meta.internal.zero_data_retention_active(),
    allow_network_fetch: !lockdown_only,
    enable_file_buffering: false,
    skip_tls_verification: meta.options.skip_tls_verification,
    config,
    deadline,
    max_fetched_images: None,
    max_image_bytes: None,
    upload_file: None,
    branding: None,
  })
  .await;
  document.images = Some(result.images);
  if let Some(details) = result.image_details {
    document.image_details = Some(details);
  }
  for warning in &result.warnings {
    append_warning(document, warning);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::internal::InternalOptions;
  use base64::Engine as _;
  use firecrawl_types::options::ScrapeOptions;
  use std::sync::{Arc, Mutex};

  fn png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut image = image::RgbaImage::new(width, height);
    for (x, y, px) in image.enumerate_pixels_mut() {
      *px = image::Rgba(pixel(x, y));
    }
    let mut out = std::io::Cursor::new(Vec::new());
    image
      .write_to(&mut out, image::ImageFormat::Png)
      .expect("png encode");
    out.into_inner()
  }

  fn config() -> Config {
    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config
  }

  struct MockUploader {
    calls: Arc<Mutex<Vec<String>>>,
  }

  impl ImageFileUploader for MockUploader {
    fn upload<'a>(
      &'a self,
      url: &'a str,
      _bytes: &'a [u8],
      _content_type: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
      let calls = Arc::clone(&self.calls);
      Box::pin(async move {
        calls
          .lock()
          .unwrap_or_else(|e| e.into_inner())
          .push(url.to_string());
        Some(format!("https://storage.example/media/{url}"))
      })
    }
  }

  #[tokio::test]
  async fn detailed_only_returns_url_and_alt_without_fetching() {
    let html = r#"
      <html><head><link rel="icon" href="/favicon.ico" sizes="32x32" /></head>
      <body>
        <header><a href="/"><img src="/assets/brand-logo.png" alt="Acme Logo" /></a></header>
        <main>
          <img src="/photos/hero-small.png" alt="Mountain sunset" />
          <img src="/photos/hero-large.png" />
          <img src="http://169.254.169.254/latest/meta-data/" alt="Blocked" />
        </main>
      </body></html>
    "#;
    let format = ImagesOptions {
      detailed: Some(true),
      ..Default::default()
    };
    let cfg = config();
    let res = enrich_images(EnrichImagesOptions {
      html,
      base_url: "https://example.com/page",
      format: &format,
      zero_data_retention: false,
      allow_network_fetch: false,
      enable_file_buffering: false,
      skip_tls_verification: false,
      config: &cfg,
      deadline: None,
      max_fetched_images: None,
      max_image_bytes: None,
      upload_file: None,
      branding: None,
    })
    .await;
    assert_eq!(
      res.images,
      vec![
        "https://example.com/assets/brand-logo.png",
        "https://example.com/photos/hero-small.png",
        "https://example.com/photos/hero-large.png",
        "http://169.254.169.254/latest/meta-data/",
        "https://example.com/favicon.ico",
      ]
    );
    assert_eq!(
      res.image_details,
      Some(vec![
        json!({"url": "https://example.com/assets/brand-logo.png", "alt": "Acme Logo"}),
        json!({"url": "https://example.com/photos/hero-small.png", "alt": "Mountain sunset"}),
        json!({"url": "https://example.com/photos/hero-large.png", "alt": null}),
        json!({"url": "http://169.254.169.254/latest/meta-data/", "alt": "Blocked"}),
        json!({"url": "https://example.com/favicon.ico", "alt": null}),
      ])
    );
    assert!(res.warnings.is_empty());
  }

  #[tokio::test]
  async fn enriches_from_data_uris_dedupes_and_uploads_with_storage_on() {
    let logo_png = png(120, 120, |x, y| {
      if x < 60 && y < 60 {
        [10, 80, 200, 255]
      } else {
        [255, 255, 255, 0]
      }
    });
    let hero_small = png(40, 30, |x, y| {
      [
        (30.0 + 200.0 * f64::from(x) / 40.0).round() as u8,
        (50.0 + 150.0 * f64::from(y) / 30.0).round() as u8,
        (220.0 - 140.0 * f64::from(x * y) / 1200.0).round() as u8,
        255,
      ]
    });
    let hero_large = png(160, 120, |x, y| {
      [
        (30.0 + 200.0 * f64::from(x) / 160.0).round() as u8,
        (50.0 + 150.0 * f64::from(y) / 120.0).round() as u8,
        (220.0 - 140.0 * f64::from(x * y) / 19_200.0).round() as u8,
        255,
      ]
    });
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let html = format!(
      r#"<html><body>
        <img src="data:image/png;base64,{}" alt="Acme Logo" />
        <img src="data:image/png;base64,{}" alt="Mountain sunset" />
        <img src="data:image/png;base64,{}" />
      </body></html>"#,
      b64(&logo_png),
      b64(&hero_small),
      b64(&hero_large)
    );
    let format = ImagesOptions {
      detailed: None,
      enrich: vec![
        Enrichment::Dimensions,
        Enrichment::Classification,
        Enrichment::File,
      ],
      dedupe: Some(Dedupe::Visual),
    };
    let calls = Arc::new(Mutex::new(Vec::new()));
    let uploader = MockUploader {
      calls: Arc::clone(&calls),
    };
    let cfg = config();
    let res = enrich_images(EnrichImagesOptions {
      html: &html,
      base_url: "https://example.com/page",
      format: &format,
      zero_data_retention: false,
      allow_network_fetch: true,
      enable_file_buffering: true,
      skip_tls_verification: false,
      config: &cfg,
      deadline: None,
      max_fetched_images: None,
      max_image_bytes: None,
      upload_file: Some(&uploader),
      branding: None,
    })
    .await;
    assert_eq!(res.images.len(), 2);
    let details = res.image_details.expect("details");
    let hero = details
      .iter()
      .find(|d| {
        d["url"]
          .as_str()
          .is_some_and(|u| u.contains(&b64(&hero_large)))
      })
      .expect("hero large kept");
    assert_eq!(hero["alt"], json!("Mountain sunset"));
    assert_eq!(hero["width"], json!(160));
    assert_eq!(hero["height"], json!(120));
    assert_eq!(hero["classification"], json!("photography"));
    assert!(
      hero["fileUrl"]
        .as_str()
        .is_some_and(|u| u.starts_with("https://storage.example/media/data:image/png"))
    );
    let logo = details
      .iter()
      .find(|d| {
        d["url"]
          .as_str()
          .is_some_and(|u| u.contains(&b64(&logo_png)))
      })
      .expect("logo kept");
    assert_eq!(logo["classification"], json!("logo"));
    assert_eq!(logo["width"], json!(120));
    // Lower-resolution duplicate was never uploaded.
    let calls = calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(calls.len(), 2);
    assert!(!calls.iter().any(|url| url.contains(&b64(&hero_small))));
  }

  #[tokio::test]
  async fn zero_data_retention_skips_uploads_and_emits_zdr_warning() {
    let logo = png(64, 64, |_, _| [10, 20, 30, 255]);
    let data_uri = format!(
      "data:image/png;base64,{}",
      base64::engine::general_purpose::STANDARD.encode(&logo)
    );
    let html = format!(r#"<img src="{data_uri}" alt="Inline" />"#);
    let format = ImagesOptions {
      detailed: None,
      enrich: vec![Enrichment::Dimensions, Enrichment::File],
      dedupe: None,
    };
    let calls = Arc::new(Mutex::new(Vec::new()));
    let uploader = MockUploader {
      calls: Arc::clone(&calls),
    };
    let cfg = config();
    let res = enrich_images(EnrichImagesOptions {
      html: &html,
      base_url: "https://example.com/page",
      format: &format,
      zero_data_retention: true,
      allow_network_fetch: true,
      enable_file_buffering: true,
      skip_tls_verification: false,
      config: &cfg,
      deadline: None,
      max_fetched_images: None,
      max_image_bytes: None,
      upload_file: Some(&uploader),
      branding: None,
    })
    .await;
    assert!(calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert!(res.fetched_files.is_none());
    assert!(res.warnings.contains(&IMAGE_FILE_ZDR_WARNING.to_string()));
    assert_eq!(
      res.image_details,
      Some(vec![json!({
        "url": data_uri,
        "alt": "Inline",
        "width": 64,
        "height": 64
      })])
    );
  }

  #[test]
  fn coercion_under_zdr_strips_file_url_and_prefers_zdr_warning() {
    let options: ScrapeOptions = serde_json::from_value(json!({
      "formats": [{"type": "images", "enrich": ["file"]}]
    }))
    .expect("options");
    let meta = ScrapeMeta::new(
      "test".to_string(),
      "https://example.com/page".to_string(),
      options.clone(),
      InternalOptions {
        zero_data_retention: true,
        ..InternalOptions::default()
      },
    );
    let mut document = Document {
      image_details: Some(vec![json!({
        "url": "https://example.com/a.png",
        "alt": null,
        "fileUrl": "https://storage.example/a.png"
      })]),
      ..Document::default()
    };
    apply_coercion_warning(&meta, &mut document);
    let details = document.image_details.clone().unwrap_or_default();
    assert!(details[0].get("fileUrl").is_none());
    let warning = document.warning.clone().unwrap_or_default();
    assert!(warning.contains(IMAGE_FILE_ZDR_WARNING));
    assert!(!warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING));

    // Without ZDR a hosted fileUrl is kept and no warning is emitted.
    let plain_meta = ScrapeMeta::new(
      "test".to_string(),
      "https://example.com/page".to_string(),
      options,
      InternalOptions::default(),
    );
    let mut plain_document = Document {
      image_details: Some(vec![json!({
        "url": "https://example.com/a.png",
        "alt": null,
        "fileUrl": "https://storage.example/a.png"
      })]),
      ..Document::default()
    };
    apply_coercion_warning(&plain_meta, &mut plain_document);
    assert_eq!(
      plain_document.image_details.as_ref().unwrap()[0].get("fileUrl"),
      Some(&json!("https://storage.example/a.png"))
    );
    assert!(plain_document.warning.is_none());
  }

  #[tokio::test]
  async fn execute_transformers_under_zdr_warns_zdr_not_unconfigured() {
    let logo = png(32, 24, |_, _| [100, 150, 200, 255]);
    let data_uri = format!(
      "data:image/png;base64,{}",
      base64::engine::general_purpose::STANDARD.encode(&logo)
    );
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{"type": "images", "enrich": ["dimensions", "file"]}]
    }))
    .expect("options");
    let meta = ScrapeMeta::new(
      "test".to_string(),
      "https://example.com/page".to_string(),
      options,
      InternalOptions {
        zero_data_retention: true,
        ..InternalOptions::default()
      },
    );
    let document = Document {
      raw_html: Some(format!(
        r#"<html><body><img src="{data_uri}" alt="Sample" /></body></html>"#
      )),
      metadata: firecrawl_types::DocumentMetadata::from_engine(
        "https://example.com/page",
        "https://example.com/page",
        200,
      ),
      ..Document::default()
    };
    let document = crate::transformers::execute_transformers(&meta, &config(), document)
      .await
      .expect("transformers");
    let details = document.image_details.clone().unwrap_or_default();
    assert_eq!(details.len(), 1);
    assert!(details[0].get("fileUrl").is_none());
    assert_eq!(details[0]["width"], json!(32));
    assert_eq!(details[0]["height"], json!(24));
    let warning = document.warning.clone().unwrap_or_default();
    assert!(warning.contains(IMAGE_FILE_ZDR_WARNING));
    assert!(!warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING));
  }

  #[tokio::test]
  async fn public_scrape_with_zdr_blocks_file_hosting_and_warns()
  -> Result<(), Box<dyn std::error::Error>> {
    let logo = png(32, 24, |_, _| [10, 20, 30, 255]);
    let data_uri = format!(
      "data:image/png;base64,{}",
      base64::engine::general_purpose::STANDARD.encode(&logo)
    );
    let html =
      format!(r#"<html><body><main><img src="{data_uri}" alt="Sample"></main></body></html>"#);
    let mut routes = HashMap::new();
    routes.insert(
      "/page.html".to_string(),
      ("text/html; charset=utf-8".to_string(), html.into_bytes()),
    );
    let (base, server) = fixture_server(routes).await?;
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{"type": "images", "enrich": ["dimensions", "file"]}]
    }))?;
    let document = crate::scrape(
      "zdr-public-scrape".to_string(),
      format!("{base}/page.html"),
      options,
      InternalOptions {
        team_id: "bypass".to_string(),
        zero_data_retention: true,
        ..InternalOptions::default()
      },
      &config(),
    )
    .await?;
    server.abort();
    let details = document.image_details.clone().unwrap_or_default();
    assert_eq!(details.len(), 1);
    assert!(details[0].get("fileUrl").is_none());
    assert_eq!(details[0]["width"], json!(32));
    assert_eq!(details[0]["height"], json!(24));
    let warning = document.warning.clone().unwrap_or_default();
    assert!(warning.contains(IMAGE_FILE_ZDR_WARNING));
    assert!(!warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING));
    Ok(())
  }

  #[tokio::test]
  async fn public_parse_upload_with_zdr_blocks_file_hosting_and_warns()
  -> Result<(), Box<dyn std::error::Error>> {
    let logo = png(32, 24, |_, _| [40, 50, 60, 255]);
    let data_uri = format!(
      "data:image/png;base64,{}",
      base64::engine::general_purpose::STANDARD.encode(&logo)
    );
    let html =
      format!(r#"<html><body><main><img src="{data_uri}" alt="Uploaded"></main></body></html>"#);
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{"type": "images", "enrich": ["dimensions", "file"]}]
    }))?;
    let internal = InternalOptions {
      team_id: "bypass".to_string(),
      is_parse: true,
      zero_data_retention: true,
      unnormalized_source_url: Some("page.html".to_string()),
      uploaded_file: Some(crate::internal::UploadedFile {
        filename: "page.html".to_string(),
        content_type: Some("text/html; charset=utf-8".to_string()),
        kind: crate::internal::UploadedFileKind::Html,
        data: html.into_bytes(),
      }),
      ..InternalOptions::default()
    };
    let document = crate::scrape(
      "zdr-public-parse".to_string(),
      "https://parse.firecrawl.dev/uploads/page.html".to_string(),
      options,
      internal,
      &config(),
    )
    .await?;
    let details = document.image_details.clone().unwrap_or_default();
    assert_eq!(details.len(), 1);
    assert!(details[0].get("fileUrl").is_none());
    assert_eq!(details[0]["alt"], json!("Uploaded"));
    let warning = document.warning.clone().unwrap_or_default();
    assert!(warning.contains(IMAGE_FILE_ZDR_WARNING));
    assert!(!warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING));
    Ok(())
  }

  #[tokio::test]
  async fn execute_transformers_warns_when_file_hosting_is_unconfigured() {
    let logo = png(32, 24, |_, _| [100, 150, 200, 255]);
    let data_uri = format!(
      "data:image/png;base64,{}",
      base64::engine::general_purpose::STANDARD.encode(&logo)
    );
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{"type": "images", "enrich": ["dimensions", "file"]}]
    }))
    .expect("options");
    let meta = ScrapeMeta::new(
      "test".to_string(),
      "https://example.com/page".to_string(),
      options,
      InternalOptions::default(),
    );
    let document = Document {
      raw_html: Some(format!(
        r#"<html><body><img src="{data_uri}" alt="Sample" /></body></html>"#
      )),
      metadata: firecrawl_types::DocumentMetadata::from_engine(
        "https://example.com/page",
        "https://example.com/page",
        200,
      ),
      ..Document::default()
    };
    let document = crate::transformers::execute_transformers(&meta, &config(), document)
      .await
      .expect("transformers");
    assert_eq!(document.images, Some(vec![data_uri.clone()]));
    assert_eq!(
      document.image_details,
      Some(vec![json!({
        "url": data_uri,
        "alt": "Sample",
        "width": 32,
        "height": 24
      })])
    );
    assert!(
      document
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING))
    );
  }

  async fn fixture_server(
    routes: HashMap<String, (String, Vec<u8>)>,
  ) -> Result<(String, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
      loop {
        let Ok((mut stream, _)) = listener.accept().await else {
          break;
        };
        let routes = routes.clone();
        tokio::spawn(async move {
          let mut buf = Vec::new();
          let mut chunk = [0_u8; 1024];
          loop {
            let Ok(read) = stream.read(&mut chunk).await else {
              return;
            };
            if read == 0 {
              return;
            }
            buf.extend_from_slice(chunk.get(..read).unwrap_or_default());
            if buf
              .windows(4)
              .any(|window| window == b"\r\n\r\n".as_slice())
            {
              break;
            }
          }
          let request = String::from_utf8_lossy(&buf);
          let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
          let (content_type, body) = routes
            .get(path)
            .cloned()
            .unwrap_or_else(|| ("text/plain".to_string(), b"not found".to_vec()));
          let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
          );
          let _ = stream.write_all(header.as_bytes()).await;
          let _ = stream.write_all(&body).await;
          let _ = stream.shutdown().await;
        });
      }
    });
    Ok((format!("http://{addr}"), handle))
  }

  #[tokio::test]
  async fn scrape_url_enriches_images_with_dimensions_dedupe_and_warning()
  -> Result<(), Box<dyn std::error::Error>> {
    let small = png(40, 30, |x, y| {
      [
        (30.0 + 200.0 * f64::from(x) / 40.0).round() as u8,
        (50.0 + 150.0 * f64::from(y) / 30.0).round() as u8,
        (220.0 - 140.0 * f64::from(x * y) / 1200.0).round() as u8,
        255,
      ]
    });
    let large = png(160, 120, |x, y| {
      [
        (30.0 + 200.0 * f64::from(x) / 160.0).round() as u8,
        (50.0 + 150.0 * f64::from(y) / 120.0).round() as u8,
        (220.0 - 140.0 * f64::from(x * y) / 19_200.0).round() as u8,
        255,
      ]
    });
    let html = r#"<html><body><main>
      <img src="/small.png" alt="Mountain sunset">
      <img src="/large.png">
      <img src="/logo.png" alt="Acme Logo">
    </main></body></html>"#;
    let mut routes = HashMap::new();
    routes.insert(
      "/page.html".to_string(),
      (
        "text/html; charset=utf-8".to_string(),
        html.as_bytes().to_vec(),
      ),
    );
    routes.insert("/small.png".to_string(), ("image/png".to_string(), small));
    routes.insert("/large.png".to_string(), ("image/png".to_string(), large));
    routes.insert(
      "/logo.png".to_string(),
      (
        "image/png".to_string(),
        png(120, 120, |_, _| [10, 20, 30, 255]),
      ),
    );
    let (base, server) = fixture_server(routes).await?;
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{
        "type": "images",
        "enrich": ["dimensions", "classification", "file"],
        "dedupe": "visual"
      }]
    }))?;
    let config = config();
    let document = crate::scrape(
      "images-url".to_string(),
      format!("{base}/page.html"),
      options,
      InternalOptions {
        team_id: "bypass".to_string(),
        ..InternalOptions::default()
      },
      &config,
    )
    .await?;
    server.abort();
    let images = document.images.clone().unwrap_or_default();
    assert_eq!(
      images,
      vec![format!("{base}/large.png"), format!("{base}/logo.png")]
    );
    let details = document.image_details.clone().unwrap_or_default();
    let hero = details
      .iter()
      .find(|d| d["url"] == json!(format!("{base}/large.png")))
      .expect("hero detail");
    assert_eq!(hero["alt"], json!("Mountain sunset"));
    assert_eq!(hero["width"], json!(160));
    assert_eq!(hero["height"], json!(120));
    assert_eq!(hero["classification"], json!("photography"));
    assert!(hero.get("fileUrl").is_none());
    assert!(
      document
        .warning
        .as_deref()
        .is_some_and(|warning| warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING))
    );
    Ok(())
  }

  type RecordedUpload = (String, Vec<u8>, String);

  struct RecordingUploader {
    records: Arc<Mutex<Vec<RecordedUpload>>>,
  }

  impl ImageFileUploader for RecordingUploader {
    fn upload<'a>(
      &'a self,
      url: &'a str,
      bytes: &'a [u8],
      content_type: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
      let records = Arc::clone(&self.records);
      let url = url.to_string();
      let bytes = bytes.to_vec();
      let content_type = content_type.to_string();
      Box::pin(async move {
        records
          .lock()
          .unwrap_or_else(|e| e.into_inner())
          .push((url, bytes, content_type));
        Some("https://storage.example/uploaded".to_string())
      })
    }
  }

  #[tokio::test]
  async fn uploader_receives_fetched_bytes_and_content_type() {
    let logo = png(16, 12, |_, _| [20, 40, 60, 255]);
    let data_uri = format!(
      "data:image/png;base64,{}",
      base64::engine::general_purpose::STANDARD.encode(&logo)
    );
    let html = format!(r#"<img src="{data_uri}" alt="Upload me" />"#);
    let format = ImagesOptions {
      detailed: None,
      enrich: vec![Enrichment::Dimensions, Enrichment::File],
      dedupe: None,
    };
    let records = Arc::new(Mutex::new(Vec::new()));
    let uploader = RecordingUploader {
      records: Arc::clone(&records),
    };
    let cfg = config();
    let res = enrich_images(EnrichImagesOptions {
      html: &html,
      base_url: "https://example.com/page",
      format: &format,
      zero_data_retention: false,
      allow_network_fetch: true,
      enable_file_buffering: false,
      skip_tls_verification: false,
      config: &cfg,
      deadline: None,
      max_fetched_images: None,
      max_image_bytes: None,
      upload_file: Some(&uploader),
      branding: None,
    })
    .await;
    let records = records.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(records.len(), 1);
    let (url, bytes, content_type) = &records[0];
    assert_eq!(url, &data_uri);
    assert_eq!(bytes, &logo);
    assert_eq!(content_type, "image/png");
    assert_eq!(
      res.image_details,
      Some(vec![json!({
        "url": data_uri,
        "alt": "Upload me",
        "width": 16,
        "height": 12,
        "fileUrl": "https://storage.example/uploaded"
      })])
    );
  }

  #[tokio::test]
  async fn detailed_false_with_enrich_keeps_image_details() {
    let logo = png(32, 24, |_, _| [100, 150, 200, 255]);
    let data_uri = format!(
      "data:image/png;base64,{}",
      base64::engine::general_purpose::STANDARD.encode(&logo)
    );
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{"type": "images", "detailed": false, "enrich": ["dimensions"]}]
    }))
    .expect("options");
    let meta = ScrapeMeta::new(
      "test".to_string(),
      "https://example.com/page".to_string(),
      options,
      InternalOptions::default(),
    );
    let document = Document {
      raw_html: Some(format!(
        r#"<html><body><img src="{data_uri}" alt="Sample" /></body></html>"#
      )),
      metadata: firecrawl_types::DocumentMetadata::from_engine(
        "https://example.com/page",
        "https://example.com/page",
        200,
      ),
      ..Document::default()
    };
    let document = crate::transformers::execute_transformers(&meta, &config(), document)
      .await
      .expect("transformers");
    assert_eq!(document.images, Some(vec![data_uri.clone()]));
    assert_eq!(
      document.image_details,
      Some(vec![json!({
        "url": data_uri,
        "alt": "Sample",
        "width": 32,
        "height": 24
      })])
    );

    // Plain `detailed: false` without enrich still drops imageDetails.
    let plain_options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{"type": "images", "detailed": false}]
    }))
    .expect("plain options");
    let plain_meta = ScrapeMeta::new(
      "test".to_string(),
      "https://example.com/page".to_string(),
      plain_options,
      InternalOptions::default(),
    );
    let plain_document = Document {
      raw_html: Some(format!(
        r#"<html><body><img src="{data_uri}" alt="Sample" /></body></html>"#
      )),
      metadata: firecrawl_types::DocumentMetadata::from_engine(
        "https://example.com/page",
        "https://example.com/page",
        200,
      ),
      ..Document::default()
    };
    let plain_document =
      crate::transformers::execute_transformers(&plain_meta, &config(), plain_document)
        .await
        .expect("plain transformers");
    assert_eq!(plain_document.images, Some(vec![data_uri]));
    assert!(plain_document.image_details.is_none());
  }

  #[test]
  fn warning_constants_match_upstream() {
    assert_eq!(
      IMAGE_FILE_ZDR_WARNING,
      "Image file hosting (enrich: 'file') is disabled under zero data retention or restricted scrape modes."
    );
    assert_eq!(
      IMAGE_FILE_UNCONFIGURED_WARNING,
      "Image file hosting (enrich: 'file') is not configured on this instance."
    );
  }
}
