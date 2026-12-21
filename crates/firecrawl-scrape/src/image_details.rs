//! Optional metadata for the image URLs extracted from a page.
use crate::meta::ScrapeMeta;
use base64::Engine as _;
use firecrawl_types::{
  Config, Document,
  net::GuardedClient,
  options::{Dedupe, Enrichment, Format},
};
use futures::{StreamExt, stream};
use image::{GenericImageView, ImageReader};
use kuchikiki::{parse_html, traits::TendrilSink};
use serde_json::{Value, json};
use std::{
  collections::{HashMap, HashSet},
  io::Cursor,
  sync::{Arc, LazyLock},
  time::Duration,
};
use tokio::sync::Semaphore;
use url::Url;

const MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_PIXELS: u64 = 16_777_216;
static DECODERS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(3)));

#[derive(Default)]
struct Info {
  size: Option<(u32, u32)>,
  hash: Option<u64>,
  colors: usize,
  mean: [u8; 4],
}

fn analyze(bytes: Vec<u8>, pixels: bool) -> Option<Info> {
  let reader = ImageReader::new(Cursor::new(&bytes))
    .with_guessed_format()
    .ok()?;
  let (w, h) = reader.into_dimensions().ok()?;
  if w == 0 || h == 0 || u64::from(w).saturating_mul(u64::from(h)) > MAX_PIXELS {
    return None;
  }
  let mut info = Info {
    size: Some((w, h)),
    ..Default::default()
  };
  if !pixels {
    return Some(info);
  }
  let mut reader = ImageReader::new(Cursor::new(&bytes))
    .with_guessed_format()
    .ok()?;
  let mut limits = image::Limits::default();
  limits.max_alloc = Some(96 * 1024 * 1024);
  limits.max_image_width = Some(16384);
  limits.max_image_height = Some(16384);
  reader.limits(limits);
  let Ok(image) = reader.decode() else {
    return Some(info);
  };
  let tiny = image
    .resize_exact(9, 8, image::imageops::FilterType::Triangle)
    .into_luma8();
  let mut hash = 0_u64;
  for row in tiny.rows() {
    let mut prev = None;
    for &image::Luma([v]) in row {
      if let Some(p) = prev {
        hash = (hash << 1) | u64::from(p > v);
      }
      prev = Some(v);
    }
  }
  let sampled = image.thumbnail(40, 40);
  info.colors = sampled
    .pixels()
    .map(|(_, _, image::Rgba([r, g, b, _]))| (r >> 4, g >> 4, b >> 4))
    .collect::<HashSet<_>>()
    .len();
  let mut totals = [0_u32; 4];
  for (_, _, pixel) in sampled.pixels() {
    for (sum, v) in totals.iter_mut().zip(pixel.0) {
      *sum = sum.saturating_add(u32::from(v));
    }
  }
  let count = sampled.width().saturating_mul(sampled.height()).max(1);
  info.mean = totals.map(|v| v.checked_div(count).unwrap_or_default() as u8);
  info.hash = Some(hash);
  Some(info)
}

