//! Image analysis helpers ported from
//! `apps/api/src/scraper/scrapeURL/lib/imageAnalysis.ts`: dimension probing,
//! content sniffing, visual fingerprints, visual deduplication and the
//! lightweight image classifier.
use super::images::{ContextHints, ImageCandidate, ImageSource};
use base64::Engine as _;
use regex::Regex;
use std::{
  collections::{BTreeSet, HashMap, HashSet},
  hash::{Hash, Hasher},
  io::Cursor,
  sync::LazyLock,
};
use url::Url;

pub(crate) const DEFAULT_IMAGE_MAX_BYTES: usize = 5 * 1024 * 1024;
pub(crate) const DEFAULT_DIMENSION_PROBE_BYTES: usize = 64 * 1024;
const MAX_DECODE_PIXELS: u64 = 16_777_216;
const DHASH_WIDTH: usize = 9;
const DHASH_HEIGHT: usize = 8;
const DHASH_MAX_HAMMING: u32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageDimensions {
  pub width: u32,
  pub height: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PixelStats {
  pub unique_quantized_colors: usize,
  pub transparent_ratio: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VisualFingerprint {
  pub content_hash: u64,
  pub d_hash: Option<u64>,
  pub is_low_variance: bool,
  pub mean_rgb: Option<[u8; 3]>,
  pub pixel_stats: Option<PixelStats>,
}

#[derive(Debug, Clone)]
pub(crate) struct BrandingSignals {
  pub logo_url: Option<String>,
  pub favicon_url: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct FetchedBytes {
  pub bytes: Vec<u8>,
  pub content_type: String,
  pub byte_length: u64,
  pub is_partial: bool,
}

static RESIZE_QUERY_PARAMS: &[&str] = &[
  "w", "width", "h", "height", "q", "quality", "dpr", "imwidth", "impolicy", "resize", "size",
  "auto", "format", "fm",
];

// ---------------------------------------------------------------------------
// Content sniffing
// ---------------------------------------------------------------------------

fn starts_with_pattern(bytes: &[u8], pattern: &[Option<u8>]) -> bool {
  if bytes.len() < pattern.len() {
    return false;
  }
  pattern
    .iter()
    .enumerate()
    .all(|(idx, expected)| expected.is_none_or(|value| bytes.get(idx) == Some(&value)))
}

const MAGIC_SIGNATURES: &[(&str, &[Option<u8>])] = &[
  (
    "image/png",
    &[
      Some(0x89),
      Some(0x50),
      Some(0x4e),
      Some(0x47),
      Some(0x0d),
      Some(0x0a),
      Some(0x1a),
      Some(0x0a),
    ],
  ),
  ("image/jpeg", &[Some(0xff), Some(0xd8), Some(0xff)]),
  (
    "image/gif",
    &[Some(0x47), Some(0x49), Some(0x46), Some(0x38)],
  ),
  (
    "image/tiff",
    &[Some(0x49), Some(0x49), Some(0x2a), Some(0x00)],
  ),
  (
    "image/tiff",
    &[Some(0x4d), Some(0x4d), Some(0x00), Some(0x2a)],
  ),
  ("image/bmp", &[Some(0x42), Some(0x4d)]),
  (
    "image/jp2",
    &[
      Some(0x00),
      Some(0x00),
      Some(0x00),
      Some(0x0c),
      Some(0x6a),
      Some(0x50),
      Some(0x20),
      Some(0x20),
      Some(0x0d),
      Some(0x0a),
      Some(0x87),
      Some(0x0a),
    ],
  ),
  (
    "image/jp2",
    &[Some(0xff), Some(0x4f), Some(0xff), Some(0x51)],
  ),
  (
    "image/webp",
    &[
      Some(0x52),
      Some(0x49),
      Some(0x46),
      Some(0x46),
      None,
      None,
      None,
      None,
      Some(0x57),
      Some(0x45),
      Some(0x42),
      Some(0x50),
    ],
  ),
  (
    "image/avif",
    &[
      None,
      None,
      None,
      None,
      Some(0x66),
      Some(0x74),
      Some(0x79),
      Some(0x70),
      Some(0x61),
      Some(0x76),
      Some(0x69),
      Some(0x66),
    ],
  ),
  (
    "image/avif",
    &[
      None,
      None,
      None,
      None,
      Some(0x66),
      Some(0x74),
      Some(0x79),
      Some(0x70),
      Some(0x61),
      Some(0x76),
      Some(0x69),
      Some(0x73),
    ],
  ),
];

fn sniff_magic(bytes: &[u8]) -> Option<&'static str> {
  MAGIC_SIGNATURES
    .iter()
    .find_map(|(content_type, magic)| starts_with_pattern(bytes, magic).then_some(*content_type))
}

pub(crate) fn sniff_extended_content_type(bytes: &[u8]) -> Option<&'static str> {
  if let Some(kind) = sniff_magic(bytes) {
    return Some(kind);
  }
  if bytes.len() >= 4
    && bytes.first() == Some(&0x00)
    && bytes.get(1) == Some(&0x00)
    && bytes.get(2).is_some_and(|b| matches!(*b, 0x01 | 0x02))
    && bytes.get(3) == Some(&0x00)
  {
    return Some("image/x-icon");
  }
  let head_len = bytes.len().min(512);
  let head = String::from_utf8_lossy(bytes.get(..head_len).unwrap_or_default());
  let head = head.trim_start_matches('\u{feff}').trim_start();
  if head.starts_with("<svg") {
    return Some("image/svg+xml");
  }
  if head.starts_with("<?xml") && head.to_ascii_lowercase().contains("<svg") {
    return Some("image/svg+xml");
  }
  None
}

fn percent_decode(value: &str) -> String {
  let bytes = value.as_bytes();
  let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
  let mut i = 0_usize;
  while let Some(&byte) = bytes.get(i) {
    if byte == b'%'
      && let Some(pair) = bytes.get(i.saturating_add(1)..i.saturating_add(3))
      && let (Some(hi), Some(lo)) = (pair.first(), pair.get(1))
      && let (Some(hi), Some(lo)) = (
        char::from_u32(u32::from(*hi)).and_then(|c| c.to_digit(16)),
        char::from_u32(u32::from(*lo)).and_then(|c| c.to_digit(16)),
      )
    {
      out.push(hi.saturating_mul(16).saturating_add(lo) as u8);
      i = i.saturating_add(3);
      continue;
    }
    out.push(byte);
    i = i.saturating_add(1);
  }
  String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

pub(crate) fn decode_data_image_uri(url: &str, max_bytes: usize) -> Option<FetchedBytes> {
  if !url.to_ascii_lowercase().starts_with("data:") {
    return None;
  }
  let comma = url.find(',')?;
  let header = url.get(5..comma)?;
  let header_parts: Vec<String> = header
    .split(';')
    .map(|part| part.trim().to_ascii_lowercase())
    .filter(|part| !part.is_empty())
    .collect();
  let content_type = header_parts.first()?.clone();
  if !content_type.starts_with("image/")
    || content_type.len() <= "image/".len()
    || !content_type
      .get("image/".len()..)?
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
  {
    return None;
  }
  let is_base64 = header_parts.iter().skip(1).any(|part| part == "base64");
  let payload = url.get(comma.saturating_add(1)..)?;
  if is_base64 {
    let estimated = payload
      .len()
      .saturating_mul(3)
      .saturating_add(3)
      .checked_div(4)
      .unwrap_or(usize::MAX);
    if estimated > max_bytes {
      return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
      .decode(payload.trim())
      .ok()?;
    if bytes.is_empty() || bytes.len() > max_bytes {
      return None;
    }
    let verified = sniff_extended_content_type(&bytes)?;
    let byte_length = bytes.len() as u64;
    return Some(FetchedBytes {
      bytes,
      content_type: verified.to_string(),
      byte_length,
      is_partial: false,
    });
  }
  if content_type == "image/svg+xml" {
    if payload.len() > max_bytes.saturating_mul(3) {
      return None;
    }
    let decoded = percent_decode(payload);
    let bytes = decoded.into_bytes();
    if bytes.is_empty() || bytes.len() > max_bytes {
      return None;
    }
    if sniff_extended_content_type(&bytes) != Some("image/svg+xml") {
      return None;
    }
    let byte_length = bytes.len() as u64;
    return Some(FetchedBytes {
      bytes,
      content_type: "image/svg+xml".to_string(),
      byte_length,
      is_partial: false,
    });
  }
  None
}

// ---------------------------------------------------------------------------
// Dimension probing
// ---------------------------------------------------------------------------

fn u16_be(bytes: &[u8], offset: usize) -> Option<u16> {
  let slice = bytes.get(offset..offset.saturating_add(2))?;
  Some(u16::from_be_bytes([*slice.first()?, *slice.get(1)?]))
}

fn u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
  let slice = bytes.get(offset..offset.saturating_add(2))?;
  Some(u16::from_le_bytes([*slice.first()?, *slice.get(1)?]))
}

fn u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
  let slice = bytes.get(offset..offset.saturating_add(4))?;
  Some(u32::from_be_bytes([
    *slice.first()?,
    *slice.get(1)?,
    *slice.get(2)?,
    *slice.get(3)?,
  ]))
}

fn u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
  let slice = bytes.get(offset..offset.saturating_add(4))?;
  Some(u32::from_le_bytes([
    *slice.first()?,
    *slice.get(1)?,
    *slice.get(2)?,
    *slice.get(3)?,
  ]))
}

