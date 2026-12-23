//! Document and image format detection, ported from `lib/document-formats.ts`
//! and `lib/image-formats.ts`.

/// Document content types to file extensions, from
/// `DOCUMENT_CONTENT_TYPE_TO_EXTENSION`. PDF is intentionally absent — it has
/// its own engine.
const DOCUMENT_CONTENT_TYPE_TO_EXTENSION: &[(&str, &str)] = &[
  (
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ".docx",
  ),
  ("application/vnd.ms-word.document.macroenabled.12", ".docm"),
  ("application/msword", ".doc"),
  (
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ".xlsx",
  ),
  ("application/vnd.ms-excel", ".xls"),
  ("application/vnd.ms-excel.sheet.macroenabled.12", ".xlsm"),
  (
    "application/vnd.ms-excel.sheet.binary.macroenabled.12",
    ".xlsb",
  ),
  (
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ".pptx",
  ),
  ("application/vnd.ms-powerpoint", ".ppt"),
  (
    "application/vnd.ms-powerpoint.presentation.macroenabled.12",
    ".pptm",
  ),
  ("application/vnd.oasis.opendocument.text", ".odt"),
  ("application/vnd.oasis.opendocument.spreadsheet", ".ods"),
  ("application/vnd.oasis.opendocument.presentation", ".odp"),
  ("application/rtf", ".rtf"),
  ("text/rtf", ".rtf"),
  ("application/epub+zip", ".epub"),
  ("text/csv", ".csv"),
];

/// All document extensions, longest first so `.docx` wins over `.doc`.
const DOCUMENT_EXTENSIONS: &[&str] = &[
  ".docx", ".docm", ".xlsx", ".xlsm", ".xlsb", ".pptx", ".pptm", ".ppt", ".doc", ".xls", ".odt",
  ".ods", ".odp", ".rtf", ".epub", ".csv",
];

/// `documentExtensionFromContentType`.
pub fn document_extension_from_content_type(content_type: Option<&str>) -> Option<&'static str> {
  let content_type = content_type?;
  let media_type = content_type
    .split(';')
    .next()
    .unwrap_or_default()
    .trim()
    .to_ascii_lowercase();
  DOCUMENT_CONTENT_TYPE_TO_EXTENSION
    .iter()
    .find(|(known, _)| *known == media_type)
    .map(|(_, extension)| *extension)
}

/// `documentExtensionFromUrlPath`: matches at the end of the path or mid-path
/// (e.g. `file.xlsx/hash`).
pub fn document_extension_from_url_path(lower_path: &str) -> Option<&'static str> {
  DOCUMENT_EXTENSIONS.iter().copied().find(|extension| {
    lower_path.ends_with(extension) || lower_path.contains(&format!("{extension}/"))
  })
}

/// `documentContentTypeFromExtension`: the first content type that maps to
/// the extension (`.rtf` resolves to `application/rtf`, which comes first).
pub fn document_content_type_from_extension(extension: &str) -> Option<&'static str> {
  let lower = extension.to_ascii_lowercase();
  DOCUMENT_CONTENT_TYPE_TO_EXTENSION
    .iter()
    .find(|(_, mapped)| *mapped == lower.as_str())
    .map(|(content_type, _)| *content_type)
}

/// Image content types to canonical extensions, from
/// `IMAGE_CONTENT_TYPE_TO_EXTENSION`.
const IMAGE_CONTENT_TYPE_TO_EXTENSION: &[(&str, &str)] = &[
  ("image/png", ".png"),
  ("image/jpeg", ".jpg"),
  ("image/jpg", ".jpg"),
  ("image/pjpeg", ".jpg"),
  ("image/tiff", ".tif"),
  ("image/x-tiff", ".tif"),
  ("image/gif", ".gif"),
  ("image/bmp", ".bmp"),
  ("image/x-ms-bmp", ".bmp"),
  ("image/jp2", ".jp2"),
  ("image/jpx", ".jp2"),
  ("image/j2k", ".jp2"),
  ("image/j2c", ".jp2"),
  ("image/x-j2c", ".jp2"),
  ("image/webp", ".webp"),
  ("image/avif", ".avif"),
];

