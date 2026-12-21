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

#[cfg(test)]
mod tests {
  use super::*;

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