fn i32_le(bytes: &[u8], offset: usize) -> Option<i32> {
  let slice = bytes.get(offset..offset.saturating_add(4))?;
  Some(i32::from_le_bytes([
    *slice.first()?,
    *slice.get(1)?,
    *slice.get(2)?,
    *slice.get(3)?,
  ]))
}

fn valid_dims(width: f64, height: f64) -> Option<ImageDimensions> {
  if !width.is_finite() || !height.is_finite() {
    return None;
  }
  let rounded_w = width.round();
  let rounded_h = height.round();
  if rounded_w <= 0.0 || rounded_h <= 0.0 || rounded_w > 65_536.0 || rounded_h > 65_536.0 {
    return None;
  }
  Some(ImageDimensions {
    width: rounded_w as u32,
    height: rounded_h as u32,
  })
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 24
    || bytes.get(0..4) != Some(&[0x89, 0x50, 0x4e, 0x47][..])
    || bytes.get(12..16) != Some(b"IHDR".as_slice())
  {
    return None;
  }
  valid_dims(f64::from(u32_be(bytes, 16)?), f64::from(u32_be(bytes, 20)?))
}

fn parse_gif_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 10 || bytes.get(0..4) != Some(&[0x47, 0x49, 0x46, 0x38][..]) {
    return None;
  }
  valid_dims(f64::from(u16_le(bytes, 6)?), f64::from(u16_le(bytes, 8)?))
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 4 || bytes.first() != Some(&0xff) || bytes.get(1) != Some(&0xd8) {
    return None;
  }
  let mut offset = 2_usize;
  while offset.saturating_add(3) < bytes.len() {
    if bytes.get(offset) != Some(&0xff) {
      offset = offset.saturating_add(1);
      continue;
    }
    while offset < bytes.len() && bytes.get(offset) == Some(&0xff) {
      offset = offset.saturating_add(1);
    }
    if offset >= bytes.len() {
      break;
    }
    let marker = *bytes.get(offset)?;
    offset = offset.saturating_add(1);
    if marker == 0x00 || marker == 0x01 || (0xd0..=0xd9).contains(&marker) {
      if marker == 0xd9 {
        break;
      }
      continue;
    }
    if offset.saturating_add(2) > bytes.len() {
      break;
    }
    let segment_length = usize::from(u16_be(bytes, offset)?);
    if segment_length < 2 {
      break;
    }
    let is_sof =
      (0xc0..=0xcf).contains(&marker) && marker != 0xc4 && marker != 0xc8 && marker != 0xcc;
    if is_sof {
      if offset.saturating_add(7) > bytes.len() {
        break;
      }
      let height = u16_be(bytes, offset.saturating_add(3))?;
      let width = u16_be(bytes, offset.saturating_add(5))?;
      return valid_dims(f64::from(width), f64::from(height));
    }
    offset = offset.saturating_add(segment_length);
  }
  None
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 25
    || bytes.get(0..4) != Some(b"RIFF".as_slice())
    || bytes.get(8..12) != Some(b"WEBP".as_slice())
  {
    return None;
  }
  let chunk_tag = bytes.get(12..16)?;
  if chunk_tag == b"VP8X" && bytes.len() >= 30 {
    let width = 1_u32.saturating_add(
      u32::from(*bytes.get(24)?)
        | (u32::from(*bytes.get(25)?) << 8)
        | (u32::from(*bytes.get(26)?) << 16),
    );
    let height = 1_u32.saturating_add(
      u32::from(*bytes.get(27)?)
        | (u32::from(*bytes.get(28)?) << 8)
        | (u32::from(*bytes.get(29)?) << 16),
    );
    return valid_dims(f64::from(width), f64::from(height));
  }
  if chunk_tag == b"VP8L" && bytes.len() >= 25 && bytes.get(20) == Some(&0x2f) {
    let bits = u32_le(bytes, 21)?;
    let width = (bits & 0x3f_ff).saturating_add(1);
    let height = ((bits >> 14) & 0x3f_ff).saturating_add(1);
    return valid_dims(f64::from(width), f64::from(height));
  }
  if chunk_tag == b"VP8 "
    && bytes.len() >= 30
    && bytes.get(23) == Some(&0x9d)
    && bytes.get(24) == Some(&0x01)
    && bytes.get(25) == Some(&0x2a)
  {
    let width = u32::from(u16_le(bytes, 26)?) & 0x3f_ff;
    let height = u32::from(u16_le(bytes, 28)?) & 0x3f_ff;
    return valid_dims(f64::from(width), f64::from(height));
  }
  None
}

fn parse_bmp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 26 || bytes.get(0..2) != Some(b"BM".as_slice()) {
    return None;
  }
  let dib_header_size = u32_le(bytes, 14)?;
  if dib_header_size == 12 && bytes.len() >= 22 {
    return valid_dims(f64::from(u16_le(bytes, 18)?), f64::from(u16_le(bytes, 20)?));
  }
  valid_dims(
    f64::from(i32_le(bytes, 18)?.unsigned_abs()),
    f64::from(i32_le(bytes, 22)?.unsigned_abs()),
  )
}

fn parse_ico_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 22
    || bytes.first() != Some(&0x00)
    || bytes.get(1) != Some(&0x00)
    || !bytes.get(2).is_some_and(|b| matches!(*b, 0x01 | 0x02))
    || bytes.get(3) != Some(&0x00)
  {
    return None;
  }
  let count = usize::from(u16_le(bytes, 4)?);
  let mut best: Option<ImageDimensions> = None;
  let mut best_area = 0_u32;
  for i in 0..count {
    let entry_offset = 6_usize.saturating_add(i.saturating_mul(16));
    if entry_offset.saturating_add(2) > bytes.len() {
      break;
    }
    let w = match bytes.get(entry_offset)? {
      0 => 256_u32,
      value => u32::from(*value),
    };
    let h = match bytes.get(entry_offset.saturating_add(1))? {
      0 => 256_u32,
      value => u32::from(*value),
    };
    let area = w.saturating_mul(h);
    if area > best_area {
      best_area = area;
      best = Some(ImageDimensions {
        width: w,
        height: h,
      });
    }
  }
  best
}

fn parse_tiff_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 16 {
    return None;
  }
  let little_endian = bytes.get(0..2) == Some(b"II".as_slice());
  let big_endian = bytes.get(0..2) == Some(b"MM".as_slice());
  if !little_endian && !big_endian {
    return None;
  }
  let read_u16 = |offset: usize| {
    if little_endian {
      u16_le(bytes, offset)
    } else {
      u16_be(bytes, offset)
    }
  };
  let read_u32 = |offset: usize| {
    if little_endian {
      u32_le(bytes, offset)
    } else {
      u32_be(bytes, offset)
    }
  };
  if read_u16(2)? != 42 {
    return None;
  }
  let ifd_offset = read_u32(4)? as usize;
  if ifd_offset.saturating_add(2) > bytes.len() {
    return None;
  }
  let num_entries = usize::from(read_u16(ifd_offset)?);
  let mut width: Option<u32> = None;
  let mut height: Option<u32> = None;
  for i in 0..num_entries {
    let entry_offset = ifd_offset
      .saturating_add(2)
      .saturating_add(i.saturating_mul(12));
    if entry_offset.saturating_add(12) > bytes.len() {
      break;
    }
    let tag = read_u16(entry_offset)?;
    let kind = read_u16(entry_offset.saturating_add(2))?;
    let value = match kind {
      3 => read_u16(entry_offset.saturating_add(8)).map(u32::from),
      4 => read_u32(entry_offset.saturating_add(8)),
      _ => None,
    };
    if tag == 256
      && let Some(value) = value
    {
      width = Some(value);
    } else if tag == 257
      && let Some(value) = value
    {
      height = Some(value);
    }
    if let (Some(width), Some(height)) = (width, height) {
      return valid_dims(f64::from(width), f64::from(height));
    }
  }
  None
}