/// Extension aliases, from `IMAGE_EXTENSION_ALIASES`.
const IMAGE_EXTENSION_ALIASES: &[(&str, &str)] = &[
  (".jpeg", ".jpg"),
  (".tiff", ".tif"),
  (".jpx", ".jp2"),
  (".jpf", ".jp2"),
  (".j2k", ".jp2"),
  (".j2c", ".jp2"),
];

/// All image extensions, from `IMAGE_EXTENSIONS`.
const IMAGE_EXTENSIONS: &[&str] = &[
  ".png", ".jpg", ".jpeg", ".tif", ".tiff", ".gif", ".bmp", ".jp2", ".jpx", ".jpf", ".j2k", ".j2c",
  ".webp", ".avif",
];

/// `imageExtensionFromContentType`.
pub fn image_extension_from_content_type(content_type: Option<&str>) -> Option<&'static str> {
  let content_type = content_type?;
  let media_type = content_type
    .split(';')
    .next()
    .unwrap_or_default()
    .trim()
    .to_ascii_lowercase();
  IMAGE_CONTENT_TYPE_TO_EXTENSION
    .iter()
    .find(|(known, _)| *known == media_type)
    .map(|(_, extension)| *extension)
}

/// `imageContentTypeFromExtension`.
pub fn image_content_type_from_extension(extension: &str) -> Option<&'static str> {
  let lower = extension.to_ascii_lowercase();
  let canonical = IMAGE_EXTENSION_ALIASES
    .iter()
    .find(|(alias, _)| *alias == lower)
    .map(|(_, canonical)| *canonical)
    .unwrap_or(lower.as_str());
  IMAGE_CONTENT_TYPE_TO_EXTENSION
    .iter()
    .find(|(_, mapped)| *mapped == canonical)
    .map(|(content_type, _)| *content_type)
}

/// `imageExtensionFromUrlPath`: end-of-path only; image URLs do not carry the
/// mid-path `file.xlsx/hash` shape.
pub fn image_extension_from_url_path(lower_path: &str) -> Option<&'static str> {
  let lower_path = lower_path.to_ascii_lowercase();
  IMAGE_EXTENSIONS
    .iter()
    .copied()
    .find(|extension| lower_path.ends_with(extension))
}