async fn load(
  client: &GuardedClient,
  url: &str,
  probe: bool,
  allow_remote: bool,
) -> Option<Vec<u8>> {
  if let Some(data) = url.strip_prefix("data:image/") {
    let (_, encoded) = data.split_once(";base64,")?;
    if encoded.len() > 7 * 1024 * 1024 {
      return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
      .decode(encoded)
      .ok()?;
    return (bytes.len() <= MAX_BYTES).then_some(bytes);
  }
  if !allow_remote {
    return None;
  }
  let mut req = client.get(url).ok()?.timeout(Duration::from_secs(8));
  if probe {
    req = req.header("Range", "bytes=0-65535");
  }
  let mut res = req.send().await.ok()?.error_for_status().ok()?;
  if !probe
    && res
      .content_length()
      .is_some_and(|len| len > MAX_BYTES as u64)
  {
    return None;
  }
  let mut bytes = Vec::new();
  while let Some(chunk) = res.chunk().await.ok()? {
    if probe {
      let remaining = 65536_usize.saturating_sub(bytes.len());
      bytes.extend(chunk.iter().take(remaining));
      if bytes.len() == 65536 {
        break;
      }
    } else {
      if bytes.len().saturating_add(chunk.len()) > MAX_BYTES {
        return None;
      }
      bytes.extend_from_slice(&chunk);
    }
  }
  Some(bytes)
}

fn classify(hints: &str, info: &Info) -> &'static str {
  let (w, h) = info.size.unwrap_or_default();
  let text = hints.to_ascii_lowercase();
  let has = |tokens: &[&str]| {
    text
      .split(|c: char| !c.is_ascii_alphanumeric())
      .any(|word| tokens.contains(&word))
  };
  if has(&["favicon", "ico"]) {
    "icon"
  } else if has(&["wordmark", "logotype"])
    || (has(&["logo"]) && h > 0 && u64::from(w).saturating_mul(2) >= u64::from(h).saturating_mul(5))
  {
    "wordmark"
  } else if has(&["logo", "brand"]) {
    "logo"
  } else if has(&["pattern", "texture", "tile"]) {
    "pattern"
  } else if has(&["icon", "icons", "emoji"]) || (w > 0 && w.max(h) <= 64) {
    "icon"
  } else if has(&["illustration", "drawing", "cartoon"]) {
    "illustration"
  } else if has(&["graphic", "diagram", "chart", "infographic", "svg"]) {
    "graphic"
  } else if has(&["photograph", "photography", "photo", "photos", "portrait"]) || info.colors > 250
  {
    "photography"
  } else if info.colors > 0 {
    "graphic"
  } else {
    "other"
  }
}
#[derive(Default)]
struct Hints {
  order: usize,
  alt: Option<String>,
  context: String,
  size: Option<(u32, u32)>,
}

fn metadata(html: &str, base: &str) -> HashMap<String, Hints> {
  let mut out = HashMap::new();
  let Ok(url) = Url::parse(base) else {
    return out;
  };
  let root = parse_html().one(html).document_node;
  if let Ok(images) = root.select("img[src],img[data-src],link[rel~=icon]") {
    for (order, image) in images.enumerate() {
      let attrs = image.attributes.borrow();
      let Some(src) = attrs
        .get("src")
        .or_else(|| attrs.get("data-src"))
        .or_else(|| attrs.get("href"))
      else {
        continue;
      };
      let Ok(link) = url.join(src) else { continue };
      let size = attrs
        .get("width")
        .zip(attrs.get("height"))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
      let context = ["id", "class", "role", "aria-label", "rel", "alt"]
        .iter()
        .filter_map(|k| attrs.get(*k))
        .collect::<Vec<_>>()
        .join(" ");
      out.entry(link.to_string()).or_insert_with(|| Hints {
        order,
        alt: attrs.get("alt").map(str::to_owned),
        context,
        size,
      });
    }
  }
  out
}