fn parse_iso_bmff_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  if bytes.len() < 24 || bytes.get(4..8) != Some(b"ftyp".as_slice()) {
    return None;
  }
  let mut best: Option<ImageDimensions> = None;
  let mut best_area = 0_u64;
  scan_boxes(bytes, 0, bytes.len(), &mut best, &mut best_area, 0);
  best
}

fn scan_boxes(
  bytes: &[u8],
  start: usize,
  end: usize,
  best: &mut Option<ImageDimensions>,
  best_area: &mut u64,
  depth: usize,
) {
  if depth > 16 {
    return;
  }
  let mut offset = start;
  while offset.saturating_add(8) <= end {
    let Some(mut size) = u32_be(bytes, offset).map(u64::from) else {
      break;
    };
    let Some(box_type) = bytes.get(offset.saturating_add(4)..offset.saturating_add(8)) else {
      break;
    };
    let mut header_size = 8_usize;
    if size == 1 {
      if offset.saturating_add(16) > end {
        break;
      }
      let Some(high) = u32_be(bytes, offset.saturating_add(8)) else {
        break;
      };
      let Some(low) = u32_be(bytes, offset.saturating_add(12)) else {
        break;
      };
      size = (u64::from(high) << 32) | u64::from(low);
      header_size = 16;
    } else if size == 0 {
      size = end.saturating_sub(offset) as u64;
    }
    if size < header_size as u64 {
      break;
    }
    let box_end = end.min(offset.saturating_add(usize::try_from(size).unwrap_or(usize::MAX)));
    if box_type == b"ispe".as_slice()
      && box_end >= offset.saturating_add(header_size).saturating_add(12)
    {
      if let (Some(width), Some(height)) = (
        u32_be(bytes, offset.saturating_add(header_size).saturating_add(4)),
        u32_be(bytes, offset.saturating_add(header_size).saturating_add(8)),
      ) && let Some(dims) = valid_dims(f64::from(width), f64::from(height))
      {
        let area = u64::from(dims.width).saturating_mul(u64::from(dims.height));
        if area > *best_area {
          *best_area = area;
          *best = Some(dims);
        }
      }
    } else if box_type == b"meta".as_slice() {
      if offset.saturating_add(header_size).saturating_add(4) < box_end {
        scan_boxes(
          bytes,
          offset.saturating_add(header_size).saturating_add(4),
          box_end,
          best,
          best_area,
          depth.saturating_add(1),
        );
      }
    } else if box_type == b"iprp".as_slice() || box_type == b"ipco".as_slice() {
      scan_boxes(
        bytes,
        offset.saturating_add(header_size),
        box_end,
        best,
        best_area,
        depth.saturating_add(1),
      );
    }
    let Some(next_offset) = offset.checked_add(usize::try_from(size).unwrap_or(usize::MAX)) else {
      break;
    };
    if next_offset > end {
      break;
    }
    offset = next_offset;
  }
}

static SVG_TAG_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)<svg\b([^>]*)>").ok());
static SVG_WIDTH_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r#"(?i)(?:^|\s)width\s*=\s*["']([^"']+)["']"#).ok());
static SVG_HEIGHT_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r#"(?i)(?:^|\s)height\s*=\s*["']([^"']+)["']"#).ok());
static SVG_VIEWBOX_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r#"(?i)(?:^|\s)viewBox\s*=\s*["']([^"']+)["']"#).ok());
static SVG_NUMERIC_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)^\s*([0-9]+(?:\.[0-9]+)?)\s*(?:px)?\s*$").ok());

fn parse_svg_numeric_attr(value: Option<&str>) -> Option<f64> {
  let value = value?;
  let re = SVG_NUMERIC_RE.as_ref()?;
  let caps = re.captures(value)?;
  let parsed: f64 = caps.get(1)?.as_str().parse().ok()?;
  (parsed.is_finite() && parsed > 0.0).then_some(parsed)
}

fn parse_svg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
  let head_len = bytes.len().min(4096);
  let head = String::from_utf8_lossy(bytes.get(..head_len)?);
  let tag_caps = SVG_TAG_RE.as_ref()?.captures(&head)?;
  let attrs = tag_caps.get(1)?.as_str();
  let width_attr = SVG_WIDTH_RE
    .as_ref()
    .and_then(|re| re.captures(attrs))
    .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()));
  let height_attr = SVG_HEIGHT_RE
    .as_ref()
    .and_then(|re| re.captures(attrs))
    .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()));
  let width = parse_svg_numeric_attr(width_attr.as_deref());
  let height = parse_svg_numeric_attr(height_attr.as_deref());
  if let (Some(width), Some(height)) = (width, height) {
    return valid_dims(width, height);
  }
  let view_box = SVG_VIEWBOX_RE
    .as_ref()
    .and_then(|re| re.captures(attrs))
    .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()));
  if let Some(view_box) = view_box {
    let parts: Vec<Option<f64>> = view_box
      .trim()
      .split(|c: char| c.is_whitespace() || c == ',')
      .filter(|part| !part.is_empty())
      .map(|part| part.parse::<f64>().ok())
      .collect();
    if parts.len() == 4
      && parts.iter().all(Option::is_some)
      && let (Some(Some(vb_w)), Some(Some(vb_h))) = (parts.get(2), parts.get(3))
    {
      let (vb_w, vb_h) = (*vb_w, *vb_h);
      if let Some(width) = width
        && vb_w > 0.0
        && vb_h > 0.0
      {
        return valid_dims(width, width * vb_h / vb_w);
      }
      if let Some(height) = height
        && vb_w > 0.0
        && vb_h > 0.0
      {
        return valid_dims(height * vb_w / vb_h, height);
      }
      return valid_dims(vb_w, vb_h);
    }
  }
  None
}

pub(crate) fn extract_image_dimensions(
  bytes: &[u8],
  content_type: Option<&str>,
) -> Option<ImageDimensions> {
  if bytes.is_empty() {
    return None;
  }
  if content_type == Some("image/svg+xml") {
    return parse_svg_dimensions(bytes);
  }
  parse_png_dimensions(bytes)
    .or_else(|| parse_jpeg_dimensions(bytes))
    .or_else(|| parse_gif_dimensions(bytes))
    .or_else(|| parse_webp_dimensions(bytes))
    .or_else(|| parse_bmp_dimensions(bytes))
    .or_else(|| parse_ico_dimensions(bytes))
    .or_else(|| parse_iso_bmff_dimensions(bytes))
    .or_else(|| parse_tiff_dimensions(bytes))
    .or_else(|| parse_svg_dimensions(bytes))
}

// ---------------------------------------------------------------------------
// Visual fingerprints
// ---------------------------------------------------------------------------

fn hash_bytes(bytes: &[u8]) -> u64 {
  let mut hasher = std::collections::hash_map::DefaultHasher::new();
  bytes.hash(&mut hasher);
  hasher.finish()
}

fn finalize_dhash_bins(bins: &mut [f64; 72], counts: &[u32; 72]) -> (u64, bool) {
  let mut sum = 0.0_f64;
  let mut sum_sq = 0.0_f64;
  for (idx, bin) in bins.iter_mut().enumerate() {
    let count = counts.get(idx).copied().unwrap_or(0);
    if count > 0 {
      *bin /= f64::from(count);
    }
    sum += *bin;
    sum_sq += *bin * *bin;
  }
  let total = 72.0_f64;
  let mean = sum / total;
  let variance = sum_sq / total - mean * mean;
  let mut hash = 0_u64;
  let mut bit = 0_u32;
  for y in 0..DHASH_HEIGHT {
    for x in 0..(DHASH_WIDTH - 1) {
      let idx = y.saturating_mul(DHASH_WIDTH).saturating_add(x);
      let left = bins.get(idx).copied().unwrap_or(0.0);
      let right = bins.get(idx.saturating_add(1)).copied().unwrap_or(0.0);
      if left > right {
        hash |= 1_u64.checked_shl(bit).unwrap_or(0);
      }
      bit = bit.saturating_add(1);
    }
  }
  (hash, variance < 16.0)
}