/// File signatures take precedence over server-provided MIME types and names.
pub fn sniff_image_content_type(data: &[u8]) -> Option<&'static str> {
  if data.starts_with(b"\x89PNG\r\n\x1a\n") {
    Some("image/png")
  } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
    Some("image/jpeg")
  } else if data.starts_with(b"II\x2a\x00") || data.starts_with(b"MM\x00\x2a") {
    Some("image/tiff")
  } else if data.starts_with(b"GIF8") {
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

/// Inspect only the first 16 Base64 code units, enough for the longest
/// supported 12-byte signature. Match Node's handling of incomplete groups,
/// ignored nonalphabet characters, and the URL-safe alphabet.
pub fn sniff_image_content_type_from_base64(encoded: &str) -> Option<&'static str> {
  let mut bytes = [0; 12];
  let mut length = 0usize;
  let mut bits = 0u32;
  let mut carry = 0u16;
  for unit in encoded.encode_utf16().take(16) {
    // Buffer.from uses the low byte of each UTF-16 code unit.
    let byte = unit as u8;
    let sextet = match byte {
      b'A'..=b'Z' => byte.saturating_sub(b'A'),
      b'a'..=b'z' => byte.saturating_sub(b'a').saturating_add(26),
      b'0'..=b'9' => byte.saturating_sub(b'0').saturating_add(52),
      b'+' | b'-' => 62,
      b'/' | b'_' => 63,
      b'=' => break,
      _ => continue,
    };
    carry = (carry << 6) | u16::from(sextet);
    bits = bits.saturating_add(6);
    if bits >= 8 {
      bits = bits.saturating_sub(8);
      *bytes.get_mut(length)? = (carry >> bits) as u8;
      length = length.saturating_add(1);
      carry &= (1u32 << bits).saturating_sub(1) as u16;
    }
  }
  sniff_image_content_type(bytes.get(..length)?)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn image_base64_prefix_matches_node_buffer_examples() {
    for (encoded, expected) in [
      ("iVBORw0KGgo=", Some("image/png")),
      ("iVBORw0KGg", None),
      ("iVBORw0KGgo====trailing", Some("image/png")),
      ("\n/9j_P!", Some("image/jpeg")),
      ("/9j\u{015f}P", Some("image/jpeg")),
      ("/9j\u{013d}P", None),
      ("R0lGOD", Some("image/gif")),
      ("UklGRgAAAABXRUJQ", Some("image/webp")),
      (" UklGRgAAAABXRUJQ", None),
      ("AAAAFGZ0eXBhdmlm", Some("image/avif")),
      ("AAAADGpQICANCocK", Some("image/jp2")),
      ("PGh0bWw+", None),
      ("", None),
    ] {
      assert_eq!(
        sniff_image_content_type_from_base64(encoded),
        expected,
        "{encoded:?}"
      );
    }
  }

  #[test]
  fn document_content_types() {
    assert_eq!(
      document_extension_from_content_type(Some("application/msword; charset=utf-8")),
      Some(".doc")
    );
    assert_eq!(
      document_extension_from_content_type(Some("application/pdf")),
      None
    );
    assert_eq!(document_extension_from_content_type(None), None);
  }

  #[test]
  fn document_paths() {
    assert_eq!(
      document_extension_from_url_path("/files/report.docx"),
      Some(".docx")
    );
    assert_eq!(
      document_extension_from_url_path("/files/report.doc"),
      Some(".doc")
    );
    assert_eq!(
      document_extension_from_url_path("/file.xlsx/hash"),
      Some(".xlsx")
    );
    assert_eq!(document_extension_from_url_path("/files/report.pdf"), None);
  }

  #[test]
  fn image_aliases() {
    for (mime, ext) in IMAGE_CONTENT_TYPE_TO_EXTENSION {
      assert_eq!(
        image_extension_from_content_type(Some(&format!(" {} ; quality=1", mime.to_uppercase()))),
        Some(*ext)
      );
      assert_eq!(
        image_extension_from_url_path(&format!("/File{}", ext.to_uppercase())),
        Some(*ext)
      );
    }
    for (alias, actual) in IMAGE_EXTENSION_ALIASES {
      assert_eq!(
        image_content_type_from_extension(alias),
        image_content_type_from_extension(actual)
      );
      assert_eq!(
        image_extension_from_url_path(&alias.to_uppercase()),
        Some(*alias)
      );
    }
    assert_eq!(image_extension_from_url_path("logo.png/path"), None);
    assert_eq!(image_extension_from_url_path("logo.pjpeg"), None);
    assert_eq!(
      image_extension_from_content_type(Some("image/jpeg")),
      Some(".jpg")
    );
    assert_eq!(
      image_content_type_from_extension(".jpeg"),
      Some("image/jpeg")
    );
    assert_eq!(image_content_type_from_extension(".jpf"), Some("image/jp2"));
  }

  #[test]
  fn document_content_type_from_extension_maps_back() {
    assert_eq!(
      document_content_type_from_extension(".docx"),
      Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
    );
    // `application/rtf` comes first in the original's map.
    assert_eq!(
      document_content_type_from_extension(".rtf"),
      Some("application/rtf")
    );
    assert_eq!(document_content_type_from_extension(".XYZ"), None);
  }
}