pub(crate) async fn enrich(meta: &ScrapeMeta, config: &Config, document: &mut Document) {
  let Some(Format::Images(opts)) = meta.options.format_of_type("images") else {
    return;
  };
  let visual = opts.dedupe == Some(Dedupe::Visual);
  let dims = opts.enrich.contains(&Enrichment::Dimensions);
  let class = opts.enrich.contains(&Enrichment::Classification);
  let detailed = opts.detailed == Some(true)
    || !opts.enrich.is_empty()
    || (visual && opts.detailed != Some(false));
  if !detailed && !visual {
    return;
  }
  if opts.enrich.contains(&Enrichment::File) {
    crate::transformers::merge_warning(
      document,
      "Image file hosting (enrich: 'file') is not configured on this instance.",
    );
  }
  let base = document.metadata.url.as_deref().unwrap_or(&meta.url);
  let hints = metadata(document.html.as_deref().unwrap_or_default(), base);
  let mut urls = document.images.take().unwrap_or_default();
  urls.sort_by_cached_key(|url| {
    (
      hints.get(url).map(|h| h.order).unwrap_or(usize::MAX),
      url.clone(),
    )
  });
  let client = GuardedClient::new(config, 5, false, |b| b);
  let remote = meta.internal.uploaded_file.is_none();
  let may_fetch = visual || dims || class;
  let pixels = visual || class;
  let budget = Duration::from_millis(meta.options.timeout.unwrap_or(300_000))
    .saturating_sub(meta.started.elapsed())
    .min(Duration::from_secs(12));
  let now = tokio::time::Instant::now();
  let deadline = now.checked_add(budget).unwrap_or(now);
  let results = stream::iter(urls.into_iter().enumerate().map(|(i, url)| {
    let client = client.clone();
    async move {
      let info = tokio::time::timeout_at(deadline, async {
        if !may_fetch || i >= 50 || tokio::time::Instant::now() >= deadline {
          return None;
        }
        let permit = DECODERS.clone().acquire_owned().await.ok()?;
        let bytes = load(&client, &url, !pixels, remote).await?;
        tokio::task::spawn_blocking(move || {
          let _permit = permit;
          analyze(bytes, pixels)
        })
        .await
        .ok()?
      })
      .await
      .ok()
      .flatten()
      .unwrap_or_default();
      (url, info)
    }
  }))
  .buffered(6);
  futures::pin_mut!(results);
  let mut seen = Vec::new();
  let mut images = Vec::new();
  let mut details = Vec::new();
  while let Some((url, mut info)) = results.next().await {
    let hint = hints.get(&url);
    info.size = info.size.or_else(|| hint.and_then(|h| h.size));
    if visual && let Some(hash) = info.hash {
      if seen
        .iter()
        .any(|(other, size, mean): &(u64, Option<(u32, u32)>, [u8; 4])| {
          let same_shape = match (size, info.size) {
            (Some((a, b)), Some((c, d))) => {
              (f64::from(*a) / f64::from(*b) - f64::from(c) / f64::from(d)).abs() < 0.05
            }
            _ => false,
          };
          // Difference hashes alone collapse all solid-color swatches.
          same_shape
            && (hash ^ other).count_ones() <= 6
            && mean.iter().zip(info.mean).all(|(a, b)| a.abs_diff(b) <= 24)
        })
      {
        continue;
      }
      seen.push((hash, info.size, info.mean));
    }
    if detailed {
      let mut detail = serde_json::Map::new();
      detail.insert("url".into(), json!(url));
      detail.insert("alt".into(), json!(hint.and_then(|h| h.alt.as_ref())));
      if dims && let Some((w, h)) = info.size {
        detail.insert("width".into(), json!(w));
        detail.insert("height".into(), json!(h));
      }
      if class {
        let path = Url::parse(&url)
          .ok()
          .filter(|u| u.scheme() != "data")
          .map(|u| u.path().to_owned())
          .unwrap_or_default();
        detail.insert(
          "classification".into(),
          Value::from(classify(
            &format!(
              "{} {}",
              path,
              hint.map(|h| h.context.as_str()).unwrap_or_default()
            ),
            &info,
          )),
        );
      }
      details.push(Value::Object(detail));
    }
    images.push(url);
  }
  document.images = Some(images);
  document.image_details = detailed.then_some(details);
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn reads_png_and_skips_corrupt_input() -> Result<(), Box<dyn std::error::Error>> {
    let mut source = Cursor::new(Vec::new());
    image::GrayImage::from_fn(24, 12, |x, _| image::Luma([x as u8]))
      .write_to(&mut source, image::ImageFormat::Png)?;
    let info = analyze(source.into_inner(), true).ok_or("missing fingerprint")?;
    assert_eq!(info.size, Some((24, 12)));
    assert!(info.hash.is_some());
    assert_eq!(classify("/brand-logo.png", &info), "logo");
    assert!(analyze(vec![0, 1, 2], true).is_none());
    Ok(())
  }
}