struct DecodedSummary {
  d_hash: u64,
  is_low_variance: bool,
  mean_rgb: [u8; 3],
  pixel_stats: PixelStats,
}

fn decode_raster_summary(bytes: &[u8]) -> Option<DecodedSummary> {
  let reader = image::ImageReader::new(Cursor::new(bytes))
    .with_guessed_format()
    .ok()?;
  let (width, height) = reader.into_dimensions().ok()?;
  if width == 0
    || height == 0
    || u64::from(width).saturating_mul(u64::from(height)) > MAX_DECODE_PIXELS
  {
    return None;
  }
  let mut reader = image::ImageReader::new(Cursor::new(bytes))
    .with_guessed_format()
    .ok()?;
  let mut limits = image::Limits::default();
  limits.max_alloc = Some(96 * 1024 * 1024);
  limits.max_image_width = Some(16_384);
  limits.max_image_height = Some(16_384);
  reader.limits(limits);
  let image = reader.decode().ok()?.to_rgba8();
  let (w, h) = (image.width(), image.height());
  if w == 0 || h == 0 {
    return None;
  }
  let mut bins = [0.0_f64; 72];
  let mut counts = [0_u32; 72];
  let sample_step_x = w.checked_div(64).unwrap_or(0).max(1);
  let sample_step_y = h.checked_div(64).unwrap_or(0).max(1);
  let mut quantized: HashSet<u32> = HashSet::new();
  let mut r_sum = 0_u64;
  let mut g_sum = 0_u64;
  let mut b_sum = 0_u64;
  let mut opaque_count = 0_u64;
  let mut transparent_count = 0_u64;
  let large = w >= DHASH_WIDTH as u32 && h >= DHASH_HEIGHT as u32;
  for (y, row) in image.rows().enumerate() {
    let y_u32 = y as u32;
    for (x, pixel) in row.enumerate() {
      let x_u32 = x as u32;
      let [r, g, b, a] = pixel.0;
      let alpha = f64::from(a) / 255.0;
      let cr = f64::from(r) * alpha + 255.0 * (1.0 - alpha);
      let cg = f64::from(g) * alpha + 255.0 * (1.0 - alpha);
      let cb = f64::from(b) * alpha + 255.0 * (1.0 - alpha);
      let lum = 0.299 * cr + 0.587 * cg + 0.114 * cb;
      if large {
        let bx = ((f64::from(x_u32) * 9.0) / f64::from(w)).floor() as usize;
        let by = ((f64::from(y_u32) * 8.0) / f64::from(h)).floor() as usize;
        let bx = bx.min(DHASH_WIDTH - 1);
        let by = by.min(DHASH_HEIGHT - 1);
        let idx = by.saturating_mul(DHASH_WIDTH).saturating_add(bx);
        if let (Some(bin), Some(count)) = (bins.get_mut(idx), counts.get_mut(idx)) {
          *bin += lum;
          *count = count.saturating_add(1);
        }
      } else {
        for by in 0..DHASH_HEIGHT {
          let y_start = by.saturating_mul(h as usize) / DHASH_HEIGHT;
          let y_end_raw = (by.saturating_add(1)).saturating_mul(h as usize) / DHASH_HEIGHT;
          let y_end = (h as usize).min(y_end_raw.max(y_start.saturating_add(1)));
          if y < y_start || y >= y_end {
            continue;
          }
          for bx in 0..DHASH_WIDTH {
            let x_start = bx.saturating_mul(w as usize) / DHASH_WIDTH;
            let x_end_raw = (bx.saturating_add(1)).saturating_mul(w as usize) / DHASH_WIDTH;
            let x_end = (w as usize).min(x_end_raw.max(x_start.saturating_add(1)));
            if x < x_start || x >= x_end {
              continue;
            }
            let idx = by.saturating_mul(DHASH_WIDTH).saturating_add(bx);
            if let (Some(bin), Some(count)) = (bins.get_mut(idx), counts.get_mut(idx)) {
              *bin += lum;
              *count = count.saturating_add(1);
            }
          }
        }
      }
      if a < 128 {
        transparent_count = transparent_count.saturating_add(1);
      } else {
        r_sum = r_sum.saturating_add(u64::from(r));
        g_sum = g_sum.saturating_add(u64::from(g));
        b_sum = b_sum.saturating_add(u64::from(b));
        opaque_count = opaque_count.saturating_add(1);
        if x_u32.checked_rem(sample_step_x) == Some(0)
          && y_u32.checked_rem(sample_step_y) == Some(0)
        {
          let key = (u32::from(r >> 3) << 10) | (u32::from(g >> 3) << 5) | u32::from(b >> 3);
          quantized.insert(key);
        }
      }
    }
  }
  let (d_hash, is_low_variance) = finalize_dhash_bins(&mut bins, &counts);
  let mean_rgb = if opaque_count > 0 {
    [
      ((r_sum as f64) / (opaque_count as f64)).round() as u8,
      ((g_sum as f64) / (opaque_count as f64)).round() as u8,
      ((b_sum as f64) / (opaque_count as f64)).round() as u8,
    ]
  } else {
    [255, 255, 255]
  };
  let pixel_count = u64::from(w).saturating_mul(u64::from(h));
  let transparent_ratio = if pixel_count > 0 {
    (transparent_count as f64) / (pixel_count as f64)
  } else {
    0.0
  };
  Some(DecodedSummary {
    d_hash,
    is_low_variance,
    mean_rgb,
    pixel_stats: PixelStats {
      unique_quantized_colors: quantized.len(),
      transparent_ratio,
    },
  })
}

static SVG_COMMENT_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").ok());
static WHITESPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());

pub(crate) fn compute_visual_fingerprint(
  bytes: &[u8],
  content_type: Option<&str>,
) -> VisualFingerprint {
  if content_type == Some("image/svg+xml") {
    let text = String::from_utf8_lossy(bytes);
    let stripped = SVG_COMMENT_RE
      .as_ref()
      .map(|re| re.replace_all(&text, "").into_owned())
      .unwrap_or_else(|| text.to_string());
    let normalized = WHITESPACE_RE
      .as_ref()
      .map(|re| re.replace_all(&stripped, " ").trim().to_string())
      .unwrap_or(stripped);
    return VisualFingerprint {
      content_hash: hash_bytes(normalized.as_bytes()),
      d_hash: None,
      is_low_variance: false,
      mean_rgb: None,
      pixel_stats: None,
    };
  }
  let content_hash = hash_bytes(bytes);
  let is_png = content_type == Some("image/png")
    || (bytes.first() == Some(&0x89) && bytes.get(1) == Some(&0x50));
  let is_jpeg = content_type == Some("image/jpeg")
    || (bytes.first() == Some(&0xff) && bytes.get(1) == Some(&0xd8));
  let is_gif =
    content_type == Some("image/gif") || (bytes.get(0..3) == Some(&[0x47, 0x49, 0x46][..]));
  let is_bmp = content_type == Some("image/bmp") || (bytes.get(0..2) == Some(b"BM".as_slice()));
  let decoded = if is_png || is_jpeg || is_gif || is_bmp {
    decode_raster_summary(bytes)
  } else {
    None
  };
  match decoded {
    Some(decoded) => VisualFingerprint {
      content_hash,
      d_hash: Some(decoded.d_hash),
      is_low_variance: decoded.is_low_variance,
      mean_rgb: Some(decoded.mean_rgb),
      pixel_stats: Some(decoded.pixel_stats),
    },
    None => VisualFingerprint {
      content_hash,
      d_hash: None,
      is_low_variance: false,
      mean_rgb: None,
      pixel_stats: None,
    },
  }
}

// ---------------------------------------------------------------------------
// Visual deduplication
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct DedupeItem {
  pub url: String,
  pub alt: Option<String>,
  pub width: Option<u32>,
  pub height: Option<u32>,
  pub byte_length: Option<u64>,
  pub fingerprint: Option<VisualFingerprint>,
}

fn hamming_distance(a: u64, b: u64) -> u32 {
  (a ^ b).count_ones()
}

fn rgb_distance(a: [u8; 3], b: [u8; 3]) -> f64 {
  let [ar, ag, ab] = a;
  let [br, bg, bb] = b;
  let dr = f64::from(i32::from(ar).saturating_sub(i32::from(br)));
  let dg = f64::from(i32::from(ag).saturating_sub(i32::from(bg)));
  let db = f64::from(i32::from(ab).saturating_sub(i32::from(bb)));
  (dr * dr + dg * dg + db * db).sqrt()
}

fn aspect_ratios_compatible(
  a: (Option<u32>, Option<u32>),
  b: (Option<u32>, Option<u32>),
  max_ratio_delta: f64,
) -> bool {
  let (Some(aw), Some(ah), Some(bw), Some(bh)) = (a.0, a.1, b.0, b.1) else {
    return true;
  };
  if aw == 0 || ah == 0 || bw == 0 || bh == 0 {
    return true;
  }
  let ra = f64::from(aw) / f64::from(ah);
  let rb = f64::from(bw) / f64::from(bh);
  (ra / rb).max(rb / ra) <= max_ratio_delta
}

fn canonicalize_resize_url(raw_url: &str) -> Option<String> {
  let parsed = Url::parse(raw_url).ok()?;
  if parsed.scheme() != "http" && parsed.scheme() != "https" {
    return None;
  }
  let mut entries: Vec<(String, String)> = parsed
    .query_pairs()
    .filter(|(key, _)| !RESIZE_QUERY_PARAMS.contains(&key.to_ascii_lowercase().as_str()))
    .map(|(key, value)| (key.into_owned(), value.into_owned()))
    .collect();
  entries.sort_by(|a, b| a.0.cmp(&b.0));
  let kept_query = if entries.is_empty() {
    String::new()
  } else {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.extend_pairs(entries.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    serializer.finish()
  };
  Some(format!(
    "{}{}{}",
    parsed.origin().ascii_serialization(),
    parsed.path(),
    if kept_query.is_empty() {
      String::new()
    } else {
      format!("?{kept_query}")
    }
  ))
}

fn are_visually_duplicate(a: &DedupeItem, b: &DedupeItem) -> bool {
  if a.url == b.url {
    return true;
  }
  if let (Some(fa), Some(fb)) = (&a.fingerprint, &b.fingerprint) {
    if fa.content_hash == fb.content_hash {
      return true;
    }
    if let (Some(da), Some(db)) = (fa.d_hash, fb.d_hash) {
      if !aspect_ratios_compatible((a.width, a.height), (b.width, b.height), 1.18) {
        return false;
      }
      if fa.is_low_variance || fb.is_low_variance {
        if !(fa.is_low_variance && fb.is_low_variance) {
          return false;
        }
        if let (Some(ma), Some(mb)) = (fa.mean_rgb, fb.mean_rgb) {
          return rgb_distance(ma, mb) <= 15.0;
        }
        return false;
      }
      if hamming_distance(da, db) <= DHASH_MAX_HAMMING {
        if let (Some(ma), Some(mb)) = (fa.mean_rgb, fb.mean_rgb)
          && rgb_distance(ma, mb) > 65.0
        {
          return false;
        }
        return true;
      }
      return false;
    }
  }
  let can_a = canonicalize_resize_url(&a.url);
  let can_b = canonicalize_resize_url(&b.url);
  if let (Some(can_a), Some(can_b)) = (can_a, can_b)
    && can_a == can_b
    && a.url != b.url
    && aspect_ratios_compatible((a.width, a.height), (b.width, b.height), 1.15)
  {
    return true;
  }
  false
}

fn resolution_score(item: &DedupeItem) -> u64 {
  match (item.width, item.height) {
    (Some(width), Some(height)) => u64::from(width).saturating_mul(u64::from(height)),
    _ => 0,
  }
}

struct Cluster {
  members: Vec<(DedupeItem, usize)>,
}

pub(crate) fn dedupe_visual_images(items: Vec<DedupeItem>) -> Vec<DedupeItem> {
  if items.len() <= 1 {
    return items;
  }
  let mut clusters: Vec<Cluster> = Vec::new();
  let mut by_url: HashMap<String, usize> = HashMap::new();
  let mut by_content_hash: HashMap<u64, usize> = HashMap::new();
  let mut by_canonical_url: HashMap<String, Vec<usize>> = HashMap::new();
  let mut dhash_clusters: Vec<usize> = Vec::new();

  for (index, item) in items.into_iter().enumerate() {
    let mut candidates: BTreeSet<usize> = BTreeSet::new();
    if let Some(cluster) = by_url.get(&item.url) {
      candidates.insert(*cluster);
    }
    let content_hash = item.fingerprint.as_ref().map(|fp| fp.content_hash);
    if let Some(hash) = content_hash
      && let Some(cluster) = by_content_hash.get(&hash)
    {
      candidates.insert(*cluster);
    }
    let canonical = canonicalize_resize_url(&item.url);
    if let Some(canonical) = canonical.as_ref()
      && let Some(matches) = by_canonical_url.get(canonical)
    {
      for cluster in matches {
        candidates.insert(*cluster);
      }
    }
    if item
      .fingerprint
      .as_ref()
      .is_some_and(|fp| fp.d_hash.is_some())
    {
      for cluster in &dhash_clusters {
        candidates.insert(*cluster);
      }
    }

    let mut matched_cluster: Option<usize> = None;
    for cluster_idx in &candidates {
      let Some(cluster) = clusters.get(*cluster_idx) else {
        continue;
      };
      if cluster
        .members
        .iter()
        .all(|(member, _)| are_visually_duplicate(member, &item))
      {
        matched_cluster = Some(*cluster_idx);
        break;
      }
    }

    let target_cluster = match matched_cluster {
      Some(cluster_idx) => {
        if let Some(cluster) = clusters.get_mut(cluster_idx) {
          cluster.members.push((item.clone(), index));
        }
        cluster_idx
      }
      None => {
        let cluster_idx = clusters.len();
        clusters.push(Cluster {
          members: vec![(item.clone(), index)],
        });
        cluster_idx
      }
    };
    by_url.insert(item.url.clone(), target_cluster);
    if let Some(hash) = content_hash {
      by_content_hash.insert(hash, target_cluster);
    }
    if let Some(canonical) = canonical {
      let list = by_canonical_url.entry(canonical).or_default();
      if !list.contains(&target_cluster) {
        list.push(target_cluster);
      }
    }
    if item
      .fingerprint
      .as_ref()
      .is_some_and(|fp| fp.d_hash.is_some())
      && !dhash_clusters.contains(&target_cluster)
    {
      dhash_clusters.push(target_cluster);
    }
  }

  let mut winners: Vec<(DedupeItem, usize)> = Vec::new();
  for cluster in clusters {
    let Some(first) = cluster.members.first() else {
      continue;
    };
    let cluster_order = first.1;
    let mut best_idx = 0_usize;
    for idx in 1..cluster.members.len() {
      let Some(candidate) = cluster.members.get(idx) else {
        continue;
      };
      let Some(best) = cluster.members.get(best_idx) else {
        continue;
      };
      let cand_area = resolution_score(&candidate.0);
      let best_area = resolution_score(&best.0);
      if cand_area > best_area
        || (cand_area == best_area
          && candidate.0.byte_length.unwrap_or(0) > best.0.byte_length.unwrap_or(0))
      {
        best_idx = idx;
      }
    }
    let Some(best) = cluster.members.get(best_idx) else {
      continue;
    };
    let mut winning_item = best.0.clone();
    if winning_item.alt.is_none()
      && let Some(donor) = cluster.members.iter().find(|(member, _)| {
        member
          .alt
          .as_deref()
          .is_some_and(|alt| !alt.trim().is_empty())
      })
    {
      winning_item.alt.clone_from(&donor.0.alt);
    }
    winners.push((winning_item, cluster_order));
  }
  winners.sort_by_key(|(_, order)| *order);
  winners.into_iter().map(|(item, _)| item).collect()
}

// ---------------------------------------------------------------------------
// Lightweight image classification
// ---------------------------------------------------------------------------

static WORDMARK_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)\b(wordmark|logotype|brand[-_ ]?text|text[-_ ]?logo)\b").ok());
static LOGO_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)\b(logo|brand[-_ ]?mark|brandmark|site[-_ ]?logo|company[-_ ]?logo)\b").ok()
});
static ICON_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)(?:^|[/_.-])(favicon|apple-touch-icon|icon|icons|ico|glyph|emoji|sprite|checkmark|chevron|arrow|social[-_]|badge[-_]icon)(?:$|[/_.-])").ok()
});
static PATTERN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)\b(pattern|tile|texture|noise|grid[-_ ]?bg|dots[-_ ]?bg|seamless|wallpaper|hatch|stripe[-_ ]?bg)\b").ok()
});
static ILLUSTRATION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)\b(illustration|illust|artwork|drawing|sketch|cartoon|mascot|doodle|clipart|character|vector[-_ ]?art)\b").ok()
});
static GRAPHIC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)\b(chart|graph|diagram|infographic|screenshot|mockup|wireframe|flowchart|qr[-_ ]?code|barcode|banner|badge|sticker|ribbon|map)\b").ok()
});
static PHOTO_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)\b(photo|photograph|portrait|headshot|gallery|camera|lifestyle|editorial|product|unsplash|pexels|shutterstock|getty)\b").ok()
});
static PHOTO_EXT_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)\.(jpe?g|webp|avif)$").ok());

fn get_url_path_and_filename(raw_url: &str) -> String {
  if raw_url.starts_with("data:") {
    return String::new();
  }
  match Url::parse(raw_url) {
    Ok(parsed) => {
      format!("{}{}", parsed.host_str().unwrap_or_default(), parsed.path()).to_ascii_lowercase()
    }
    Err(_) => raw_url.to_ascii_lowercase(),
  }
}

fn test_re(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
  re.as_ref().is_some_and(|re| re.is_match(text))
}

pub(crate) struct ClassifyDetails<'a> {
  pub width: Option<u32>,
  pub height: Option<u32>,
  pub content_type: Option<&'a str>,
  pub pixel_stats: Option<&'a PixelStats>,
}

pub(crate) fn classify_image(
  candidate: &ImageCandidate,
  details: &ClassifyDetails<'_>,
  branding: Option<&BrandingSignals>,
) -> &'static str {
  let width = details.width.or(candidate.html_width);
  let height = details.height.or(candidate.html_height);
  let (max_dim, min_dim, aspect) = match (width, height) {
    (Some(w), Some(h)) => (
      Some(w.max(h)),
      Some(w.min(h)),
      (h > 0).then(|| f64::from(w) / f64::from(h)),
    ),
    _ => (None, None, None),
  };
  let url_text = get_url_path_and_filename(&candidate.url);
  let context: &ContextHints = &candidate.context;
  let meta_text = [
    candidate.alt.clone().unwrap_or_default(),
    context.class_name.clone().unwrap_or_default(),
    context.id.clone().unwrap_or_default(),
    context.aria_label.clone().unwrap_or_default(),
    context.role.clone().unwrap_or_default(),
  ]
  .into_iter()
  .filter(|part| !part.is_empty())
  .collect::<Vec<_>>()
  .join(" ");
  let combined = format!("{url_text} {meta_text}");
  let content_type = details
    .content_type
    .unwrap_or_default()
    .to_ascii_lowercase();
  let is_svg = context.is_svg || content_type == "image/svg+xml";
  let is_ico = matches!(
    content_type.as_str(),
    "image/x-icon" | "image/vnd.microsoft.icon"
  ) || url_text.ends_with(".ico");

  // 1. Branding signals
  if let Some(branding) = branding {
    if branding.favicon_url.as_deref() == Some(candidate.url.as_str()) {
      return "icon";
    }
    if branding.logo_url.as_deref() == Some(candidate.url.as_str()) {
      if test_re(&WORDMARK_RE, &combined) || aspect.is_some_and(|value| value >= 2.5) {
        return "wordmark";
      }
      return "logo";
    }
  }

  // 2. Link-icon tags & ICO files
  if candidate.source == ImageSource::LinkIcon || is_ico {
    return "icon";
  }

  // 3. Explicit wordmark / logo cues
  if test_re(&WORDMARK_RE, &combined) {
    return "wordmark";
  }
  if test_re(&LOGO_RE, &combined)
    || (context.in_header_or_nav
      && context.in_link_to_home
      && max_dim.is_none_or(|value| value <= 500)
      && height.is_none_or(|value| value <= 250))
  {
    if aspect.is_some_and(|value| value >= 2.5) && height.is_none_or(|value| value <= 160) {
      return "wordmark";
    }
    return "logo";
  }

  // 4. Patterns & repeating backgrounds
  if test_re(&PATTERN_RE, &combined)
    || (candidate.source == ImageSource::Background && max_dim.is_some_and(|value| value <= 256))
  {
    return "pattern";
  }

  // 5. Icons (small dimensions or explicit icon cues)
  if test_re(&ICON_RE, &combined)
    || max_dim.is_some_and(|value| value <= 64)
    || (max_dim.is_some_and(|value| value <= 96)
      && aspect.is_some_and(|value| (0.75..=1.33).contains(&value))
      && (is_svg || matches!(content_type.as_str(), "image/png" | "image/gif")))
  {
    return "icon";
  }

  // 6. Explicit illustration / graphic / photography cues
  if test_re(&ILLUSTRATION_RE, &combined) {
    return "illustration";
  }
  if test_re(&GRAPHIC_RE, &combined) {
    return "graphic";
  }
  if test_re(&PHOTO_RE, &combined) {
    return "photography";
  }

  // 7. Format & pixel statistics cues
  if is_svg {
    if max_dim.is_some_and(|value| value <= 96) {
      return "icon";
    }
    return "graphic";
  }
  if content_type == "image/jpeg" && min_dim.is_none_or(|value| value >= 100) {
    return "photography";
  }
  if let Some(stats) = details.pixel_stats {
    if stats.unique_quantized_colors >= 256
      && stats.transparent_ratio < 0.05
      && min_dim.is_none_or(|value| value >= 120)
    {
      return "photography";
    }
    if stats.unique_quantized_colors <= 32 {
      if max_dim.is_some_and(|value| value <= 96) {
        return "icon";
      }
      return "graphic";
    }
    if stats.transparent_ratio > 0.25 {
      return "graphic";
    }
    if stats.unique_quantized_colors >= 128 && min_dim.is_none_or(|value| value >= 120) {
      return "photography";
    }
    return "illustration";
  }

  // 8. Format / extension fallback
  if (matches!(content_type.as_str(), "image/webp" | "image/avif")
    || test_re(&PHOTO_EXT_RE, &url_text))
    && min_dim.is_none_or(|value| value >= 100)
  {
    return "photography";
  }
  if candidate.source == ImageSource::VideoPoster {
    return "photography";
  }
  "other"
}

#[cfg(test)]
mod tests {
  use super::*;

  fn make_png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut image = image::RgbaImage::new(width, height);
    for (x, y, px) in image.enumerate_pixels_mut() {
      *px = image::Rgba(pixel(x, y));
    }
    let mut out = Cursor::new(Vec::new());
    image
      .write_to(&mut out, image::ImageFormat::Png)
      .expect("png encode");
    out.into_inner()
  }

  #[test]
  fn extracts_dimensions_for_all_reference_formats() {
    let png = make_png(120, 80, |_, _| [100, 150, 200, 255]);
    assert_eq!(
      extract_image_dimensions(&png, Some("image/png")),
      Some(ImageDimensions {
        width: 120,
        height: 80
      })
    );
    let jpeg = [
      0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x01, 0xe0,
      0x02, 0x80, 0x01, 0x01, 0x11, 0x00, 0xff, 0xd9,
    ];
    assert_eq!(
      extract_image_dimensions(&jpeg, Some("image/jpeg")),
      Some(ImageDimensions {
        width: 640,
        height: 480
      })
    );
    let mut gif = vec![0_u8; 14];
    gif[0..6].copy_from_slice(b"GIF89a");
    gif[6..8].copy_from_slice(&320_u16.to_le_bytes());
    gif[8..10].copy_from_slice(&240_u16.to_le_bytes());
    assert_eq!(
      extract_image_dimensions(&gif, Some("image/gif")),
      Some(ImageDimensions {
        width: 320,
        height: 240
      })
    );
    let mut vp8x = vec![0_u8; 30];
    vp8x[0..4].copy_from_slice(b"RIFF");
    vp8x[8..16].copy_from_slice(b"WEBPVP8X");
    let w_minus_1 = 1024_u32 - 1;
    let h_minus_1 = 768_u32 - 1;
    vp8x[24..27].copy_from_slice(&w_minus_1.to_le_bytes()[0..3]);
    vp8x[27..30].copy_from_slice(&h_minus_1.to_le_bytes()[0..3]);
    assert_eq!(
      extract_image_dimensions(&vp8x, Some("image/webp")),
      Some(ImageDimensions {
        width: 1024,
        height: 768
      })
    );
    let mut vp8l = vec![0_u8; 25];
    vp8l[0..4].copy_from_slice(b"RIFF");
    vp8l[8..16].copy_from_slice(b"WEBPVP8L");
    vp8l[20] = 0x2f;
    let bits: u32 = (499 & 0x3f_ff) | ((299 & 0x3f_ff) << 14);
    vp8l[21..25].copy_from_slice(&bits.to_le_bytes());
    assert_eq!(
      extract_image_dimensions(&vp8l, Some("image/webp")),
      Some(ImageDimensions {
        width: 500,
        height: 300
      })
    );
    let mut vp8 = vec![0_u8; 30];
    vp8[0..4].copy_from_slice(b"RIFF");
    vp8[8..16].copy_from_slice(b"WEBPVP8 ");
    vp8[23] = 0x9d;
    vp8[24] = 0x01;
    vp8[25] = 0x2a;
    vp8[26..28].copy_from_slice(&800_u16.to_le_bytes());
    vp8[28..30].copy_from_slice(&600_u16.to_le_bytes());
    assert_eq!(
      extract_image_dimensions(&vp8, Some("image/webp")),
      Some(ImageDimensions {
        width: 800,
        height: 600
      })
    );

    let mut bmp = vec![0_u8; 30];
    bmp[0..2].copy_from_slice(b"BM");
    bmp[14..18].copy_from_slice(&40_u32.to_le_bytes());
    bmp[18..22].copy_from_slice(&40_u32.to_le_bytes());
    bmp[22..26].copy_from_slice(&30_u32.to_le_bytes());
    assert_eq!(
      extract_image_dimensions(&bmp, Some("image/bmp")),
      Some(ImageDimensions {
        width: 40,
        height: 30
      })
    );

    let mut ico = vec![0_u8; 38];
    ico[2] = 1;
    ico[4..6].copy_from_slice(&2_u16.to_le_bytes());
    ico[6] = 16;
    ico[7] = 16;
    ico[22] = 64;
    ico[23] = 64;
    assert_eq!(
      extract_image_dimensions(&ico, Some("image/x-icon")),
      Some(ImageDimensions {
        width: 64,
        height: 64
      })
    );

    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" stroke-width=\"2\" viewBox=\"0 0 200 50\"><rect/></svg>";
    assert_eq!(
      extract_image_dimensions(svg, Some("image/svg+xml")),
      Some(ImageDimensions {
        width: 200,
        height: 50
      })
    );
    let svg2 =
      b"<svg stroke-width=\"2\" max-width=\"999\" width=\"24\" height=\"24\"><path/></svg>";
    assert_eq!(
      extract_image_dimensions(svg2, Some("image/svg+xml")),
      Some(ImageDimensions {
        width: 24,
        height: 24
      })
    );

    // Truncated range-probed AVIF with thumbnail and primary ispe boxes.
    let mut thumb_ispe = vec![0_u8; 20];
    thumb_ispe[0..4].copy_from_slice(&20_u32.to_be_bytes());
    thumb_ispe[4..8].copy_from_slice(b"ispe");
    thumb_ispe[12..16].copy_from_slice(&160_u32.to_be_bytes());
    thumb_ispe[16..20].copy_from_slice(&90_u32.to_be_bytes());
    let mut ispe = vec![0_u8; 20];
    ispe[0..4].copy_from_slice(&20_u32.to_be_bytes());
    ispe[4..8].copy_from_slice(b"ispe");
    ispe[12..16].copy_from_slice(&1920_u32.to_be_bytes());
    ispe[16..20].copy_from_slice(&1080_u32.to_be_bytes());
    let mut ipco = Vec::new();
    ipco.extend_from_slice(&48_u32.to_be_bytes());
    ipco.extend_from_slice(b"ipco");
    ipco.extend_from_slice(&thumb_ispe);
    ipco.extend_from_slice(&ispe);
    let mut iprp = Vec::new();
    iprp.extend_from_slice(&56_u32.to_be_bytes());
    iprp.extend_from_slice(b"iprp");
    iprp.extend_from_slice(&ipco);
    let mut meta = Vec::new();
    meta.extend_from_slice(&[0, 1, 0, 0]);
    meta.extend_from_slice(b"meta");
    meta.extend_from_slice(&[0, 0, 0, 0]);
    meta.extend_from_slice(&iprp);
    let mut ftyp = Vec::new();
    ftyp.extend_from_slice(&16_u32.to_be_bytes());
    ftyp.extend_from_slice(b"ftypavif");
    ftyp.extend_from_slice(&[0, 0, 0, 0]);
    let mut avif = ftyp;
    avif.extend_from_slice(&meta);
    assert_eq!(
      extract_image_dimensions(&avif, Some("image/avif")),
      Some(ImageDimensions {
        width: 1920,
        height: 1080
      })
    );

    let mut tiff = vec![0_u8; 34];
    tiff[0..2].copy_from_slice(b"II");
    tiff[2..4].copy_from_slice(&42_u16.to_le_bytes());
    tiff[4..8].copy_from_slice(&8_u32.to_le_bytes());
    tiff[8..10].copy_from_slice(&2_u16.to_le_bytes());
    tiff[10..12].copy_from_slice(&256_u16.to_le_bytes());
    tiff[12..14].copy_from_slice(&4_u16.to_le_bytes());
    tiff[14..18].copy_from_slice(&1_u32.to_le_bytes());
    tiff[18..22].copy_from_slice(&128_u32.to_le_bytes());
    tiff[22..24].copy_from_slice(&257_u16.to_le_bytes());
    tiff[24..26].copy_from_slice(&4_u16.to_le_bytes());
    tiff[26..30].copy_from_slice(&1_u32.to_le_bytes());
    tiff[30..34].copy_from_slice(&96_u32.to_le_bytes());
    assert_eq!(
      extract_image_dimensions(&tiff, Some("image/tiff")),
      Some(ImageDimensions {
        width: 128,
        height: 96
      })
    );
  }

  fn gradient(x: f64, y: f64) -> [u8; 4] {
    [
      (30.0 + 200.0 * x).round() as u8,
      (40.0 + 180.0 * y).round() as u8,
      (220.0 - 150.0 * x * y).round() as u8,
      255,
    ]
  }

  #[test]
  fn dedupes_resized_copies_and_keeps_highest_resolution_with_alt_donor() {
    let small = make_png(36, 32, |x, y| {
      gradient(f64::from(x) / 36.0, f64::from(y) / 32.0)
    });
    let large = make_png(144, 128, |x, y| {
      gradient(f64::from(x) / 144.0, f64::from(y) / 128.0)
    });
    let other = make_png(100, 100, |x, y| {
      let dark = (x / 25 + y / 25) % 2 == 0;
      if dark {
        [20, 30, 40, 255]
      } else {
        [230, 240, 250, 255]
      }
    });
    let fp_small = compute_visual_fingerprint(&small, Some("image/png"));
    let fp_large = compute_visual_fingerprint(&large, Some("image/png"));
    let fp_other = compute_visual_fingerprint(&other, Some("image/png"));
    let ds = fp_small.d_hash.expect("dhash");
    let dl = fp_large.d_hash.expect("dhash");
    let dother = fp_other.d_hash.expect("dhash");
    assert!(hamming_distance(ds, dl) <= 4);
    assert!(hamming_distance(dl, dother) > 10);
    let kept = dedupe_visual_images(vec![
      DedupeItem {
        url: "https://cdn.example.com/thumb.png".into(),
        alt: Some("Scenic view".into()),
        width: Some(36),
        height: Some(32),
        byte_length: Some(small.len() as u64),
        fingerprint: Some(fp_small),
      },
      DedupeItem {
        url: "https://cdn.example.com/other.png".into(),
        alt: Some("Checkerboard".into()),
        width: Some(100),
        height: Some(100),
        byte_length: Some(other.len() as u64),
        fingerprint: Some(fp_other),
      },
      DedupeItem {
        url: "https://cdn.example.com/hero.png".into(),
        alt: None,
        width: Some(144),
        height: Some(128),
        byte_length: Some(large.len() as u64),
        fingerprint: Some(fp_large),
      },
    ]);
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].url, "https://cdn.example.com/hero.png");
    assert_eq!(kept[0].alt.as_deref(), Some("Scenic view"));
    assert_eq!(kept[0].width, Some(144));
    assert_eq!(kept[1].url, "https://cdn.example.com/other.png");
  }

  #[test]
  fn does_not_collapse_solid_swatches_or_colorways() {
    let red = make_png(64, 64, |_, _| [220, 20, 20, 255]);
    let blue = make_png(64, 64, |_, _| [20, 20, 220, 255]);
    let kept = dedupe_visual_images(vec![
      DedupeItem {
        url: "https://shop.example.com/red.png".into(),
        alt: None,
        width: Some(64),
        height: Some(64),
        byte_length: None,
        fingerprint: Some(compute_visual_fingerprint(&red, Some("image/png"))),
      },
      DedupeItem {
        url: "https://shop.example.com/blue.png".into(),
        alt: None,
        width: Some(64),
        height: Some(64),
        byte_length: None,
        fingerprint: Some(compute_visual_fingerprint(&blue, Some("image/png"))),
      },
    ]);
    assert_eq!(kept.len(), 2);

    let tiny_red = make_png(4, 4, |_, _| [220, 20, 20, 255]);
    let tiny_blue = make_png(4, 4, |_, _| [20, 20, 220, 255]);
    let fp_red = compute_visual_fingerprint(&tiny_red, Some("image/png"));
    let fp_blue = compute_visual_fingerprint(&tiny_blue, Some("image/png"));
    assert!(fp_red.is_low_variance);
    assert!(fp_blue.is_low_variance);
    let kept = dedupe_visual_images(vec![
      DedupeItem {
        url: "https://shop.example.com/r4.png".into(),
        alt: None,
        width: Some(4),
        height: Some(4),
        byte_length: None,
        fingerprint: Some(fp_red),
      },
      DedupeItem {
        url: "https://shop.example.com/b4.png".into(),
        alt: None,
        width: Some(4),
        height: Some(4),
        byte_length: None,
        fingerprint: Some(fp_blue),
      },
    ]);
    assert_eq!(kept.len(), 2);
  }

  #[test]
  fn canonicalizes_resize_params_for_webp_fallback() {
    let kept = dedupe_visual_images(vec![
      DedupeItem {
        url: "https://cdn.example.com/photo.webp?w=300&q=75".into(),
        alt: None,
        width: Some(300),
        height: Some(200),
        byte_length: None,
        fingerprint: None,
      },
      DedupeItem {
        url: "https://cdn.example.com/photo.webp?w=1200&q=90".into(),
        alt: None,
        width: Some(1200),
        height: Some(800),
        byte_length: None,
        fingerprint: None,
      },
      DedupeItem {
        url: "https://cdn.example.com/photo.webp?id=2&w=1200".into(),
        alt: None,
        width: Some(1200),
        height: Some(800),
        byte_length: None,
        fingerprint: None,
      },
    ]);
    assert_eq!(
      kept
        .iter()
        .map(|item| item.url.as_str())
        .collect::<Vec<_>>(),
      vec![
        "https://cdn.example.com/photo.webp?w=1200&q=90",
        "https://cdn.example.com/photo.webp?id=2&w=1200"
      ]
    );
  }

  fn candidate(url: &str, alt: Option<&str>, source: ImageSource) -> ImageCandidate {
    ImageCandidate {
      url: url.into(),
      alt: alt.map(str::to_string),
      html_width: None,
      html_height: None,
      source,
      context: ContextHints::default(),
    }
  }

  #[test]
  fn classifies_reference_examples() {
    let mut logo = candidate(
      "https://example.com/assets/acme-logo.svg",
      Some("Acme Logo"),
      ImageSource::Img,
    );
    logo.context.in_header_or_nav = true;
    logo.context.in_link_to_home = true;
    logo.context.is_svg = true;
    assert_eq!(
      classify_image(
        &logo,
        &ClassifyDetails {
          width: Some(120),
          height: Some(120),
          content_type: Some("image/svg+xml"),
          pixel_stats: None,
        },
        None
      ),
      "logo"
    );
    assert_eq!(
      classify_image(
        &logo,
        &ClassifyDetails {
          width: Some(300),
          height: Some(48),
          content_type: Some("image/svg+xml"),
          pixel_stats: None,
        },
        None
      ),
      "wordmark"
    );
    let icon = candidate(
      "https://example.com/favicon.ico",
      None,
      ImageSource::LinkIcon,
    );
    assert_eq!(
      classify_image(
        &icon,
        &ClassifyDetails {
          width: Some(32),
          height: Some(32),
          content_type: Some("image/x-icon"),
          pixel_stats: None,
        },
        None
      ),
      "icon"
    );
    let bg = candidate(
      "https://example.com/bg/dot-pattern.png",
      None,
      ImageSource::Background,
    );
    assert_eq!(
      classify_image(
        &bg,
        &ClassifyDetails {
          width: Some(64),
          height: Some(64),
          content_type: Some("image/png"),
          pixel_stats: None,
        },
        None
      ),
      "pattern"
    );
    let mut illustration = candidate(
      "https://example.com/hero-illustration.svg",
      Some("Product illustration"),
      ImageSource::Img,
    );
    illustration.context.is_svg = true;
    assert_eq!(
      classify_image(
        &illustration,
        &ClassifyDetails {
          width: Some(600),
          height: Some(400),
          content_type: Some("image/svg+xml"),
          pixel_stats: None,
        },
        None
      ),
      "illustration"
    );
    let diagram = candidate(
      "https://example.com/docs/architecture-diagram.png",
      Some("System diagram"),
      ImageSource::Img,
    );
    assert_eq!(
      classify_image(
        &diagram,
        &ClassifyDetails {
          width: Some(1000),
          height: Some(600),
          content_type: Some("image/png"),
          pixel_stats: None,
        },
        None
      ),
      "graphic"
    );
    let photo = candidate(
      "https://example.com/media/12345.jpg",
      Some("Mountain sunrise"),
      ImageSource::Img,
    );
    assert_eq!(
      classify_image(
        &photo,
        &ClassifyDetails {
          width: Some(1200),
          height: Some(800),
          content_type: Some("image/jpeg"),
          pixel_stats: None,
        },
        None
      ),
      "photography"
    );
    let banner = candidate(
      "https://example.com/media/hero-banner.png",
      Some("Summer sale banner"),
      ImageSource::Img,
    );
    assert_eq!(
      classify_image(
        &banner,
        &ClassifyDetails {
          width: Some(1200),
          height: Some(300),
          content_type: Some("image/png"),
          pixel_stats: None,
        },
        None
      ),
      "graphic"
    );
    let mark = candidate("https://example.com/mark.png", None, ImageSource::Img);
    assert_eq!(
      classify_image(
        &mark,
        &ClassifyDetails {
          width: Some(200),
          height: Some(200),
          content_type: Some("image/png"),
          pixel_stats: None,
        },
        Some(&BrandingSignals {
          logo_url: Some("https://example.com/mark.png".into()),
          favicon_url: None,
        })
      ),
      "logo"
    );
    let fav = candidate("https://example.com/fav.png", None, ImageSource::Img);
    assert_eq!(
      classify_image(
        &fav,
        &ClassifyDetails {
          width: Some(128),
          height: Some(128),
          content_type: Some("image/png"),
          pixel_stats: None,
        },
        Some(&BrandingSignals {
          logo_url: None,
          favicon_url: Some("https://example.com/fav.png".into()),
        })
      ),
      "icon"
    );
  }
}
