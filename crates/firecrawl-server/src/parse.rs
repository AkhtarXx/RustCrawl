//! The `/v2/parse` endpoint family, ported from
//! `apps/api/src/controllers/v2/parse.ts` (`parseController`,
//! `parseMultipartPayloadMiddleware`, `detectUploadedFileKind`,
//! `getSupportedParseFileTypes`, `getSyntheticFilename`,
//! `getParseForceEngine`, `getUnsupportedParseOptionError`),
//! `apps/api/src/controllers/v2/parse-formats.ts` +
//! `apps/api/src/lib/parse-formats.ts` (+ the tables of
//! `lib/document-formats.ts` and `lib/image-formats.ts`),
//! `apps/api/src/controllers/v2/parse-upload.ts` (the `local` storage
//! driver from `service/defaults.ts`'s `memoryUploads`, the `uploadRef`
//! HMAC scheme, the unparsed-upload Redis quota), `apps/api/src/lib/parseApi.ts`
//! (`parseApi`), and the parse-payload middleware of
//! `apps/api/src/routes/v2.ts` (`parseUploadMiddleware`,
//! `parsePayloadMiddleware`, the 50 MB multer cap).
//!
//! Raster image OCR is gated by the deployment's IMAGE_OCR_ENABLED setting.
//! Staged uploads use the in-memory `local` driver by default. Hosted storage
//! is replaceable: `PARSE_UPLOAD_STORAGE_DRIVER=s3` selects the built-in
//! S3-compatible driver (AWS S3, Cloudflare R2, MinIO) configured through
//! `PARSE_UPLOAD_S3_*`, and an embedding host can register another driver with
//! [`install_parse_upload_driver`]. The upstream cloud-only GCS driver is not
//! included.
//!
//! Billing, agent interop, cost tracking, spans and the team concurrency
//! semaphore of the original parse flow are hosted-service concerns;
//! self-host runs the unmetered defaults (`unmeteredBilling`,
//! `noLimits`), so the port proceeds straight to the scrape pipeline with
//! `internal.is_parse = true` and `internal.uploaded_file` set.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::multipart::{Multipart, MultipartError};
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use firecrawl_scrape::internal::{InternalOptions, UploadedFile, UploadedFileKind};
use firecrawl_scrape::meta::Engine;
use firecrawl_types::document::True;
use firecrawl_types::options::{Format, ScrapeOptions};
use firecrawl_types::{Config, Document};
use futures::StreamExt as _;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::country::{ClientIp, check_country};
use crate::middleware::{ApiError, AppJson, constant_time_eq, error_contact, main_redis};
use crate::request_context::{RequestContext, scope};
use crate::responses::{
  ParseFormat, ParseFormatsData, ParseFormatsResponse, ParseUploadStoredResponse,
  ParseUploadUrlData, ParseUploadUrlResponse, ScrapeResponse,
};
use crate::service::http::{finalize_response, open_request};
use crate::service::modules::{
  BillingOperation, ChargeEvent, DirectUploadInput, DirectUploadResult, PrepareUploadInput,
  PrepareUploadResult, StoredUploadRef as ModuleStoredUploadRef, UploadDriver,
  UploadTarget as ModuleUploadTarget, UploadsModule,
};
use crate::service::request::{RequestKind, TranslatedRequest, translate_request};
use crate::service::service::Service;
use crate::state::AppState;

/// `PARSE_UPLOAD_MAX_BYTES` from `controllers/v2/parse-upload.ts`.
pub const PARSE_UPLOAD_MAX_BYTES: u64 = 50 * 1024 * 1024;
/// `PARSE_UPLOAD_TTL_MS`: staged uploads expire after ten minutes.
const PARSE_UPLOAD_TTL_MS: i64 = 10 * 60 * 1000;
/// `PARSE_UPLOAD_UNPARSED_LIMIT`: outstanding un-parsed uploads per team.
const PARSE_UPLOAD_UNPARSED_LIMIT: i64 = 10;
/// `PARSE_UPLOAD_UNPARSED_WINDOW_MS`: the quota's rolling window (24h).
const PARSE_UPLOAD_UNPARSED_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// `PARSE_UPLOAD_UNPARSED_TTL_SECONDS`: the Redis key's expiry (25h).
const PARSE_UPLOAD_UNPARSED_TTL_SECONDS: i64 = 25 * 60 * 60;

/// Default for compatibility with self-host installations without image OCR.
#[cfg(test)]
const IMAGE_OCR_ENABLED: bool = false;

/// `PDF_EXTENSIONS` / `PDF_CONTENT_TYPES` from `lib/parse-formats.ts`.
const PDF_EXTENSIONS: [&str; 1] = [".pdf"];
const PDF_CONTENT_TYPES: [&str; 1] = ["application/pdf"];
/// `HTML_EXTENSIONS` / `HTML_CONTENT_TYPES` from `lib/parse-formats.ts`.
const HTML_EXTENSIONS: [&str; 3] = [".html", ".htm", ".xhtml"];
const HTML_CONTENT_TYPES: [&str; 2] = ["text/html", "application/xhtml+xml"];

/// `DOCUMENT_CONTENT_TYPE_TO_EXTENSION` from `lib/document-formats.ts`.
/// PDF is intentionally absent — it has its own engine.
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

/// `IMAGE_CONTENT_TYPE_TO_EXTENSION` from `lib/image-formats.ts`.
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

/// `IMAGE_EXTENSION_ALIASES` from `lib/image-formats.ts`.
const IMAGE_EXTENSION_ALIASES: &[(&str, &str)] = &[
  (".jpeg", ".jpg"),
  (".tiff", ".tif"),
  (".jpx", ".jp2"),
  (".jpf", ".jp2"),
  (".j2k", ".jp2"),
  (".j2c", ".jp2"),
];

// ---------------------------------------------------------------------------
// Small helpers shared with the original's controllers.
// ---------------------------------------------------------------------------

/// `new Date(ms).toISOString()` for millisecond timestamps.
fn iso_ms(ms: i64) -> String {
  chrono::DateTime::from_timestamp(
    ms.div_euclid(1000),
    u32::try_from(ms.rem_euclid(1000))
      .unwrap_or(0)
      .saturating_mul(1_000_000),
  )
  .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
  .unwrap_or_default()
}

fn now_ms() -> i64 {
  chrono::Utc::now().timestamp_millis()
}

/// `path.extname` (POSIX): the extension of the final path segment with the
/// leading dot, empty when there is none.
fn extname(filename: &str) -> &str {
  let base_start = filename
    .rfind('/')
    .map(|index| index.saturating_add(1))
    .unwrap_or(0);
  let base = filename.get(base_start..).unwrap_or_default();
  match base.rfind('.') {
    Some(0) | None => "",
    Some(dot_index) => base.get(dot_index..).unwrap_or_default(),
  }
}

/// `encodeURIComponent`: percent-encode every byte except the unreserved
/// set and `!`, `*`, `'`, `(`, `)`.
fn encode_uri_component(value: &str) -> String {
  let mut encoded = String::new();
  for byte in value.as_bytes() {
    if byte.is_ascii_alphanumeric()
      || matches!(
        byte,
        b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
      )
    {
      encoded.push(*byte as char);
    } else {
      encoded.push_str(&format!("%{byte:02X}"));
    }
  }
  encoded
}

/// `mediaType` extraction: the content type before any `;` parameters.
fn media_type(content_type: &str) -> &str {
  content_type.split(';').next().unwrap_or_default().trim()
}

/// `documentExtensionFromContentType` over the local table.
fn document_extension_for_content_type(content_type: &str) -> Option<&'static str> {
  let media = media_type(content_type).to_ascii_lowercase();
  DOCUMENT_CONTENT_TYPE_TO_EXTENSION
    .iter()
    .find(|(known, _)| *known == media)
    .map(|(_, extension)| *extension)
}

/// `imageExtensionFromContentType` over the local table.
fn image_extension_for_content_type(content_type: &str) -> Option<&'static str> {
  let media = media_type(content_type).to_ascii_lowercase();
  IMAGE_CONTENT_TYPE_TO_EXTENSION
    .iter()
    .find(|(known, _)| *known == media)
    .map(|(_, extension)| *extension)
}

// ---------------------------------------------------------------------------
// detectUploadedFileKind / getSupportedParseFileTypes / listParseFormats.
// ---------------------------------------------------------------------------

/// `detectUploadedFileKind` from `controllers/v2/parse.ts`: how a parse
/// upload classifies, in the original's pdf → document → image → html
/// precedence. `None` is the unsupported-file answer.
pub fn detect_uploaded_file_kind(
  filename: &str,
  content_type: Option<&str>,
  image_ocr_enabled: bool,
) -> Option<UploadedFileKind> {
  let filename = filename.to_ascii_lowercase();
  let extension = extname(&filename);
  let normalized_type = content_type.unwrap_or_default().to_ascii_lowercase();

  let is_pdf = PDF_EXTENSIONS.contains(&extension)
    || PDF_CONTENT_TYPES
      .iter()
      .any(|known| normalized_type == *known || normalized_type.starts_with(&format!("{known};")));

  if is_pdf {
    return Some(UploadedFileKind::Pdf);
  }

  let is_document = DOCUMENT_CONTENT_TYPE_TO_EXTENSION
    .iter()
    .any(|(_, mapped)| *mapped == extension)
    || document_extension_for_content_type(&normalized_type).is_some();

  if is_document {
    return Some(UploadedFileKind::Document);
  }

  // Image uploads are OCR'd through FirePDF where the deployment has image
  // OCR on (lib/image-ocr-gate.ts); otherwise they stay unsupported.
  let is_image = image_ocr_enabled
    && (IMAGE_EXTENSION_ALIASES
      .iter()
      .any(|(alias, _)| *alias == extension)
      || IMAGE_CONTENT_TYPE_TO_EXTENSION
        .iter()
        .any(|(_, mapped)| *mapped == extension)
      || image_extension_for_content_type(&normalized_type).is_some());

  if is_image {
    return Some(UploadedFileKind::Image);
  }

  let is_html = HTML_EXTENSIONS.contains(&extension)
    || HTML_CONTENT_TYPES
      .iter()
      .any(|known| normalized_type.contains(known));

  if is_html {
    return Some(UploadedFileKind::Html);
  }

  None
}

/// `groupByExtension` from `lib/parse-formats.ts`: one entry per extension,
/// first-occurrence order, mime types in table order, aliases appended to
/// the canonical extension's entry.
fn group_by_extension(
  kind: &'static str,
  available: bool,
  table: &[(&str, &str)],
  aliases: &[(&str, &str)],
) -> Vec<ParseFormat> {
  let mut formats: Vec<ParseFormat> = Vec::new();
  for (mime_type, extension) in table {
    match formats.iter_mut().find(|format| {
      format
        .extensions
        .first()
        .is_some_and(|first| first.as_str() == *extension)
    }) {
      Some(format) => format.mime_types.push(mime_type.to_string()),
      None => formats.push(ParseFormat {
        format: extension.strip_prefix('.').unwrap_or(extension).to_string(),
        kind,
        extensions: vec![extension.to_string()],
        mime_types: vec![mime_type.to_string()],
        available,
      }),
    }
  }
  for (alias, extension) in aliases {
    if let Some(format) = formats.iter_mut().find(|format| {
      format
        .extensions
        .first()
        .is_some_and(|first| first.as_str() == *extension)
    }) {
      format.extensions.push(alias.to_string());
    }
  }
  formats
}

/// `listParseFormats` from `lib/parse-formats.ts`: every upload type
/// `/v2/parse` accepts, built from the same constants the classification
/// validates against. Image formats are only `available` where image OCR
/// is enabled.
pub fn list_parse_formats(image_ocr_enabled: bool) -> Vec<ParseFormat> {
  let mut formats = vec![
    ParseFormat {
      format: "html".to_string(),
      kind: "document",
      extensions: HTML_EXTENSIONS.iter().map(|ext| ext.to_string()).collect(),
      mime_types: HTML_CONTENT_TYPES
        .iter()
        .map(|mime| mime.to_string())
        .collect(),
      available: true,
    },
    ParseFormat {
      format: "pdf".to_string(),
      kind: "document",
      extensions: PDF_EXTENSIONS.iter().map(|ext| ext.to_string()).collect(),
      mime_types: PDF_CONTENT_TYPES
        .iter()
        .map(|mime| mime.to_string())
        .collect(),
      available: true,
    },
  ];
  formats.extend(group_by_extension(
    "document",
    true,
    DOCUMENT_CONTENT_TYPE_TO_EXTENSION,
    &[],
  ));
  formats.extend(group_by_extension(
    "image",
    image_ocr_enabled,
    IMAGE_CONTENT_TYPE_TO_EXTENSION,
    IMAGE_EXTENSION_ALIASES,
  ));
  formats
}

/// `getSupportedParseFileTypes` from `controllers/v2/parse.ts`: the
/// available formats' extensions, comma-joined.
pub fn get_supported_parse_file_types(image_ocr_enabled: bool) -> String {
  list_parse_formats(image_ocr_enabled)
    .iter()
    .filter(|format| format.available)
    .flat_map(|format| format.extensions.iter())
    .cloned()
    .collect::<Vec<String>>()
    .join(", ")
}

/// `getSyntheticFilename` from `controllers/v2/parse.ts`: the upload's file
/// name, with a kind-specific default extension when it carries none.
fn get_synthetic_filename(file: &UploadedFile) -> String {
  if !extname(&file.filename).is_empty() {
    return file.filename.clone();
  }
  match file.kind {
    UploadedFileKind::Pdf => format!("{}.pdf", file.filename),
    UploadedFileKind::Document => format!("{}.docx", file.filename),
    UploadedFileKind::Image => format!(
      "{}{}",
      file.filename,
      image_extension_for_content_type(file.content_type.as_deref().unwrap_or(""))
        .unwrap_or(".png")
    ),
    UploadedFileKind::Html => format!("{}.html", file.filename),
  }
}

/// The synthetic URL parse jobs scrape instead of a real one:
/// `https://parse.firecrawl.dev/uploads/<encoded filename>`.
fn get_synthetic_url(file: &UploadedFile) -> String {
  format!(
    "https://parse.firecrawl.dev/uploads/{}",
    encode_uri_component(&get_synthetic_filename(file))
  )
}

/// `getUnsupportedParseOptionError` from `controllers/v2/parse.ts`. The
/// proxy check is not re-implemented: the v2 request schema only accepts
/// `auto` | `basic`, so the original's other-value guard cannot fire.
fn get_unsupported_parse_option_error(options: &ScrapeOptions) -> Option<&'static str> {
  if options
    .actions
    .as_ref()
    .is_some_and(|actions| !actions.is_empty())
  {
    return Some("Parse uploads do not support actions.");
  }
  if options.has_format("screenshot") {
    return Some("Parse uploads do not support screenshot output.");
  }
  if options.viewport.is_some() || options.color_scheme.is_some() {
    return Some("Parse uploads do not support viewport or colorScheme.");
  }
  if options.wait_for.millis() > 0 || options.wait_for.selector().is_some() {
    return Some("Parse uploads do not support waitFor.");
  }
  if options.location.is_some() {
    return Some("Parse uploads do not support location overrides.");
  }
  if options.mobile {
    return Some("Parse uploads do not support mobile rendering.");
  }
  None
}

/// `parseApi` from `lib/parseApi.ts`, re-exported by `exports/util.ts`:
/// strips the `fc-` prefix older API keys carried and re-inserts the dashes
/// of the uuidv4 shape over the first 32 characters.
pub fn parse_api(api: &str) -> String {
  let Some(stripped) = api.strip_prefix("fc-") else {
    return api.to_string();
  };
  let chars: Vec<char> = stripped.chars().collect();
  if chars.len() < 32 {
    return stripped.to_string();
  }
  let mut dashed = String::new();
  for (index, char) in chars.iter().take(32).enumerate() {
    if matches!(index, 8 | 12 | 16 | 20) {
      dashed.push('-');
    }
    dashed.push(*char);
  }
  dashed.extend(chars.iter().skip(32));
  dashed
}

// ---------------------------------------------------------------------------
// Staged upload driver selection: the service's `uploads` module, with the
// legacy `PARSE_UPLOAD_STORAGE_DRIVER` registry as the default-service
// selection mechanism.
// ---------------------------------------------------------------------------

fn driver_name(config: &Config) -> &str {
  config
    .parse_upload_storage_driver
    .as_deref()
    .filter(|name| !name.is_empty())
    .unwrap_or("local")
}

fn local_driver_enabled(config: &Config) -> bool {
  driver_name(config) == "local"
}

/// A staged object location and upper bound from the authenticated reference.
#[derive(Debug, Clone)]
pub struct StoredUploadRef {
  pub upload_id: String,
  pub team_id: String,
  pub object_path: String,
  pub max_bytes: u64,
}

/// Target returned to the client by a trusted external upload driver.
#[derive(Clone)]
pub struct UploadTarget {
  pub url: String,
  pub method: String,
  pub headers: std::collections::BTreeMap<String, String>,
  pub fields: Option<std::collections::BTreeMap<String, String>>,
}

impl std::fmt::Debug for UploadTarget {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let header_names: Vec<&str> = self.headers.keys().map(String::as_str).collect();
    let field_names: Option<Vec<&str>> = self
      .fields
      .as_ref()
      .map(|fields| fields.keys().map(String::as_str).collect());
    f.debug_struct("UploadTarget")
      .field("url", &firecrawl_types::net::redact_url(&self.url))
      .field("method", &self.method)
      .field("headers", &header_names)
      .field("fields", &field_names)
      .finish()
  }
}

pub type UploadFuture<'a, T> =
  std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>>;

/// Driver for staged uploads. Read implementations must enforce the byte bound
/// during transfer. Delete must be idempotent for retries. A driver may also
/// accept direct PUT bodies through the API server by implementing
/// [`ParseUploadDriver::supports_direct_upload`] and
/// [`ParseUploadDriver::receive`].
pub trait ParseUploadDriver: Send + Sync {
  fn prepare<'a>(
    &'a self,
    object: &'a StoredUploadRef,
    content_type: Option<&'a str>,
    expires_at_ms: i64,
  ) -> UploadFuture<'a, UploadTarget>;
  /// Whether `PUT /v2/parse/upload/:uploadId` is enabled for this driver. When
  /// false (the default), the route answers 404 like the original's
  /// `parseLocalUploadStorageGuard`.
  fn supports_direct_upload(&self) -> bool {
    false
  }
  /// Optional direct-upload handler. `None` (the default) disables the route.
  fn receive<'a>(
    &'a self,
    object: &'a StoredUploadRef,
    body: &'a [u8],
  ) -> Option<UploadFuture<'a, ()>> {
    let _ = (object, body);
    None
  }
  fn read<'a>(&'a self, object: &'a StoredUploadRef) -> UploadFuture<'a, Vec<u8>>;
  fn delete<'a>(&'a self, object: &'a StoredUploadRef) -> UploadFuture<'a, ()>;
}

static UPLOAD_DRIVERS: OnceLock<Mutex<HashMap<&'static str, Arc<dyn ParseUploadDriver>>>> =
  OnceLock::new();

fn upload_drivers() -> &'static Mutex<HashMap<&'static str, Arc<dyn ParseUploadDriver>>> {
  UPLOAD_DRIVERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register a non-local driver before the server starts listening. Select the
/// same name in PARSE_UPLOAD_STORAGE_DRIVER on all instances that use it.
/// Multiple drivers may be registered under distinct names; a duplicate name is
/// rejected.
pub fn install_parse_upload_driver(
  name: &'static str,
  driver: Box<dyn ParseUploadDriver>,
) -> Result<(), &'static str> {
  if name.is_empty()
    || name == "local"
    || !name
      .bytes()
      .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
  {
    return Err("invalid external upload storage name");
  }
  let mut drivers = upload_drivers()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  if drivers.contains_key(name) {
    return Err("external upload storage already registered");
  }
  drivers.insert(name, Arc::from(driver));
  Ok(())
}

static BUILTIN_S3_DRIVER: OnceLock<Result<Arc<S3UploadDriver>, String>> = OnceLock::new();

fn builtin_s3_driver() -> Result<Arc<S3UploadDriver>, String> {
  BUILTIN_S3_DRIVER
    .get_or_init(|| {
      let config = S3UploadConfig::from_env()
        .map_err(|error| format!("S3 parse upload storage configuration is invalid: {error}"))?;
      S3UploadDriver::new(config)
        .map(Arc::new)
        .map_err(|error| format!("S3 parse upload storage configuration is invalid: {error}"))
    })
    .clone()
}

/// The selected driver when it is not `local`: either a host-registered driver
/// or the built-in S3-compatible driver (`PARSE_UPLOAD_STORAGE_DRIVER=s3`).
fn external_driver(config: &Config) -> Option<Arc<dyn ParseUploadDriver>> {
  let name = driver_name(config);
  if name == "local" {
    return None;
  }
  if let Ok(drivers) = upload_drivers().lock()
    && let Some(driver) = drivers.get(name)
  {
    return Some(Arc::clone(driver));
  }
  if name == "s3" {
    return builtin_s3_driver()
      .ok()
      .map(|driver| driver as Arc<dyn ParseUploadDriver>);
  }
  None
}

#[allow(dead_code)]
pub(crate) fn upload_storage_configured(config: &Config) -> bool {
  local_driver_enabled(config) || external_driver(config).is_some()
}

/// The specific startup error for the selected upload storage driver, if any.
/// Returns the S3 configuration problem instead of the generic
/// "unregistered driver" message so operators see which variable is wrong.
pub(crate) fn upload_storage_error(config: &Config) -> Option<String> {
  let name = driver_name(config);
  if name == "local" {
    return None;
  }
  if let Ok(drivers) = upload_drivers().lock()
    && drivers.contains_key(name)
  {
    return None;
  }
  if name == "s3" {
    return match builtin_s3_driver() {
      Ok(_) => None,
      Err(error) => {
        tracing::error!(%error, "Invalid S3 parse upload storage configuration");
        Some(error)
      }
    };
  }
  Some(format!(
    "PARSE_UPLOAD_STORAGE_DRIVER selects an unregistered upload storage driver: {name}"
  ))
}

const STORAGE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

async fn storage_result_with_deadline<T>(
  future: UploadFuture<'_, T>,
  deadline: std::time::Duration,
) -> Result<T, String> {
  tokio::time::timeout(deadline, future)
    .await
    .map_err(|_| "Upload storage timed out.".to_string())?
}

async fn storage_result<T>(future: UploadFuture<'_, T>) -> Result<T, String> {
  storage_result_with_deadline(future, STORAGE_DEADLINE).await
}

/// Metadata for direct uploads routed through a legacy `ParseUploadDriver`.
/// `DirectUploadInput` only carries the upload id/team/body (the upstream
/// module contract), while the legacy driver's `receive` needs the object
/// path and byte bound from the signed `uploadRef`.
static LEGACY_UPLOAD_REFS: OnceLock<Mutex<HashMap<String, StoredUploadRef>>> = OnceLock::new();

fn legacy_upload_refs() -> &'static Mutex<HashMap<String, StoredUploadRef>> {
  LEGACY_UPLOAD_REFS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember_legacy_upload_ref(stored: &StoredUploadRef) {
  legacy_upload_refs()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .insert(stored.upload_id.clone(), stored.clone());
}

fn legacy_upload_ref(upload_id: &str) -> Option<StoredUploadRef> {
  legacy_upload_refs()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .get(upload_id)
    .cloned()
}

fn forget_legacy_upload_ref(upload_id: &str) {
  legacy_upload_refs()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .remove(upload_id);
}

/// Adapter from the legacy/registered `ParseUploadDriver` interface to the
/// service `UploadDriver` trait, so `install_parse_upload_driver` and the
/// built-in S3 driver plug into `service.modules.uploads`-driven handlers.
struct ParseUploadDriverAdapter {
  name: String,
  driver: Arc<dyn ParseUploadDriver>,
}

impl ParseUploadDriverAdapter {
  fn new(name: impl Into<String>, driver: Arc<dyn ParseUploadDriver>) -> Self {
    Self {
      name: name.into(),
      driver,
    }
  }
}

fn module_stored_ref(stored: &StoredUploadRef) -> ModuleStoredUploadRef {
  ModuleStoredUploadRef {
    upload_id: stored.upload_id.clone(),
    team_id: stored.team_id.clone(),
    object_path: stored.object_path.clone(),
    max_bytes: stored.max_bytes,
  }
}

impl UploadDriver for ParseUploadDriverAdapter {
  fn name(&self) -> &str {
    &self.name
  }

  fn prepare_upload<'a>(
    &'a self,
    input: PrepareUploadInput,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PrepareUploadResult> + Send + 'a>> {
    Box::pin(async move {
      let stored = StoredUploadRef {
        upload_id: input.upload_id.clone(),
        team_id: input.team_id.clone(),
        object_path: input.object_path.clone(),
        max_bytes: input.max_bytes,
      };
      match storage_result(self.driver.prepare(
        &stored,
        input.content_type.as_deref(),
        input.expires_at,
      ))
      .await
      {
        Ok(target) => {
          remember_legacy_upload_ref(&stored);
          PrepareUploadResult::Ok {
            target: ModuleUploadTarget {
              upload_url: target.url,
              method: target.method,
              headers: target.headers,
              fields: target.fields,
            },
            commit: None,
          }
        }
        Err(error) => {
          tracing::warn!(%error, upload_id = %input.upload_id, "Failed to prepare staged upload");
          forget_legacy_upload_ref(&input.upload_id);
          PrepareUploadResult::Failed {
            status: 503,
            code: "PARSE_UPLOAD_STORAGE_UNAVAILABLE".to_string(),
            error: "Unable to prepare staged upload.".to_string(),
          }
        }
      }
    })
  }

  fn supports_direct_upload(&self) -> bool {
    self.driver.supports_direct_upload()
  }

  fn receive_upload<'a>(
    &'a self,
    input: DirectUploadInput,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = DirectUploadResult> + Send + 'a>> {
    Box::pin(async move {
      if !self.driver.supports_direct_upload() {
        return DirectUploadResult::Failed {
          status: 404,
          code: "NOT_FOUND".to_string(),
          error: "Local parse upload storage is disabled.".to_string(),
        };
      }
      let stored = legacy_upload_ref(&input.upload_id).unwrap_or_else(|| StoredUploadRef {
        upload_id: input.upload_id.clone(),
        team_id: input.team_id.clone(),
        object_path: String::new(),
        max_bytes: u64::MAX,
      });
      let Some(future) = self.driver.receive(&stored, &input.body) else {
        return DirectUploadResult::Failed {
          status: 404,
          code: "NOT_FOUND".to_string(),
          error: "Local parse upload storage is disabled.".to_string(),
        };
      };
      match storage_result(future).await {
        Ok(()) => DirectUploadResult::Ok,
        Err(error) => {
          tracing::warn!(%error, upload_id = %input.upload_id, "Failed to store direct parse upload");
          DirectUploadResult::Failed {
            status: 503,
            code: "PARSE_UPLOAD_STORAGE_UNAVAILABLE".to_string(),
            error: "Unable to store uploaded file.".to_string(),
          }
        }
      }
    })
  }

  fn read<'a>(
    &'a self,
    reference: ModuleStoredUploadRef,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, String>> + Send + 'a>> {
    Box::pin(async move {
      let stored = StoredUploadRef {
        upload_id: reference.upload_id,
        team_id: reference.team_id,
        object_path: reference.object_path,
        max_bytes: reference.max_bytes,
      };
      storage_result(self.driver.read(&stored)).await
    })
  }

  fn delete<'a>(
    &'a self,
    reference: ModuleStoredUploadRef,
  ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
      let upload_id = reference.upload_id.clone();
      let stored = StoredUploadRef {
        upload_id: reference.upload_id,
        team_id: reference.team_id,
        object_path: reference.object_path,
        max_bytes: reference.max_bytes,
      };
      let result = storage_result(self.driver.delete(&stored)).await;
      forget_legacy_upload_ref(&upload_id);
      result
    })
  }
}

/// The upload driver selected for a parse upload request.
struct UploadSelection {
  name: String,
  driver: Option<Arc<dyn UploadDriver>>,
  /// True when `driver` adapts a legacy `ParseUploadDriver`.
  legacy: bool,
}

/// Resolves the staged-upload driver. A replaced `uploads` module wins; the
/// default `local` module defers to the legacy `PARSE_UPLOAD_STORAGE_DRIVER`
/// selection (registered drivers and the built-in S3 driver) so existing
/// deployments and tests keep their configured storage backend.
fn upload_selection(state: &AppState) -> UploadSelection {
  let module_driver = match state.service() {
    Some(service) => service.modules.uploads.driver(),
    None => crate::service::memory_uploads().driver(),
  };
  let configured = driver_name(&state.config);
  if module_driver.name() == "local" && configured != "local" {
    if let Some(parse_driver) = external_driver(&state.config) {
      return UploadSelection {
        name: configured.to_string(),
        driver: Some(Arc::new(ParseUploadDriverAdapter::new(
          configured,
          parse_driver,
        ))),
        legacy: true,
      };
    }
    return UploadSelection {
      name: configured.to_string(),
      driver: None,
      legacy: true,
    };
  }
  UploadSelection {
    name: module_driver.name().to_string(),
    driver: Some(module_driver),
    legacy: false,
  }
}

async fn with_storage_deadline<T>(
  future: impl std::future::Future<Output = T>,
) -> Result<T, String> {
  tokio::time::timeout(STORAGE_DEADLINE, future)
    .await
    .map_err(|_| "Upload storage timed out.".to_string())
}

async fn delete_staged_object(driver: Option<Arc<dyn UploadDriver>>, stored: &StoredUploadRef) {
  let Some(driver) = driver else {
    return;
  };
  let reference = module_stored_ref(stored);
  match with_storage_deadline(driver.delete(reference)).await {
    Ok(Ok(())) => {}
    Ok(Err(error)) => {
      tracing::warn!(%error, upload_id = %stored.upload_id, "Failed to delete staged upload");
    }
    Err(error) => {
      tracing::warn!(%error, upload_id = %stored.upload_id, "Failed to delete staged upload");
    }
  }
}

// ---------------------------------------------------------------------------
// The built-in S3-compatible storage driver (AWS S3, Cloudflare R2, MinIO).
// ---------------------------------------------------------------------------

const S3_DEFAULT_REGION: &str = "us-east-1";
const S3_DEFAULT_URL_TTL_SECONDS: u64 = 600;
const S3_MAX_URL_TTL_SECONDS: u64 = 604_800;
const S3_DEFAULT_REQUEST_TIMEOUT_MS: u64 = 3_000;
const S3_DEFAULT_MAX_ATTEMPTS: u32 = 3;
const S3_MAX_ATTEMPTS: u32 = 5;
const S3_DEFAULT_RETRY_BASE_DELAY_MS: u64 = 100;
const S3_MAX_RETRY_BASE_DELAY_MS: u64 = 5_000;
const S3_EMPTY_PAYLOAD_SHA256: &str =
  "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Configuration for the built-in S3-compatible upload driver
/// (`PARSE_UPLOAD_STORAGE_DRIVER=s3`). [`S3UploadConfig::from_env`] reads the
/// `PARSE_UPLOAD_S3_*` variables; tests and embedding hosts can construct it
/// directly.
#[derive(Clone)]
pub struct S3UploadConfig {
  /// Bucket that stores `parse-uploads/<team>/<uploadId>/<filename>` objects.
  pub bucket: String,
  /// SigV4 region (`auto` for Cloudflare R2, `us-east-1` by default).
  pub region: String,
  /// Custom S3-compatible endpoint (R2, MinIO, a local mock). Requests use
  /// path-style URLs against this endpoint. When unset, requests go to
  /// `https://<bucket>.s3.<region>.amazonaws.com`.
  pub endpoint: Option<String>,
  pub access_key_id: String,
  pub secret_access_key: String,
  pub session_token: Option<String>,
  /// Lifetime of the presigned PUT URL, bounded by the uploadRef expiry.
  pub url_ttl_seconds: u64,
  /// Per-attempt HTTP request timeout.
  pub request_timeout_ms: u64,
  /// Total attempts for transient HTTP failures and transport errors.
  pub max_attempts: u32,
  /// Base backoff delay; the nth retry waits `base * 2^(n-1)` ms.
  pub retry_base_delay_ms: u64,
  /// Explicit opt-in (`PARSE_UPLOAD_S3_ALLOW_INSECURE=true`) for plaintext
  /// `http` endpoints on non-loopback hosts. Loopback `http` is always
  /// accepted for local MinIO/mock servers.
  pub allow_insecure_http: bool,
}

impl std::fmt::Debug for S3UploadConfig {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("S3UploadConfig")
      .field("bucket", &self.bucket)
      .field("region", &self.region)
      .field("endpoint", &self.endpoint)
      .field("access_key_id", &self.access_key_id)
      .field("secret_access_key", &"<redacted>")
      .field(
        "session_token",
        &self.session_token.as_ref().map(|_| "<redacted>"),
      )
      .field("url_ttl_seconds", &self.url_ttl_seconds)
      .field("request_timeout_ms", &self.request_timeout_ms)
      .field("max_attempts", &self.max_attempts)
      .field("retry_base_delay_ms", &self.retry_base_delay_ms)
      .field("allow_insecure_http", &self.allow_insecure_http)
      .finish()
  }
}

fn parse_env_u64(value: Option<String>, name: &str, default: u64) -> Result<u64, String> {
  match value {
    None => Ok(default),
    Some(raw) => raw
      .trim()
      .parse::<u64>()
      .map_err(|_| format!("{name} must be a positive integer")),
  }
}

fn parse_env_bool(value: Option<String>, name: &str) -> Result<bool, String> {
  match value.as_deref().map(|raw| raw.trim().to_ascii_lowercase()) {
    None => Ok(false),
    Some(raw) if matches!(raw.as_str(), "true" | "1" | "yes") => Ok(true),
    Some(raw) if matches!(raw.as_str(), "false" | "0" | "no") => Ok(false),
    Some(_) => Err(format!("{name} must be true or false")),
  }
}

fn valid_s3_bucket(bucket: &str) -> bool {
  let bytes = bucket.as_bytes();
  if !(3..=63).contains(&bytes.len()) {
    return false;
  }
  if !bytes
    .iter()
    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-'))
  {
    return false;
  }
  if !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
    || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
  {
    return false;
  }
  if bucket.contains("..") {
    return false;
  }
  bucket.split('.').all(|label| {
    !label.is_empty()
      && label
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
      && label
        .as_bytes()
        .last()
        .is_some_and(u8::is_ascii_alphanumeric)
  })
}

fn valid_s3_region(region: &str) -> bool {
  let bytes = region.as_bytes();
  (1..=64).contains(&bytes.len())
    && bytes
      .iter()
      .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
    && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
}

fn loopback_s3_host(host: &str) -> bool {
  host.eq_ignore_ascii_case("localhost")
    || host
      .trim_matches(|character| character == '[' || character == ']')
      .parse::<std::net::IpAddr>()
      .is_ok_and(|address| address.is_loopback())
}

impl S3UploadConfig {
  /// Reads the S3-compatible driver configuration from `PARSE_UPLOAD_S3_*`.
  pub fn from_env() -> Result<Self, String> {
    Self::from_lookup(|name| std::env::var(name).ok())
  }

  fn from_lookup<F>(lookup: F) -> Result<Self, String>
  where
    F: Fn(&str) -> Option<String>,
  {
    let get = |name: &str| {
      lookup(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    };
    let required =
      |name: &str| get(name).ok_or_else(|| format!("{name} is required for the s3 upload driver"));
    let config = Self {
      bucket: required("PARSE_UPLOAD_S3_BUCKET")?,
      region: get("PARSE_UPLOAD_S3_REGION").unwrap_or_else(|| S3_DEFAULT_REGION.to_string()),
      endpoint: get("PARSE_UPLOAD_S3_ENDPOINT"),
      access_key_id: required("PARSE_UPLOAD_S3_ACCESS_KEY_ID")?,
      secret_access_key: required("PARSE_UPLOAD_S3_SECRET_ACCESS_KEY")?,
      session_token: get("PARSE_UPLOAD_S3_SESSION_TOKEN"),
      url_ttl_seconds: parse_env_u64(
        get("PARSE_UPLOAD_S3_URL_TTL_SECONDS"),
        "PARSE_UPLOAD_S3_URL_TTL_SECONDS",
        S3_DEFAULT_URL_TTL_SECONDS,
      )?,
      request_timeout_ms: parse_env_u64(
        get("PARSE_UPLOAD_S3_REQUEST_TIMEOUT_MS"),
        "PARSE_UPLOAD_S3_REQUEST_TIMEOUT_MS",
        S3_DEFAULT_REQUEST_TIMEOUT_MS,
      )?,
      max_attempts: u32::try_from(parse_env_u64(
        get("PARSE_UPLOAD_S3_MAX_ATTEMPTS"),
        "PARSE_UPLOAD_S3_MAX_ATTEMPTS",
        u64::from(S3_DEFAULT_MAX_ATTEMPTS),
      )?)
      .map_err(|_| "PARSE_UPLOAD_S3_MAX_ATTEMPTS is out of range".to_string())?,
      retry_base_delay_ms: parse_env_u64(
        get("PARSE_UPLOAD_S3_RETRY_BASE_DELAY_MS"),
        "PARSE_UPLOAD_S3_RETRY_BASE_DELAY_MS",
        S3_DEFAULT_RETRY_BASE_DELAY_MS,
      )?,
      allow_insecure_http: parse_env_bool(
        get("PARSE_UPLOAD_S3_ALLOW_INSECURE"),
        "PARSE_UPLOAD_S3_ALLOW_INSECURE",
      )?,
    };
    config.validate()?;
    Ok(config)
  }

  fn validate(&self) -> Result<(), String> {
    if !valid_s3_bucket(&self.bucket) {
      return Err(
        "PARSE_UPLOAD_S3_BUCKET must be a valid S3 bucket name (3-63 lowercase letters, digits, dots or hyphens, starting and ending with a letter or digit)".to_string(),
      );
    }
    if !valid_s3_region(&self.region) {
      return Err(
        "PARSE_UPLOAD_S3_REGION must be 1-64 lowercase letters, digits or hyphens, starting and ending with a letter or digit".to_string(),
      );
    }
    if self.access_key_id.is_empty() || self.secret_access_key.is_empty() {
      return Err("S3 credentials must not be empty".to_string());
    }
    if self.url_ttl_seconds == 0 || self.url_ttl_seconds > S3_MAX_URL_TTL_SECONDS {
      return Err(format!(
        "PARSE_UPLOAD_S3_URL_TTL_SECONDS must be between 1 and {S3_MAX_URL_TTL_SECONDS}"
      ));
    }
    if self.request_timeout_ms == 0 {
      return Err("PARSE_UPLOAD_S3_REQUEST_TIMEOUT_MS must be at least 1".to_string());
    }
    if self.max_attempts == 0 || self.max_attempts > S3_MAX_ATTEMPTS {
      return Err(format!(
        "PARSE_UPLOAD_S3_MAX_ATTEMPTS must be between 1 and {S3_MAX_ATTEMPTS}"
      ));
    }
    if self.retry_base_delay_ms > S3_MAX_RETRY_BASE_DELAY_MS {
      return Err(format!(
        "PARSE_UPLOAD_S3_RETRY_BASE_DELAY_MS must be at most {S3_MAX_RETRY_BASE_DELAY_MS}"
      ));
    }
    if let Some(endpoint) = &self.endpoint {
      let url = url::Url::parse(endpoint)
        .map_err(|error| format!("PARSE_UPLOAD_S3_ENDPOINT is not a valid URL: {error}"))?;
      if !matches!(url.scheme(), "http" | "https") {
        return Err("PARSE_UPLOAD_S3_ENDPOINT must use http or https".to_string());
      }
      if url.host_str().is_none() {
        return Err("PARSE_UPLOAD_S3_ENDPOINT must include a host".to_string());
      }
      if !url.username().is_empty() || url.password().is_some() {
        return Err("PARSE_UPLOAD_S3_ENDPOINT must not include credentials".to_string());
      }
      if url.query().is_some() || url.fragment().is_some() {
        return Err("PARSE_UPLOAD_S3_ENDPOINT must not include a query or fragment".to_string());
      }
      if url.scheme() == "http" {
        let host = url.host_str().unwrap_or_default();
        if !loopback_s3_host(host) && !self.allow_insecure_http {
          return Err(
            "PARSE_UPLOAD_S3_ENDPOINT must use https for non-loopback hosts (set PARSE_UPLOAD_S3_ALLOW_INSECURE=true to allow plaintext http)".to_string(),
          );
        }
      }
    }
    Ok(())
  }

  fn object_location(&self, object_path: &str) -> Result<S3ObjectLocation, String> {
    let key = object_path.trim_start_matches('/');
    if key.is_empty() {
      return Err("S3 object path must not be empty".to_string());
    }
    let encoded_key = s3_uri_encode(key, false);
    if let Some(endpoint) = &self.endpoint {
      let url =
        url::Url::parse(endpoint).map_err(|error| format!("invalid S3 endpoint: {error}"))?;
      let host_name = url
        .host_str()
        .ok_or_else(|| "S3 endpoint is missing a host".to_string())?;
      let host = match url.port() {
        Some(port) => format!("{host_name}:{port}"),
        None => host_name.to_string(),
      };
      let base_path = url.path().trim_end_matches('/');
      let canonical_uri = format!(
        "{base_path}/{}/{}",
        s3_uri_encode(&self.bucket, false),
        encoded_key
      );
      let base_url = format!("{}://{host}{canonical_uri}", url.scheme());
      Ok(S3ObjectLocation {
        base_url,
        canonical_uri,
        host,
      })
    } else {
      let host = format!("{}.s3.{}.amazonaws.com", self.bucket, self.region);
      let canonical_uri = format!("/{encoded_key}");
      let base_url = format!("https://{host}{canonical_uri}");
      Ok(S3ObjectLocation {
        base_url,
        canonical_uri,
        host,
      })
    }
  }
}

struct S3ObjectLocation {
  base_url: String,
  canonical_uri: String,
  host: String,
}

/// RFC 3986 percent-encoding for SigV4 (`/` is kept in canonical paths and
/// encoded in query values).
fn s3_uri_encode(input: &str, encode_slash: bool) -> String {
  let mut encoded = String::with_capacity(input.len());
  for byte in input.bytes() {
    let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
    if unreserved || (!encode_slash && byte == b'/') {
      encoded.push(char::from(byte));
    } else {
      encoded.push_str(&format!("%{byte:02X}"));
    }
  }
  encoded
}

fn hex_encode(bytes: &[u8]) -> String {
  let mut out = String::with_capacity(bytes.len().saturating_mul(2));
  for byte in bytes {
    out.push_str(&format!("{byte:02x}"));
  }
  out
}

fn sha256_hex(data: &[u8]) -> String {
  let mut hasher = Sha256::new();
  hasher.update(data);
  hex_encode(&hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
  let Ok(mut mac) = <Hmac<Sha256> as Mac>::new_from_slice(key) else {
    return [0u8; 32];
  };
  mac.update(data);
  let bytes = mac.finalize().into_bytes();
  let mut out = [0u8; 32];
  for (slot, byte) in out.iter_mut().zip(bytes.iter()) {
    *slot = *byte;
  }
  out
}

fn s3_signing_key(secret: &str, date: &str, region: &str) -> [u8; 32] {
  let initial = format!("AWS4{secret}");
  let date_key = hmac_sha256(initial.as_bytes(), date.as_bytes());
  let region_key = hmac_sha256(&date_key, region.as_bytes());
  let service_key = hmac_sha256(&region_key, b"s3");
  hmac_sha256(&service_key, b"aws4_request")
}

fn s3_credential_scope(date: &str, region: &str) -> String {
  format!("{date}/{region}/s3/aws4_request")
}

fn s3_string_to_sign(amz_date: &str, scope: &str, canonical_request: &str) -> String {
  format!(
    "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
    sha256_hex(canonical_request.as_bytes())
  )
}

/// Builds the presigned-URL query string (including `X-Amz-Signature`) for a
/// SigV4 query-string authenticated request with an unsigned payload.
fn s3_presigned_query(
  config: &S3UploadConfig,
  method: &str,
  host: &str,
  canonical_uri: &str,
  now: DateTime<Utc>,
  expires_in_secs: u64,
) -> String {
  let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
  let date = now.format("%Y%m%d").to_string();
  let scope = s3_credential_scope(&date, &config.region);
  let mut params: Vec<(String, String)> = vec![
    (
      "X-Amz-Algorithm".to_string(),
      "AWS4-HMAC-SHA256".to_string(),
    ),
    (
      "X-Amz-Credential".to_string(),
      format!("{}/{scope}", config.access_key_id),
    ),
    ("X-Amz-Date".to_string(), amz_date.clone()),
    ("X-Amz-Expires".to_string(), expires_in_secs.to_string()),
    ("X-Amz-SignedHeaders".to_string(), "host".to_string()),
  ];
  if let Some(token) = &config.session_token {
    params.push(("X-Amz-Security-Token".to_string(), token.clone()));
  }
  let mut sorted: Vec<(String, String)> = params
    .into_iter()
    .map(|(key, value)| (s3_uri_encode(&key, true), s3_uri_encode(&value, true)))
    .collect();
  sorted.sort();
  let canonical_query = sorted
    .iter()
    .map(|(key, value)| format!("{key}={value}"))
    .collect::<Vec<_>>()
    .join("&");
  let canonical_headers = format!("host:{host}\n");
  let canonical_request = format!(
    "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\nhost\nUNSIGNED-PAYLOAD"
  );
  let string_to_sign = s3_string_to_sign(&amz_date, &scope, &canonical_request);
  let signing_key = s3_signing_key(&config.secret_access_key, &date, &config.region);
  let signature = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
  format!("{canonical_query}&X-Amz-Signature={signature}")
}

struct S3SignedHeaders {
  amz_date: String,
  payload_hash: String,
  authorization: String,
  session_token: Option<String>,
}

/// Builds SigV4 `Authorization` plus the `x-amz-*` headers for a header-signed
/// request.
fn s3_sign_headers(
  config: &S3UploadConfig,
  method: &str,
  host: &str,
  canonical_uri: &str,
  now: DateTime<Utc>,
  payload_hash: &str,
) -> S3SignedHeaders {
  let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
  let date = now.format("%Y%m%d").to_string();
  let scope = s3_credential_scope(&date, &config.region);
  let mut headers: Vec<(&str, &str)> = vec![
    ("host", host),
    ("x-amz-content-sha256", payload_hash),
    ("x-amz-date", &amz_date),
  ];
  if let Some(token) = &config.session_token {
    headers.push(("x-amz-security-token", token));
  }
  headers.sort_by_key(|header| header.0);
  let canonical_headers = headers
    .iter()
    .map(|(name, value)| format!("{name}:{value}\n"))
    .collect::<Vec<_>>()
    .join("");
  let signed_headers = headers
    .iter()
    .map(|(name, _)| *name)
    .collect::<Vec<_>>()
    .join(";");
  let canonical_request =
    format!("{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
  let string_to_sign = s3_string_to_sign(&amz_date, &scope, &canonical_request);
  let signing_key = s3_signing_key(&config.secret_access_key, &date, &config.region);
  let signature = hex_encode(&hmac_sha256(&signing_key, string_to_sign.as_bytes()));
  let authorization = format!(
    "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
    config.access_key_id
  );
  S3SignedHeaders {
    amz_date,
    payload_hash: payload_hash.to_string(),
    authorization,
    session_token: config.session_token.clone(),
  }
}

fn s3_signed_request(
  client: &reqwest::Client,
  method: reqwest::Method,
  location: &S3ObjectLocation,
  config: &S3UploadConfig,
  payload_hash: &str,
  now: DateTime<Utc>,
  timeout: std::time::Duration,
) -> reqwest::RequestBuilder {
  let signed = s3_sign_headers(
    config,
    method.as_str(),
    &location.host,
    &location.canonical_uri,
    now,
    payload_hash,
  );
  let mut builder = client
    .request(method, &location.base_url)
    .timeout(timeout)
    .header("x-amz-date", signed.amz_date)
    .header("x-amz-content-sha256", signed.payload_hash)
    .header("authorization", signed.authorization);
  if let Some(token) = signed.session_token {
    builder = builder.header("x-amz-security-token", token);
  }
  builder
}

fn s3_retryable_status(status: u16) -> bool {
  matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

async fn read_s3_body(response: reqwest::Response, max_bytes: u64) -> Result<Vec<u8>, String> {
  const TOO_LARGE: &str = "Uploaded file exceeds maximum size of 50MB.";
  if let Some(length) = response.content_length()
    && length > max_bytes
  {
    return Err(TOO_LARGE.to_string());
  }
  let mut stream = response.bytes_stream();
  let mut data: Vec<u8> = Vec::new();
  while let Some(chunk) = stream.next().await {
    let chunk = chunk.map_err(|error| format!("S3 GET body failed: {}", error.without_url()))?;
    let next_len = data.len().saturating_add(chunk.len());
    if u64::try_from(next_len).unwrap_or(u64::MAX) > max_bytes {
      return Err(TOO_LARGE.to_string());
    }
    data.extend_from_slice(&chunk);
  }
  Ok(data)
}

/// S3-compatible staged-upload driver with AWS Signature Version 4 signing.
pub struct S3UploadDriver {
  config: S3UploadConfig,
  client: reqwest::Client,
}

impl std::fmt::Debug for S3UploadDriver {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("S3UploadDriver")
      .field("config", &self.config)
      .finish()
  }
}

impl S3UploadDriver {
  /// Validates `config` and builds the HTTP client.
  pub fn new(config: S3UploadConfig) -> Result<Self, String> {
    config.validate()?;
    let client = reqwest::Client::builder()
      .no_proxy()
      .connect_timeout(std::time::Duration::from_millis(config.request_timeout_ms))
      .build()
      .map_err(|error| format!("failed to build S3 HTTP client: {error}"))?;
    Ok(Self { config, client })
  }

  fn timeout(&self) -> std::time::Duration {
    std::time::Duration::from_millis(self.config.request_timeout_ms)
  }

  async fn backoff(&self, retry_index: u32) {
    let exponent = retry_index.min(10);
    let multiplier = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
    let delay_ms = self.config.retry_base_delay_ms.saturating_mul(multiplier);
    if delay_ms > 0 {
      tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
  }

  async fn put_object(&self, object: &StoredUploadRef, body: &[u8]) -> Result<(), String> {
    if u64::try_from(body.len()).unwrap_or(u64::MAX) > object.max_bytes {
      return Err("Uploaded file exceeds maximum size of 50MB.".to_string());
    }
    let location = self.config.object_location(&object.object_path)?;
    let payload_hash = sha256_hex(body);
    let timeout = self.timeout();
    let mut last_error = "S3 PUT failed".to_string();
    for attempt in 0..self.config.max_attempts {
      if attempt > 0 {
        self.backoff(attempt.saturating_sub(1)).await;
      }
      let request = s3_signed_request(
        &self.client,
        reqwest::Method::PUT,
        &location,
        &self.config,
        &payload_hash,
        Utc::now(),
        timeout,
      )
      .header("content-type", "application/octet-stream")
      .body(body.to_vec());
      match request.send().await {
        Ok(response) => {
          let status = response.status().as_u16();
          if (200..300).contains(&status) {
            return Ok(());
          }
          last_error = format!("S3 PUT returned HTTP {status}");
          if !s3_retryable_status(status) {
            return Err(last_error);
          }
        }
        Err(error) => {
          last_error = format!("S3 PUT request failed: {}", error.without_url());
        }
      }
    }
    Err(last_error)
  }

  async fn read_object(&self, object: &StoredUploadRef) -> Result<Vec<u8>, String> {
    let location = self.config.object_location(&object.object_path)?;
    let timeout = self.timeout();
    let mut last_error = "S3 GET failed".to_string();
    for attempt in 0..self.config.max_attempts {
      if attempt > 0 {
        self.backoff(attempt.saturating_sub(1)).await;
      }
      let request = s3_signed_request(
        &self.client,
        reqwest::Method::GET,
        &location,
        &self.config,
        S3_EMPTY_PAYLOAD_SHA256,
        Utc::now(),
        timeout,
      );
      match request.send().await {
        Ok(response) => {
          let status = response.status().as_u16();
          if (200..300).contains(&status) {
            return read_s3_body(response, object.max_bytes).await;
          }
          if status == 404 {
            return Err(
              "Uploaded file is not available. Upload the file before parsing.".to_string(),
            );
          }
          last_error = format!("S3 GET returned HTTP {status}");
          if !s3_retryable_status(status) {
            return Err(last_error);
          }
        }
        Err(error) => {
          last_error = format!("S3 GET request failed: {}", error.without_url());
        }
      }
    }
    Err(last_error)
  }

  async fn delete_object(&self, object: &StoredUploadRef) -> Result<(), String> {
    let location = self.config.object_location(&object.object_path)?;
    let timeout = self.timeout();
    let mut last_error = "S3 DELETE failed".to_string();
    for attempt in 0..self.config.max_attempts {
      if attempt > 0 {
        self.backoff(attempt.saturating_sub(1)).await;
      }
      let request = s3_signed_request(
        &self.client,
        reqwest::Method::DELETE,
        &location,
        &self.config,
        S3_EMPTY_PAYLOAD_SHA256,
        Utc::now(),
        timeout,
      );
      match request.send().await {
        Ok(response) => {
          let status = response.status().as_u16();
          if (200..300).contains(&status) || status == 404 {
            return Ok(());
          }
          last_error = format!("S3 DELETE returned HTTP {status}");
          if !s3_retryable_status(status) {
            return Err(last_error);
          }
        }
        Err(error) => {
          last_error = format!("S3 DELETE request failed: {}", error.without_url());
        }
      }
    }
    Err(last_error)
  }
}

impl ParseUploadDriver for S3UploadDriver {
  fn prepare<'a>(
    &'a self,
    object: &'a StoredUploadRef,
    content_type: Option<&'a str>,
    expires_at_ms: i64,
  ) -> UploadFuture<'a, UploadTarget> {
    Box::pin(async move {
      let now = Utc::now();
      let remaining_ms = expires_at_ms.saturating_sub(now.timestamp_millis());
      if remaining_ms <= 0 {
        return Err("Upload URL has already expired.".to_string());
      }
      let remaining_secs = u64::try_from(remaining_ms)
        .unwrap_or(u64::MAX)
        .div_ceil(1000);
      let expires_in = self.config.url_ttl_seconds.min(remaining_secs).max(1);
      let location = self.config.object_location(&object.object_path)?;
      let query = s3_presigned_query(
        &self.config,
        "PUT",
        &location.host,
        &location.canonical_uri,
        now,
        expires_in,
      );
      let url = format!("{}?{query}", location.base_url);
      let headers = BTreeMap::from([(
        "Content-Type".to_string(),
        content_type
          .unwrap_or("application/octet-stream")
          .to_string(),
      )]);
      Ok(UploadTarget {
        url,
        method: "PUT".to_string(),
        headers,
        fields: None,
      })
    })
  }

  fn supports_direct_upload(&self) -> bool {
    true
  }

  fn receive<'a>(
    &'a self,
    object: &'a StoredUploadRef,
    body: &'a [u8],
  ) -> Option<UploadFuture<'a, ()>> {
    Some(Box::pin(async move { self.put_object(object, body).await }))
  }

  fn read<'a>(&'a self, object: &'a StoredUploadRef) -> UploadFuture<'a, Vec<u8>> {
    Box::pin(async move { self.read_object(object).await })
  }

  fn delete<'a>(&'a self, object: &'a StoredUploadRef) -> UploadFuture<'a, ()> {
    Box::pin(async move { self.delete_object(object).await })
  }
}

// ---------------------------------------------------------------------------
// The uploadRef scheme — signUploadRef / verifyUploadRef from parse-upload.ts.
// ---------------------------------------------------------------------------

/// `PARSE_UPLOAD_REF_SECRET` (config.ts reads it trimmed; empty = unset).
fn ref_secret() -> Option<String> {
  match std::env::var("PARSE_UPLOAD_REF_SECRET") {
    Ok(value) => {
      let trimmed = value.trim();
      (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
    Err(_) => None,
  }
}

/// `PARSE_UPLOAD_PUBLIC_BASE_URL` (config.ts; empty = unset).
fn public_base_url_env() -> Option<String> {
  match std::env::var("PARSE_UPLOAD_PUBLIC_BASE_URL") {
    Ok(value) => {
      let trimmed = value.trim();
      (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
    Err(_) => None,
  }
}

/// `ParseUploadRefPayload` from `controllers/v2/parse-upload.ts`, in the
/// field order the original's `JSON.stringify` signs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UploadRefPayload {
  v: u8,
  driver: String,
  upload_id: String,
  team_id: String,
  object_path: String,
  filename: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  content_type: Option<String>,
  expires_at: i64,
  max_bytes: u64,
}

/// `base64UrlEncode(HMAC-SHA256(secret, message))` — Node's
/// `createHmac("sha256", secret).update(message).digest("base64url")`.
fn hmac_sha256_base64url(secret: &str, message: &str) -> Result<String, String> {
  let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
    .map_err(|error| format!("Failed to initialize the uploadRef HMAC: {error}"))?;
  mac.update(message.as_bytes());
  Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

/// `signUploadRef`: `<base64url(payload JSON)>.<base64url(HMAC)>`.
fn sign_upload_ref_with_secret(secret: &str, payload: &UploadRefPayload) -> Result<String, String> {
  let encoded_payload =
    URL_SAFE_NO_PAD.encode(serde_json::to_string(payload).map_err(|error| error.to_string())?);
  let signature = hmac_sha256_base64url(secret, &encoded_payload)?;
  Ok(format!("{encoded_payload}.{signature}"))
}

fn sign_upload_ref(payload: &UploadRefPayload) -> Result<String, String> {
  let secret = ref_secret().ok_or("PARSE_UPLOAD_REF_SECRET is required for parse upload refs.")?;
  sign_upload_ref_with_secret(&secret, payload)
}

/// `verifyUploadRef`: the two-part format, a constant-time signature check,
/// the strict payload parse, and the expiry check. Errors carry the exact
/// messages the original throws.
fn verify_upload_ref_with_secret(
  secret: &str,
  upload_ref: &str,
) -> Result<UploadRefPayload, String> {
  let parts: Vec<&str> = upload_ref.split('.').collect();
  let (encoded_payload, signature): (&str, &str) = match parts.as_slice() {
    [encoded, signature] => (*encoded, *signature),
    _ => return Err("Invalid uploadRef format.".to_string()),
  };
  if encoded_payload.is_empty() || signature.is_empty() {
    return Err("Invalid uploadRef format.".to_string());
  }

  let expected = hmac_sha256_base64url(secret, encoded_payload)?;
  if signature.len() != expected.len()
    || !constant_time_eq(signature.as_bytes(), expected.as_bytes())
  {
    return Err("Invalid uploadRef signature.".to_string());
  }

  let decoded = URL_SAFE_NO_PAD
    .decode(encoded_payload.as_bytes())
    .map_err(|_| "Invalid uploadRef format.".to_string())?;
  let payload_json =
    String::from_utf8(decoded).map_err(|_| "Invalid uploadRef format.".to_string())?;
  let payload: UploadRefPayload =
    serde_json::from_str(&payload_json).map_err(|_| "Invalid uploadRef format.".to_string())?;

  // The strictObject field constraints the original's zod enforces.
  if payload.v != 1
    || payload.driver.is_empty()
    || payload.upload_id.is_empty()
    || payload.team_id.is_empty()
    || payload.object_path.is_empty()
    || payload.filename.is_empty()
    || payload.expires_at <= 0
    || payload.max_bytes == 0
    || payload.max_bytes > PARSE_UPLOAD_MAX_BYTES
  {
    return Err("Invalid uploadRef format.".to_string());
  }

  if now_ms() > payload.expires_at {
    return Err("uploadRef has expired.".to_string());
  }

  Ok(payload)
}

fn verify_upload_ref(upload_ref: &str) -> Result<UploadRefPayload, String> {
  let secret = ref_secret().ok_or("PARSE_UPLOAD_REF_SECRET is required for parse upload refs.")?;
  verify_upload_ref_with_secret(&secret, upload_ref)
}

// ---------------------------------------------------------------------------
// The unparsed-upload quota — reserveUnparsedUploadRef / releaseUnparsedUploadRef.
// ---------------------------------------------------------------------------

fn unparsed_uploads_key(team_id: &str) -> String {
  format!("parse-upload-refs:{team_id}")
}

/// `reserveUnparsedUploadRef`: the original's Lua script over a per-team
/// sorted set — trim entries older than the window, refuse when the set is
/// at the limit, otherwise add the upload and refresh the expiry.
async fn reserve_unparsed_upload_ref(
  config: &Config,
  team_id: &str,
  upload_id: &str,
) -> Result<(), ApiError> {
  let Some(manager) = main_redis(config).await else {
    return Err(ApiError::Internal {
      message: error_contact(&Uuid::now_v7().to_string()),
    });
  };
  let mut connection = manager.clone();
  let now = now_ms();
  let cutoff = now.saturating_sub(PARSE_UPLOAD_UNPARSED_WINDOW_MS);
  // The original's script (parse-upload.ts lines 174-193).
  let script = r#"
    redis.call("ZREMRANGEBYSCORE", KEYS[1], "-inf", ARGV[1])
    local count = redis.call("ZCARD", KEYS[1])
    if count >= tonumber(ARGV[3]) then
      redis.call("EXPIRE", KEYS[1], tonumber(ARGV[5]))
      return count
    end
    redis.call("ZADD", KEYS[1], ARGV[2], ARGV[4])
    redis.call("EXPIRE", KEYS[1], tonumber(ARGV[5]))
    return -1
  "#;
  let result: i64 = redis::cmd("EVAL")
    .arg(script)
    .arg(1)
    .arg(unparsed_uploads_key(team_id))
    .arg(cutoff)
    .arg(now)
    .arg(PARSE_UPLOAD_UNPARSED_LIMIT)
    .arg(upload_id)
    .arg(PARSE_UPLOAD_UNPARSED_TTL_SECONDS)
    .query_async(&mut connection)
    .await
    .map_err(|error| {
      tracing::error!(%error, "Failed to reserve unparsed upload ref");
      ApiError::Internal {
        message: error_contact(&Uuid::now_v7().to_string()),
      }
    })?;
  if result != -1 {
    return Err(ApiError::Coded {
      status: StatusCode::TOO_MANY_REQUESTS,
      code: "PARSE_UPLOAD_UNPARSED_LIMIT_REACHED",
      message: "Too many unparsed uploads. Parse or wait for existing upload references before minting more.".to_string(),
    });
  }
  Ok(())
}

/// `releaseUnparsedUploadRef`: the original's pipeline of ZREMRANGEBYSCORE,
/// ZREM and EXPIRE. Any command failure errors; callers warn and let the
/// key's TTL reclaim a leaked reservation.
async fn release_unparsed_upload_ref(
  config: &Config,
  team_id: &str,
  upload_id: &str,
) -> Result<(), String> {
  let Some(manager) = main_redis(config).await else {
    return Err("Redis connection is unavailable.".to_string());
  };
  let mut connection = manager.clone();
  let cutoff = now_ms().saturating_sub(PARSE_UPLOAD_UNPARSED_WINDOW_MS);
  let key = unparsed_uploads_key(team_id);
  let commands: [(&'static str, Vec<String>); 3] = [
    (
      "ZREMRANGEBYSCORE",
      vec!["-inf".to_string(), cutoff.to_string()],
    ),
    ("ZREM", vec![upload_id.to_string()]),
    (
      "EXPIRE",
      vec![PARSE_UPLOAD_UNPARSED_TTL_SECONDS.to_string()],
    ),
  ];
  for (name, args) in commands {
    let mut request = redis::cmd(name);
    request.arg(&key);
    for arg in args {
      request.arg(arg);
    }
    let _: () = request
      .query_async(&mut connection)
      .await
      .map_err(|error| format!("Redis pipeline command failed ({name}): {error}"))?;
  }
  Ok(())
}

// ---------------------------------------------------------------------------
// Filename / path helpers from parse-upload.ts.
// ---------------------------------------------------------------------------

/// `sanitizeFilename`: the basename with every character outside
/// `[a-zA-Z0-9._-]` replaced by `_`, or `upload` when nothing remains.
fn sanitize_filename(filename: &str) -> String {
  let base = filename.rsplit('/').next().unwrap_or_default();
  let sanitized: String = base
    .chars()
    .map(|char| {
      if char.is_ascii_alphanumeric() || matches!(char, '.' | '_' | '-') {
        char
      } else {
        '_'
      }
    })
    .collect();
  if sanitized.is_empty() {
    "upload".to_string()
  } else {
    sanitized
  }
}

/// `makeObjectPath`: `parse-uploads/<team>/<uploadId>/<sanitized filename>`.
fn make_object_path(team_id: &str, upload_id: &str, filename: &str) -> String {
  format!(
    "parse-uploads/{team_id}/{upload_id}/{}",
    sanitize_filename(filename)
  )
}

/// `buildPublicBaseUrl`: the configured base URL (trailing slash dropped)
/// or the request's own base.
fn build_public_base_url(_headers: &HeaderMap, request_base: &str) -> String {
  match public_base_url_env() {
    Some(configured) => configured.trim_end_matches('/').to_string(),
    None => request_base.to_string(),
  }
}

// ---------------------------------------------------------------------------
// The parse-payload extraction — parsePayloadMiddleware (routes/v2.ts) plus
// parseMultipartPayloadMiddleware and parseUploadRefPayloadMiddleware.
// ---------------------------------------------------------------------------

/// The multer `fileSize` limit rendered like the original's
/// LIMIT_FILE_SIZE branch of `parseUploadMiddleware`.
fn uploaded_file_too_large() -> ApiError {
  ApiError::Coded {
    status: StatusCode::BAD_REQUEST,
    code: "BAD_REQUEST",
    message: "Uploaded file exceeds maximum size of 50MB.".to_string(),
  }
}

/// The multer fallback for malformed multipart requests.
fn multipart_error(error: &MultipartError) -> ApiError {
  let message = error.to_string();
  ApiError::Coded {
    status: StatusCode::BAD_REQUEST,
    code: "BAD_REQUEST",
    message: if message.is_empty() {
      "Invalid multipart form-data request.".to_string()
    } else {
      message
    },
  }
}

/// `parseMultipartPayloadMiddleware`: consume the `file` field (one file at
/// most, the 50 MB multer cap enforced while streaming), the `options` JSON
/// string field, and classify the file. Returns the upload plus the parsed
/// options object.
async fn parse_multipart(
  mut multipart: Multipart,
  image_ocr_enabled: bool,
) -> Result<(UploadedFile, Value), ApiError> {
  let mut file: Option<(String, Option<String>, Vec<u8>)> = None;
  let mut options_raw: Option<String> = None;

  while let Some(mut field) = multipart
    .next_field()
    .await
    .map_err(|error| multipart_error(&error))?
  {
    if field.file_name().is_some() {
      // multer's `.single("file")`: exactly one file, on the `file` field —
      // anything else is `LIMIT_UNEXPECTED_FILE` ("Unexpected field").
      if file.is_some() || field.name() != Some("file") {
        return Err(ApiError::Coded {
          status: StatusCode::BAD_REQUEST,
          code: "BAD_REQUEST",
          message: "Unexpected field".to_string(),
        });
      }
      let filename = field.file_name().unwrap_or_default().to_string();
      let content_type = field.content_type().map(str::to_string);
      let mut data: Vec<u8> = Vec::new();
      while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|error| multipart_error(&error))?
      {
        if data.len() as u64 >= PARSE_UPLOAD_MAX_BYTES {
          return Err(uploaded_file_too_large());
        }
        data.extend_from_slice(&chunk);
      }
      if data.len() as u64 > PARSE_UPLOAD_MAX_BYTES {
        return Err(uploaded_file_too_large());
      }
      file = Some((filename, content_type, data));
    } else if field.name() == Some("options") {
      // multer collects repeated text fields as an array; the original's
      // `typeof rawOptions !== "string"` check rejects that.
      if options_raw.is_some() {
        return Err(ApiError::Coded {
          status: StatusCode::BAD_REQUEST,
          code: "BAD_REQUEST",
          message: "The 'options' field must be a JSON string.".to_string(),
        });
      }
      options_raw = Some(
        field
          .text()
          .await
          .map_err(|error| multipart_error(&error))?,
      );
    }
    // Other text fields land in the original's req.body, which the
    // middleware reads only for `options` — dropped.
  }

  let Some((filename, content_type, data)) = file else {
    return Err(ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "BAD_REQUEST",
      message: "Missing file upload. Send multipart/form-data with a 'file' field and optional 'options' JSON string.".to_string(),
    });
  };

  // The `options` field must parse to a JSON object.
  let mut options_payload = Value::Object(Map::new());
  if let Some(raw) = options_raw.as_deref() {
    let parsed: Value = serde_json::from_str(raw).map_err(|_| ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "BAD_REQUEST",
      message: "Invalid JSON in the 'options' field. Provide a valid JSON string.".to_string(),
    })?;
    if !parsed.is_object() {
      return Err(ApiError::Coded {
        status: StatusCode::BAD_REQUEST,
        code: "BAD_REQUEST",
        message: "The 'options' field must parse to a JSON object.".to_string(),
      });
    }
    options_payload = parsed;
  }

  let kind = detect_uploaded_file_kind(&filename, content_type.as_deref(), image_ocr_enabled)
    .ok_or_else(|| ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "UNSUPPORTED_FILE_TYPE",
      message: format!(
        "Unsupported upload type. Supported file extensions: {}",
        get_supported_parse_file_types(image_ocr_enabled)
      ),
    })?;

  Ok((
    UploadedFile {
      // `file.originalname || "upload"`.
      filename: if filename.is_empty() {
        "upload".to_string()
      } else {
        filename
      },
      content_type,
      kind,
      data,
    },
    options_payload,
  ))
}

/// The missing-file refusal of `parsePayloadMiddleware`'s JSON branch.
fn missing_file_upload() -> ApiError {
  ApiError::Coded {
    status: StatusCode::BAD_REQUEST,
    code: "BAD_REQUEST",
    message: "Missing file upload. Send multipart/form-data with a 'file' field, or JSON with an 'uploadRef'.".to_string(),
  }
}

/// The `parseUploadRefPayloadMiddleware` flow: verify the ref, check team
/// ownership, resolve the staged bytes and classify them. Returns the
/// upload, the remaining options (the body minus `uploadRef`), and the
/// staged reference whose cleanup runs after the response — the original
/// registers it on `res.once("finish")`. Takes the config and the ref by
/// value: this future is awaited inside [`ParseUpload`]'s `FromRequest`
/// impl, whose future must be `Send` for every request lifetime, and
/// rustc cannot prove that through reference-capturing `async fn` futures
/// (the auto-trait leakage limitation).
async fn resolve_upload_ref_body(
  config: Config,
  selection: UploadSelection,
  team_id: String,
  upload_ref: String,
  options: Value,
) -> Result<(UploadedFile, Value, StoredUploadRef), ApiError> {
  let bad_request = |message: String| ApiError::Coded {
    status: StatusCode::BAD_REQUEST,
    code: "BAD_REQUEST",
    message,
  };

  let payload = verify_upload_ref(&upload_ref).map_err(bad_request)?;

  if payload.team_id != team_id {
    return Err(ApiError::Coded {
      status: StatusCode::FORBIDDEN,
      code: "FORBIDDEN",
      message: "uploadRef does not belong to the authenticated team.".to_string(),
    });
  }

  // resolveUploadRef: the selected driver must match the ref's.
  if payload.driver != selection.name {
    return Err(bad_request(
      "uploadRef does not match configured upload storage.".to_string(),
    ));
  }

  let stored = StoredUploadRef {
    upload_id: payload.upload_id.clone(),
    team_id: payload.team_id.clone(),
    object_path: payload.object_path.clone(),
    max_bytes: payload.max_bytes,
  };
  let driver = selection
    .driver
    .ok_or_else(|| bad_request("Upload storage is unavailable.".to_string()))?;
  let reference = module_stored_ref(&stored);
  let buffer = match with_storage_deadline(driver.read(reference)).await {
    Ok(Ok(buffer)) => buffer,
    Ok(Err(message)) => return Err(bad_request(message)),
    Err(message) => return Err(bad_request(message)),
  };
  if u64::try_from(buffer.len()).unwrap_or(u64::MAX) > stored.max_bytes {
    delete_staged_object(Some(Arc::clone(&driver)), &stored).await;
    let _ = release_unparsed_upload_ref(&config, &stored.team_id, &stored.upload_id).await;
    return Err(bad_request(
      "Uploaded file exceeds maximum size of 50MB.".to_string(),
    ));
  }

  let kind = detect_uploaded_file_kind(
    &payload.filename,
    payload.content_type.as_deref(),
    config.image_ocr_enabled,
  );
  let Some(kind) = kind else {
    // Eligibility changed between minting and parsing (e.g. image OCR was
    // switched off): discard the object and its quota reservation instead
    // of stranding both, like the original.
    delete_staged_object(Some(Arc::clone(&driver)), &stored).await;
    if let Err(error) =
      release_unparsed_upload_ref(&config, &payload.team_id, &stored.upload_id).await
    {
      tracing::warn!(%error, upload_id = %stored.upload_id, "Failed to release rejected parse upload");
    }
    return Err(bad_request("Unsupported upload type.".to_string()));
  };

  Ok((
    UploadedFile {
      filename: payload.filename.clone(),
      content_type: payload.content_type.clone(),
      kind,
      data: buffer,
    },
    options,
    stored,
  ))
}

/// The resolved `/v2/parse` request payload: the classified upload, the
/// request options, and — for the `uploadRef` flow — the staged reference
/// to clean up once the response is built.
pub struct ParseUpload {
  pub file: UploadedFile,
  pub options: Value,
  pub cleanup: Option<StoredUploadRef>,
}

impl std::fmt::Debug for ParseUpload {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ParseUpload")
      .field("file.filename", &self.file.filename)
      .field("file.content_type", &self.file.content_type)
      .field("file.kind", &self.file.kind)
      .field("file.bytes", &self.file.data.len())
      .field("options", &self.options)
      .field("cleanup", &self.cleanup)
      .finish()
  }
}

impl FromRequest<std::sync::Arc<AppState>> for ParseUpload {
  type Rejection = ApiError;

  /// `parsePayloadMiddleware` from `routes/v2.ts`: multipart bodies go
  /// through the multer path; anything else must be JSON carrying an
  /// `uploadRef` (express's `bodyParser.json` only parses JSON content
  /// types — other bodies arrive empty and answer the missing-file 400).
  async fn from_request(req: Request, state: &std::sync::Arc<AppState>) -> Result<Self, ApiError> {
    let content_type = req
      .headers()
      .get(header::CONTENT_TYPE)
      .and_then(|value| value.to_str().ok())
      .unwrap_or_default()
      .to_string();

    if content_type
      .to_ascii_lowercase()
      .contains("multipart/form-data")
    {
      let multipart = Multipart::from_request(req, state)
        .await
        .map_err(|rejection| {
          let message = rejection.body_text();
          ApiError::Coded {
            status: StatusCode::BAD_REQUEST,
            code: "BAD_REQUEST",
            message: if message.is_empty() {
              "Invalid multipart form-data request.".to_string()
            } else {
              message
            },
          }
        })?;
      let (file, options) = parse_multipart(multipart, state.config.image_ocr_enabled).await?;
      return Ok(Self {
        file,
        options,
        cleanup: None,
      });
    }

    // The bodyParser.json path: only `application/json` bodies parse.
    if !media_type(&content_type).eq_ignore_ascii_case("application/json") {
      return Err(missing_file_upload());
    }

    let body_bytes = axum::body::to_bytes(
      req.into_body(),
      10 * 1024 * 1024, // bodyParser.json({ limit: "10mb" })
    )
    .await
    .map_err(|_| ApiError::Plain {
      status: StatusCode::PAYLOAD_TOO_LARGE,
      message: "Request body is too large".to_string(),
    })?;
    let body: Value =
      serde_json::from_slice(body_bytes.as_ref()).map_err(|_| ApiError::InvalidJson)?;

    let upload_ref = body
      .get("uploadRef")
      .and_then(Value::as_str)
      .filter(|value| !value.is_empty())
      .map(str::to_string);
    let Some(upload_ref) = upload_ref else {
      return Err(missing_file_upload());
    };

    // `const { uploadRef, ...options } = body`.
    let mut options = body;
    if let Value::Object(map) = &mut options {
      map.remove("uploadRef");
    }

    // Clone the config and resolve the driver out of the state borrow before
    // awaiting: the `FromRequest` future must be `Send` for every request
    // lifetime, so it must not hold the `&AppState` (or borrows through it)
    // across the await.
    let config = state.config.clone();
    let selection = upload_selection(state);
    let team_id = crate::controllers::current_caller().team_id;
    let (file, options, stored) =
      resolve_upload_ref_body(config, selection, team_id, upload_ref, options).await?;
    Ok(Self {
      file,
      options,
      cleanup: Some(stored),
    })
  }
}

/// The staged-upload cleanup the original runs on response finish: delete
/// the stored object, then release the unparsed-upload quota reservation.
/// Takes the config and driver by value so the returned future is `Send` for
/// every caller lifetime (the handler must be `Send` universally).
async fn cleanup_staged_upload(
  config: Config,
  driver: Option<Arc<dyn UploadDriver>>,
  stored: StoredUploadRef,
) {
  delete_staged_object(driver, &stored).await;
  if let Err(error) = release_unparsed_upload_ref(&config, &stored.team_id, &stored.upload_id).await
  {
    tracing::warn!(%error, upload_id = %stored.upload_id, "Failed to clean up parse upload");
  }
}

// ---------------------------------------------------------------------------
// POST /v2/parse — parseController.
// ---------------------------------------------------------------------------

/// `parseRequestSchemaBase` from `controllers/v2/types.ts`: the scrape
/// options flattened next to the parse-specific fields (the `file` rides
/// separately through the extractor).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParseRequest {
  #[serde(default = "default_origin")]
  pub origin: String,
  #[serde(default)]
  pub zero_data_retention: Option<bool>,
  #[serde(default)]
  pub integration: Option<Value>,
  #[serde(flatten)]
  pub options: ScrapeOptions,
}

fn default_origin() -> String {
  "api".to_string()
}

/// The parse-request refinements: the scrape-option refinements, the
/// `waitFor` bound, and the parse-only rawBase64 refusal.
fn validate_parse_options(options: &ScrapeOptions) -> Result<(), ApiError> {
  if options.has_format("network") {
    return Err(ApiError::BadRequest {
      message: "The network format is not supported for parse uploads".into(),
    });
  }
  if let Err(message) = options.validate() {
    return Err(ApiError::BadRequest { message });
  }
  if let Some(timeout) = options.timeout
    && options.wait_for.millis() > timeout / 2
  {
    return Err(ApiError::BadRequest {
      message: "waitFor must not exceed half of timeout".to_string(),
    });
  }
  if options
    .formats
    .iter()
    .any(|format| matches!(format, Format::RawBase64))
  {
    return Err(ApiError::BadRequest {
      message: "The rawBase64 format is not supported for parse uploads".to_string(),
    });
  }
  Ok(())
}

/// `getParseForceEngine` from `controllers/v2/parse.ts`: the engine a kind
/// pins. Image uploads have no engine in this port, so they answer the
/// unsupported-file 400 with the OCR-off extension list (the original's
/// `getSupportedParseFileTypes(false)` fallback).
fn get_parse_force_engine(
  kind: UploadedFileKind,
  image_ocr_enabled: bool,
) -> Result<Engine, ApiError> {
  match kind {
    UploadedFileKind::Pdf => Ok(Engine::Pdf),
    UploadedFileKind::Document => Ok(Engine::Document),
    UploadedFileKind::Html => Ok(Engine::Fetch),
    UploadedFileKind::Image if image_ocr_enabled => Ok(Engine::Image),
    UploadedFileKind::Image => Err(ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "UNSUPPORTED_FILE_TYPE",
      message: format!(
        "Unsupported upload type. Supported file extensions: {}",
        get_supported_parse_file_types(false)
      ),
    }),
  }
}

/// `parseController`: validate the options, pin the engine, and run the
/// scrape pipeline in-process (`processJobInternal` with `skipNuq`) on the
/// synthetic URL with the uploaded bytes attached.
pub async fn parse_controller(
  State(state): State<std::sync::Arc<AppState>>,
  ip: ClientIp,
  headers: HeaderMap,
  upload: ParseUpload,
) -> Result<Response, ApiError> {
  let ParseUpload {
    file,
    options,
    cleanup,
  } = upload;

  let cleanup_driver = upload_selection(&state).driver;
  let job_id = Uuid::now_v7().to_string();
  if let Err(refused) = check_country(&state, &ip, &options) {
    if let Some(stored) = cleanup {
      cleanup_staged_upload(state.config.clone(), cleanup_driver, stored).await;
    }
    return Err(refused);
  }
  let service = state.service().ok_or_else(|| ApiError::Internal {
    message: error_contact(&Uuid::now_v7().to_string()),
  })?;
  let caller = crate::controllers::current_caller();
  let request_headers = crate::controllers::header_map(&headers);
  let opened = match open_request(
    &service,
    RequestKind::Parse,
    caller,
    options,
    Some("/v2/parse"),
    Some("POST"),
    request_headers,
  )
  .await
  {
    Ok(opened) => opened,
    Err(response) => {
      if let Some(stored) = cleanup {
        cleanup_staged_upload(state.config.clone(), cleanup_driver, stored).await;
      }
      return Ok(response);
    }
  };
  let ctx = opened.ctx.clone();
  let translated = match translate_request(RequestKind::Parse, &opened.body, &service.requests) {
    Ok(translated) => translated,
    Err(error) => {
      if let Some(stored) = cleanup {
        cleanup_staged_upload(state.config.clone(), cleanup_driver, stored).await;
      }
      return Err(ApiError::BadRequest {
        message: error.to_string(),
      });
    }
  };
  let options = match translated {
    TranslatedRequest::Generic(data) => data.body,
    _ => opened.body.clone(),
  };
  let outcome = Box::pin(run_parse(
    state.clone(),
    file,
    options,
    job_id.clone(),
    service.clone(),
    ctx.clone(),
  ))
  .await;

  // The original cleans the staged upload up when the response finishes —
  // on the error paths too.
  if let Some(stored) = cleanup {
    cleanup_staged_upload(state.config.clone(), cleanup_driver, stored).await;
  }

  let (mut document, request) = match outcome {
    Ok(value) => value,
    Err(ApiError::Scrape { failure, job_id }) => {
      if let Some(response) =
        crate::service::bridge::unexpected_scrape_response(&service, &failure, job_id.clone())
      {
        return Ok(response);
      }
      return Err(ApiError::Scrape { failure, job_id });
    }
    Err(other) => return Err(other),
  };

  // rawHtml is dropped unless the request asked for it.
  if !request.options.has_format("rawHtml") {
    document.raw_html = None;
  }

  // The response document's metadata records the (never-limited) self-host
  // concurrency outcome: `concurrencyLimited: false`, no queue duration.
  document.metadata.concurrency_limited = Some(false);
  document.metadata.concurrency_queue_duration_ms = None;
  let _ = service
    .modules
    .billing
    .charge(&ChargeEvent {
      kind: BillingOperation::Parse,
      ctx: ctx.clone(),
      request_id: ctx.request_id.clone(),
      job_id: Some(job_id.clone()),
      results: Some(1),
      urls: Some(1),
      cost_tracking: None,
    })
    .await;
  let document_json = serde_json::to_value(&document).unwrap_or(Value::Null);
  let response = ScrapeResponse {
    success: True,
    warning: None,
    data: document,
    tools: None,
    scrape_id: None,
  };
  let payload = serde_json::to_value(&response).map_err(|error| ApiError::Internal {
    message: error.to_string(),
  })?;
  let payload = finalize_response(
    &service,
    RequestKind::Parse,
    payload,
    Some(&ctx),
    ctx.request_id.as_deref().unwrap_or(&job_id),
    vec![document_json],
  )
  .await
  .map_err(|error| {
    tracing::error!(%error, "request.responding hook failed");
    ApiError::Internal {
      message: service.error_contact(Some(&Uuid::now_v7().to_string())),
    }
  })?;
  Ok(Json(payload).into_response())
}

async fn run_parse(
  state: std::sync::Arc<AppState>,
  file: UploadedFile,
  options: Value,
  job_id: String,
  service: std::sync::Arc<Service>,
  ctx: RequestContext,
) -> Result<(Document, ParseRequest), ApiError> {
  let request: ParseRequest =
    serde_json::from_value(options).map_err(|error| ApiError::BadRequest {
      message: error.to_string(),
    })?;
  validate_parse_options(&request.options)?;
  firecrawl_scrape::structured::validate(&request.options)
    .map_err(|message| ApiError::BadRequest { message })?;

  if let Some(message) = get_unsupported_parse_option_error(&request.options) {
    return Err(ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "PARSE_UNSUPPORTED_OPTIONS",
      message: message.to_string(),
    });
  }

  let engine = get_parse_force_engine(file.kind, state.config.image_ocr_enabled)?;

  // `processJobInternal` runs the scrape in-process (the original's
  // skipNuq path); the job's scrapeOptions carry `maxAge: 0` and
  // `storeInCache: false`, cache knobs this port's ScrapeOptions does not
  // carry — no cache engine exists in self-host.
  let synthetic_url = get_synthetic_url(&file);
  let zero_data_retention = ctx.zero_data_retention || request.zero_data_retention.unwrap_or(false);
  let mut ctx = ctx;
  ctx.zero_data_retention = zero_data_retention;
  let internal = InternalOptions {
    team_id: ctx.team_id.clone(),
    unnormalized_source_url: Some(file.filename.clone()),
    force_engine: vec![engine],
    is_parse: true,
    uploaded_file: Some(file),
    zero_data_retention,
    lockdown: ctx.lockdown.unwrap_or(false),
    check_robots: ctx.check_robots_on_scrape,
    robots_user_agent: ctx.robots_user_agent.clone(),
    ..InternalOptions::default()
  };

  let scrape = crate::service::bridge::scoped_scrape(
    &service,
    &state.config,
    firecrawl_scrape::scrape(
      job_id.clone(),
      synthetic_url,
      request.options.clone(),
      internal,
      &state.config,
    ),
  );
  let document = Box::pin(scope(ctx, scrape))
    .await
    .map_err(|failure| ApiError::Scrape {
      failure,
      job_id: Some(job_id),
    })?;

  Ok((document, request))
}

// ---------------------------------------------------------------------------
// GET /v2/parse/formats — parseFormatsController.
// ---------------------------------------------------------------------------

/// The formats list, with the original's `Cache-Control` header.
pub async fn parse_formats_controller(
  State(state): State<std::sync::Arc<AppState>>,
) -> (
  [(axum::http::HeaderName, axum::http::HeaderValue); 1],
  Json<ParseFormatsResponse>,
) {
  (
    [(
      header::CACHE_CONTROL,
      axum::http::HeaderValue::from_static("private, max-age=3600"),
    )],
    Json(ParseFormatsResponse {
      success: True,
      data: ParseFormatsData {
        formats: list_parse_formats(state.config.image_ocr_enabled),
      },
    }),
  )
}

// ---------------------------------------------------------------------------
// POST /v2/parse/upload-url — parseUploadUrlController.
// ---------------------------------------------------------------------------

/// `uploadInitSchema` bounds.
const MAX_FILENAME_CHARS: usize = 512;
const MAX_CONTENT_TYPE_CHARS: usize = 255;

/// `parseUploadUrlController`: validate the init request, mint the signed
/// uploadRef, prepare the local target, reserve the unparsed-upload quota,
/// commit the staged record, and answer the upload target.
pub async fn parse_upload_url_controller(
  State(state): State<std::sync::Arc<AppState>>,
  headers: HeaderMap,
  AppJson(body): AppJson<Value>,
) -> Result<Json<ParseUploadUrlResponse>, ApiError> {
  let bad_request = |message: String| ApiError::BadRequest { message };

  // uploadInitSchema: filename required, contentType and the declared size
  // optional.
  let Some(filename) = body.get("filename").and_then(Value::as_str) else {
    return Err(bad_request("Invalid upload init request.".to_string()));
  };
  let content_type = match body.get("contentType") {
    None | Some(Value::Null) => None,
    Some(value) => Some(
      value
        .as_str()
        .ok_or_else(|| bad_request("Invalid upload init request.".to_string()))?,
    ),
  };
  let declared_size_bytes = match body.get("declaredSizeBytes") {
    None | Some(Value::Null) => None,
    Some(value) => Some(
      value
        .as_f64()
        .ok_or_else(|| bad_request("Invalid upload init request.".to_string()))?,
    ),
  };

  if filename.is_empty() || filename.chars().count() > MAX_FILENAME_CHARS {
    return Err(bad_request(format!(
      "filename must be a string of 1 to {MAX_FILENAME_CHARS} characters"
    )));
  }
  if let Some(content_type) = content_type
    && (content_type.is_empty() || content_type.chars().count() > MAX_CONTENT_TYPE_CHARS)
  {
    return Err(bad_request(format!(
      "contentType must be a string of 1 to {MAX_CONTENT_TYPE_CHARS} characters"
    )));
  }
  if let Some(size) = declared_size_bytes
    && (size.fract() != 0.0 || size <= 0.0 || size > PARSE_UPLOAD_MAX_BYTES as f64)
  {
    return Err(bad_request(format!(
      "declaredSizeBytes must be a positive integer of at most {PARSE_UPLOAD_MAX_BYTES}"
    )));
  }

  let image_ocr_enabled = state.config.image_ocr_enabled;
  if detect_uploaded_file_kind(filename, content_type, image_ocr_enabled).is_none() {
    return Err(ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "UNSUPPORTED_FILE_TYPE",
      message: format!(
        "Unsupported upload type. Supported file extensions include {}, or matching supported MIME types.",
        get_supported_parse_file_types(image_ocr_enabled)
      ),
    });
  }

  if ref_secret().is_none() {
    return Err(ApiError::Coded {
      status: StatusCode::SERVICE_UNAVAILABLE,
      code: "PARSE_UPLOAD_REF_SECRET_MISSING",
      message: "Parse upload references are not configured.".to_string(),
    });
  }

  let selection = upload_selection(&state);
  let Some(driver) = selection.driver.clone() else {
    return Err(ApiError::Coded {
      status: StatusCode::NOT_FOUND,
      code: "NOT_FOUND",
      message: "Local parse upload storage is disabled.".to_string(),
    });
  };
  let team_id = crate::controllers::current_caller().team_id;

  let upload_id = Uuid::now_v7().to_string();
  let expires_at = now_ms().saturating_add(PARSE_UPLOAD_TTL_MS);
  let sanitized_filename = sanitize_filename(filename);
  let object_path = make_object_path(&team_id, &upload_id, &sanitized_filename);
  let payload = UploadRefPayload {
    v: 1,
    driver: selection.name.clone(),
    upload_id: upload_id.clone(),
    team_id: team_id.clone(),
    object_path,
    filename: sanitized_filename.clone(),
    content_type: content_type.map(str::to_string),
    expires_at,
    max_bytes: PARSE_UPLOAD_MAX_BYTES,
  };
  let upload_ref = match sign_upload_ref(&payload) {
    Ok(signed) => signed,
    Err(message) => {
      tracing::error!(%message, "Failed to sign the parse uploadRef");
      return Err(ApiError::Internal {
        message: error_contact(&Uuid::now_v7().to_string()),
      });
    }
  };

  let stored = StoredUploadRef {
    upload_id: upload_id.clone(),
    team_id: team_id.clone(),
    object_path: payload.object_path.clone(),
    max_bytes: payload.max_bytes,
  };
  let public_base_url = build_public_base_url(
    &headers,
    &crate::controllers::request_base(&state.config, &headers),
  );
  let prepared = match with_storage_deadline(driver.prepare_upload(PrepareUploadInput {
    upload_id: upload_id.clone(),
    team_id: team_id.clone(),
    object_path: payload.object_path.clone(),
    filename: sanitized_filename.clone(),
    content_type: content_type.map(str::to_string),
    expires_at,
    max_bytes: PARSE_UPLOAD_MAX_BYTES,
    upload_ref: upload_ref.clone(),
    public_base_url,
  }))
  .await
  {
    Ok(result) => result,
    Err(error) => {
      tracing::warn!(%error, upload_id = %upload_id, "Failed to prepare staged upload");
      PrepareUploadResult::Failed {
        status: 503,
        code: "PARSE_UPLOAD_STORAGE_UNAVAILABLE".to_string(),
        error: "Unable to prepare staged upload.".to_string(),
      }
    }
  };
  let (target, commit) = match prepared {
    PrepareUploadResult::Ok { target, commit } => (target, commit),
    PrepareUploadResult::Failed {
      status,
      code,
      error,
    } => {
      delete_staged_object(Some(Arc::clone(&driver)), &stored).await;
      return Err(ApiError::CodedDynamic {
        status: StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        code,
        message: error,
      });
    }
  };

  reserve_unparsed_upload_ref(&state.config, &team_id, &upload_id).await?;
  if let Some(commit) = commit {
    commit();
  }

  Ok(Json(ParseUploadUrlResponse {
    success: True,
    data: ParseUploadUrlData {
      upload_url: target.upload_url,
      upload_ref,
      method: target.method,
      headers: target.headers,
      fields: target.fields,
      expires_at: iso_ms(expires_at),
      max_size_bytes: PARSE_UPLOAD_MAX_BYTES,
    },
  }))
}

// ---------------------------------------------------------------------------
// PUT /v2/parse/upload/:uploadId — parseLocalUploadController.
// ---------------------------------------------------------------------------

/// The `uploadRef` query parameter of the PUT route.
#[derive(Debug, Deserialize)]
pub struct ParseUploadPutQuery {
  #[serde(rename = "uploadRef", default)]
  pub upload_ref: Option<String>,
}

/// `parseLocalUploadStorageGuard` + `express.raw({ type: "*/*", limit:
/// "50mb" })` + `parseLocalUploadController`: verify the ref against the
/// route, then stage the raw body.
pub async fn parse_local_upload_controller(
  State(state): State<std::sync::Arc<AppState>>,
  Path(upload_id): Path<String>,
  Query(query): Query<ParseUploadPutQuery>,
  req: Request,
) -> Result<Json<ParseUploadStoredResponse>, ApiError> {
  let selection = upload_selection(&state);
  let Some(driver) = selection.driver else {
    return Err(ApiError::Coded {
      status: StatusCode::NOT_FOUND,
      code: "NOT_FOUND",
      message: "Local parse upload storage is disabled.".to_string(),
    });
  };

  // parseLocalUploadStorageGuard: the selected driver must implement the
  // optional direct-upload handler. Drivers without it disable the route.
  if !driver.supports_direct_upload() {
    return Err(ApiError::Coded {
      status: StatusCode::NOT_FOUND,
      code: "NOT_FOUND",
      message: "Local parse upload storage is disabled.".to_string(),
    });
  }

  // Verify the signed uploadRef before reading the body, so an unauthenticated
  // caller cannot force a 50 MB allocation with a garbage ref.
  let upload_ref = query.upload_ref.unwrap_or_default();
  let payload = verify_upload_ref(&upload_ref).map_err(|message| ApiError::Coded {
    status: StatusCode::BAD_REQUEST,
    code: "BAD_REQUEST",
    message,
  })?;

  let team_id = crate::controllers::current_caller().team_id;
  if payload.team_id != team_id {
    return Err(ApiError::Coded {
      status: StatusCode::FORBIDDEN,
      code: "FORBIDDEN",
      message: "uploadRef does not belong to the authenticated team.".to_string(),
    });
  }

  if payload.driver != selection.name || payload.upload_id != upload_id {
    return Err(ApiError::Coded {
      status: StatusCode::BAD_REQUEST,
      code: "BAD_REQUEST",
      message: "uploadRef does not match this upload URL.".to_string(),
    });
  }

  // express.raw's 50mb limit, rendered like the original's 413 handler.
  let body = axum::body::to_bytes(req.into_body(), PARSE_UPLOAD_MAX_BYTES as usize)
    .await
    .map_err(|_| ApiError::Plain {
      status: StatusCode::PAYLOAD_TOO_LARGE,
      message: "Request body is too large".to_string(),
    })?;

  if selection.legacy {
    remember_legacy_upload_ref(&StoredUploadRef {
      upload_id: payload.upload_id.clone(),
      team_id: payload.team_id.clone(),
      object_path: payload.object_path.clone(),
      max_bytes: payload.max_bytes,
    });
  }
  let result = match with_storage_deadline(driver.receive_upload(DirectUploadInput {
    upload_id: payload.upload_id.clone(),
    team_id: payload.team_id.clone(),
    body: body.to_vec(),
  }))
  .await
  {
    Ok(result) => result,
    Err(error) => {
      tracing::warn!(%error, upload_id = %payload.upload_id, "Failed to store direct parse upload");
      DirectUploadResult::Failed {
        status: 503,
        code: "PARSE_UPLOAD_STORAGE_UNAVAILABLE".to_string(),
        error: "Unable to store uploaded file.".to_string(),
      }
    }
  };
  match result {
    DirectUploadResult::Ok => Ok(Json(ParseUploadStoredResponse { success: True })),
    DirectUploadResult::Failed {
      status,
      code,
      error,
    } => Err(ApiError::CodedDynamic {
      status: StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
      code,
      message: error,
    }),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::state::TEAM_ID;
  use axum::Router;
  use axum::routing::post;
  use serde_json::json;
  use tower::ServiceExt;

  const TEST_SECRET: &str = "test-upload-ref-secret";

  fn upload_ref_payload() -> UploadRefPayload {
    UploadRefPayload {
      v: 1,
      driver: "local".to_string(),
      upload_id: "0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3".to_string(),
      team_id: TEAM_ID.to_string(),
      object_path: "parse-uploads/b/0193/x.pdf".to_string(),
      filename: "x.pdf".to_string(),
      content_type: Some("application/pdf".to_string()),
      expires_at: now_ms().saturating_add(60_000),
      max_bytes: PARSE_UPLOAD_MAX_BYTES,
    }
  }

  // ---- classification / formats (detectUploadedFileKind, listParseFormats)

  #[test]
  fn detection_matches_the_original_precedence() {
    assert_eq!(
      detect_uploaded_file_kind("a.pdf", None, false),
      Some(UploadedFileKind::Pdf)
    );
    assert_eq!(
      detect_uploaded_file_kind("a", Some("application/pdf"), false),
      Some(UploadedFileKind::Pdf)
    );
    assert_eq!(
      detect_uploaded_file_kind("a.docx", None, false),
      Some(UploadedFileKind::Document)
    );
    assert_eq!(
      detect_uploaded_file_kind("a", Some("text/csv"), false),
      Some(UploadedFileKind::Document)
    );
    // Images are only eligible with OCR on.
    assert_eq!(detect_uploaded_file_kind("a.png", None, false), None);
    assert_eq!(
      detect_uploaded_file_kind("a.png", None, true),
      Some(UploadedFileKind::Image)
    );
    assert_eq!(
      detect_uploaded_file_kind("a.html", None, false),
      Some(UploadedFileKind::Html)
    );
    assert_eq!(
      detect_uploaded_file_kind("a", Some("application/xhtml+xml"), false),
      Some(UploadedFileKind::Html)
    );
    assert_eq!(detect_uploaded_file_kind("a.mp4", None, false), None);
  }

  #[test]
  fn supported_extensions_list_matches_the_available_formats() {
    assert_eq!(
      get_supported_parse_file_types(IMAGE_OCR_ENABLED),
      ".html, .htm, .xhtml, .pdf, .docx, .docm, .doc, .xlsx, .xls, .xlsm, .xlsb, .pptx, .ppt, .pptm, .odt, .ods, .odp, .rtf, .epub, .csv"
    );
    // With OCR on, the image extensions join the list.
    assert!(get_supported_parse_file_types(true).contains(".png"));
    assert!(get_supported_parse_file_types(true).contains(".jpeg"));
  }

  #[test]
  fn formats_list_groups_and_orders_like_list_parse_formats() {
    let formats = list_parse_formats(true);
    let names: Vec<&str> = formats.iter().map(|f| f.format.as_str()).collect();
    assert_eq!(
      names,
      vec![
        "html", "pdf", "docx", "docm", "doc", "xlsx", "xls", "xlsm", "xlsb", "pptx", "ppt", "pptm",
        "odt", "ods", "odp", "rtf", "epub", "csv", "png", "jpg", "tif", "gif", "bmp", "jp2",
        "webp", "avif"
      ]
    );
    // .rtf carries both mime types and appears once.
    let rtf = formats.iter().find(|f| f.format == "rtf");
    assert!(matches!(rtf, Some(format) if format.mime_types == ["application/rtf", "text/rtf"]));
    // The .jpg entry collects its aliases.
    let jpg = formats.iter().find(|f| f.format == "jpg");
    assert!(matches!(jpg, Some(format) if format.extensions == [".jpg", ".jpeg"]));
    // Image availability follows the OCR gate.
    assert!(formats.iter().any(|f| f.format == "png" && f.available));
    assert!(
      !list_parse_formats(false)
        .iter()
        .any(|f| f.format == "png" && f.available)
    );
  }

  // ---- synthetic names / helpers ------------------------------------------

  #[test]
  fn synthetic_filename_adds_the_kind_default_extension() {
    let file = |filename: &str, kind: UploadedFileKind| UploadedFile {
      filename: filename.to_string(),
      content_type: None,
      kind,
      data: Vec::new(),
    };
    assert_eq!(
      get_synthetic_filename(&file("report.pdf", UploadedFileKind::Pdf)),
      "report.pdf"
    );
    assert_eq!(
      get_synthetic_filename(&file("report", UploadedFileKind::Pdf)),
      "report.pdf"
    );
    assert_eq!(
      get_synthetic_filename(&file("report", UploadedFileKind::Document)),
      "report.docx"
    );
    assert_eq!(
      get_synthetic_filename(&file("report", UploadedFileKind::Html)),
      "report.html"
    );
    assert_eq!(
      get_synthetic_url(&file("my file.pdf", UploadedFileKind::Pdf)),
      "https://parse.firecrawl.dev/uploads/my%20file.pdf"
    );
  }

  #[test]
  fn encode_uri_component_matches_js() {
    assert_eq!(encode_uri_component("a b.pdf"), "a%20b.pdf");
    assert_eq!(encode_uri_component("report(1).pdf"), "report(1).pdf");
    assert_eq!(encode_uri_component("héllo.pdf"), "h%C3%A9llo.pdf");
  }

  #[test]
  fn sanitize_filename_and_object_path() {
    assert_eq!(sanitize_filename("dir/../my file: x.pdf"), "my_file__x.pdf");
    assert_eq!(sanitize_filename(""), "upload");
    assert_eq!(
      make_object_path("team-1", "u1", "a b.pdf"),
      "parse-uploads/team-1/u1/a_b.pdf"
    );
  }

  #[test]
  fn unsupported_parse_options_follow_the_original_messages() {
    assert_eq!(
      get_unsupported_parse_option_error(&ScrapeOptions::default()),
      None
    );

    let actions = ScrapeOptions {
      actions: Some(vec![firecrawl_types::options::Action::Click {
        selector: "#x".to_string(),
        all: false,
      }]),
      ..ScrapeOptions::default()
    };
    assert_eq!(
      get_unsupported_parse_option_error(&actions),
      Some("Parse uploads do not support actions.")
    );

    let screenshot = ScrapeOptions {
      formats: vec![Format::Screenshot {
        full_page: false,
        quality: None,
        viewport: None,
        capture: Default::default(),
      }],
      ..ScrapeOptions::default()
    };
    assert_eq!(
      get_unsupported_parse_option_error(&screenshot),
      Some("Parse uploads do not support screenshot output.")
    );

    let wait = ScrapeOptions {
      wait_for: firecrawl_types::options::WaitFor::Milliseconds(100),
      ..ScrapeOptions::default()
    };
    assert_eq!(
      get_unsupported_parse_option_error(&wait),
      Some("Parse uploads do not support waitFor.")
    );

    let location = ScrapeOptions {
      location: Some(firecrawl_types::options::Location {
        country: Some("US".to_string()),
        languages: None,
      }),
      ..ScrapeOptions::default()
    };
    assert_eq!(
      get_unsupported_parse_option_error(&location),
      Some("Parse uploads do not support location overrides.")
    );

    let mobile = ScrapeOptions {
      mobile: true,
      ..ScrapeOptions::default()
    };
    assert_eq!(
      get_unsupported_parse_option_error(&mobile),
      Some("Parse uploads do not support mobile rendering.")
    );
  }

  #[test]
  fn parse_api_normalizes_fc_prefixed_keys() {
    assert_eq!(
      parse_api("fc-0123456789ab4cde8123456789abcdef"),
      "01234567-89ab-4cde-8123-456789abcdef"
    );
    assert_eq!(
      parse_api("01234567-89ab-4cde-8123-456789abcdef"),
      "01234567-89ab-4cde-8123-456789abcdef"
    );
    // Too short for the uuid shape: the prefix is still removed.
    assert_eq!(parse_api("fc-short"), "short");
  }

  // ---- uploadRef scheme -----------------------------------------------------

  #[test]
  fn upload_ref_signs_and_verifies_round_trip() {
    let payload = upload_ref_payload();
    let signed = match sign_upload_ref_with_secret(TEST_SECRET, &payload) {
      Ok(signed) => signed,
      Err(message) => panic!("sign failed: {message}"),
    };
    assert!(signed.contains('.'), "signed ref: {signed}");
    let verified = match verify_upload_ref_with_secret(TEST_SECRET, &signed) {
      Ok(payload) => payload,
      Err(message) => panic!("verify failed: {message}"),
    };
    assert_eq!(verified.upload_id, payload.upload_id);
    assert_eq!(verified.driver, "local");
    assert_eq!(verified.filename, "x.pdf");
    assert_eq!(verified.content_type, payload.content_type);
  }

  #[test]
  fn upload_ref_rejects_tampering_and_bad_shapes() {
    let payload = upload_ref_payload();
    let signed = match sign_upload_ref_with_secret(TEST_SECRET, &payload) {
      Ok(signed) => signed,
      Err(message) => panic!("sign failed: {message}"),
    };

    // Tampered payload: flip the first byte of the encoded payload.
    let mut parts = signed.split('.');
    let encoded = parts.next().unwrap_or_default().to_string();
    let signature = parts.next().unwrap_or_default().to_string();
    let mut flipped = Vec::new();
    for (index, byte) in encoded.bytes().enumerate() {
      flipped.push(if index == 0 { byte ^ 0x01 } else { byte });
    }
    let tampered = format!(
      "{}.{}",
      String::from_utf8(flipped).unwrap_or_default(),
      signature
    );
    assert!(
      matches!(verify_upload_ref_with_secret(TEST_SECRET, &tampered), Err(message) if message == "Invalid uploadRef signature.")
    );

    // Wrong number of parts / empty parts.
    assert!(
      matches!(verify_upload_ref_with_secret(TEST_SECRET, "only-one-part"), Err(message) if message == "Invalid uploadRef format.")
    );
    assert!(
      matches!(verify_upload_ref_with_secret(TEST_SECRET, "a.b.c"), Err(message) if message == "Invalid uploadRef format.")
    );
    assert!(
      matches!(verify_upload_ref_with_secret(TEST_SECRET, ".x"), Err(message) if message == "Invalid uploadRef format.")
    );

    // A secret mismatch is a signature failure, not a format failure.
    assert!(
      matches!(verify_upload_ref_with_secret("other-secret", &signed), Err(message) if message == "Invalid uploadRef signature.")
    );

    // Expired.
    let expired = UploadRefPayload {
      expires_at: now_ms().saturating_sub(1_000),
      ..payload.clone()
    };
    let signed_expired = match sign_upload_ref_with_secret(TEST_SECRET, &expired) {
      Ok(signed) => signed,
      Err(message) => panic!("sign failed: {message}"),
    };
    assert!(
      matches!(verify_upload_ref_with_secret(TEST_SECRET, &signed_expired), Err(message) if message == "uploadRef has expired.")
    );

    // A maxBytes over the cap fails the strict payload check.
    let oversized = UploadRefPayload {
      max_bytes: PARSE_UPLOAD_MAX_BYTES.saturating_add(1),
      ..payload
    };
    let signed_oversized = match sign_upload_ref_with_secret(TEST_SECRET, &oversized) {
      Ok(signed) => signed,
      Err(message) => panic!("sign failed: {message}"),
    };
    assert!(
      matches!(verify_upload_ref_with_secret(TEST_SECRET, &signed_oversized), Err(message) if message == "Invalid uploadRef format.")
    );
  }

  #[test]
  fn upload_ref_payload_serializes_in_the_signed_field_order() {
    // The signed bytes must match the original's JSON.stringify order:
    // v, driver, uploadId, teamId, objectPath, filename, contentType,
    // expiresAt, maxBytes.
    let payload = upload_ref_payload();
    let encoded = match sign_upload_ref_with_secret(TEST_SECRET, &payload) {
      Ok(signed) => signed,
      Err(message) => panic!("sign failed: {message}"),
    };
    let encoded_payload = encoded.split('.').next().unwrap_or_default();
    let decoded = URL_SAFE_NO_PAD
      .decode(encoded_payload.as_bytes())
      .ok()
      .and_then(|bytes| String::from_utf8(bytes).ok())
      .unwrap_or_default();
    assert!(
      decoded.starts_with(r#"{"v":1,"driver":"local","uploadId":"#),
      "decoded payload: {decoded}"
    );
    assert!(
      decoded.contains(r#""teamId":"bypass""#),
      "decoded payload: {decoded}"
    );
    assert!(
      decoded.ends_with(r#""maxBytes":52428800}"#),
      "decoded payload: {decoded}"
    );
  }

  // ---- the local driver (service MemoryUploads) -----------------------------

  async fn prepare_memory_upload(
    uploads: &crate::service::MemoryUploads,
    upload_id: &str,
    team_id: &str,
    expires_at: i64,
    max_bytes: u64,
  ) -> std::sync::Arc<dyn UploadDriver> {
    let driver = uploads.driver();
    let prepared = driver
      .prepare_upload(PrepareUploadInput {
        upload_id: upload_id.to_string(),
        team_id: team_id.to_string(),
        object_path: format!("parse-uploads/{team_id}/{upload_id}/a.html"),
        filename: "a.html".to_string(),
        content_type: Some("text/html".to_string()),
        expires_at,
        max_bytes,
        upload_ref: "ref".to_string(),
        public_base_url: "https://api.example.test".to_string(),
      })
      .await;
    match prepared {
      PrepareUploadResult::Ok { target, commit } => {
        assert!(
          target
            .upload_url
            .contains(&format!("/v2/parse/upload/{upload_id}")),
          "{}",
          target.upload_url
        );
        if let Some(commit) = commit {
          commit();
        }
      }
      other => panic!("prepare failed: {other:?}"),
    }
    driver
  }

  #[tokio::test]
  async fn local_driver_prepare_receive_read_delete_flow() {
    let uploads = crate::service::MemoryUploads::new();
    let upload_id = Uuid::now_v7().to_string();
    let driver = prepare_memory_upload(
      &uploads,
      &upload_id,
      TEAM_ID,
      now_ms().saturating_add(60_000),
      1024,
    )
    .await;
    let stored = ModuleStoredUploadRef {
      upload_id: upload_id.clone(),
      team_id: TEAM_ID.to_string(),
      object_path: "parse-uploads/x/a.html".to_string(),
      max_bytes: 1024,
    };

    // Before any bytes arrive, read reports the original's message.
    assert!(
      matches!(driver.read(stored.clone()).await, Err(message) if message.contains("not available"))
    );

    assert_eq!(
      driver
        .receive_upload(DirectUploadInput {
          upload_id: upload_id.clone(),
          team_id: TEAM_ID.to_string(),
          body: b"<h1>ok</h1>".to_vec(),
        })
        .await,
      DirectUploadResult::Ok
    );
    assert_eq!(
      driver.read(stored.clone()).await.ok().unwrap_or_default(),
      b"<h1>ok</h1>".to_vec()
    );

    // A different team never sees the record.
    let wrong_team = ModuleStoredUploadRef {
      team_id: "other".to_string(),
      ..stored.clone()
    };
    assert!(
      matches!(driver.read(wrong_team).await, Err(message) if message.contains("not available"))
    );

    // The size cap answer.
    let small = ModuleStoredUploadRef {
      max_bytes: 4,
      ..stored.clone()
    };
    assert!(
      matches!(driver.read(small).await, Err(message) if message == "Uploaded file exceeds maximum size of 50MB.")
    );

    driver.delete(stored.clone()).await.ok().unwrap_or(());
    assert!(
      matches!(driver.read(stored.clone()).await, Err(message) if message.contains("not available"))
    );
    // Deleting a missing object is ignored.
    driver.delete(stored).await.ok().unwrap_or(());
  }

  #[tokio::test]
  async fn expired_records_are_reclaimed() {
    let uploads = crate::service::MemoryUploads::new();
    let upload_id = Uuid::now_v7().to_string();
    let driver = prepare_memory_upload(
      &uploads,
      &upload_id,
      TEAM_ID,
      now_ms().saturating_sub(1_000),
      1024,
    )
    .await;
    // An expired record answers the original's 404 on direct upload.
    let refusal = driver
      .receive_upload(DirectUploadInput {
        upload_id: upload_id.clone(),
        team_id: TEAM_ID.to_string(),
        body: b"x".to_vec(),
      })
      .await;
    assert!(matches!(
      &refusal,
      DirectUploadResult::Failed { status, code, error }
        if *status == 404 && code == "NOT_FOUND" && error == "Upload URL not found or expired."
    ));
    let stored = ModuleStoredUploadRef {
      upload_id,
      team_id: TEAM_ID.to_string(),
      object_path: String::new(),
      max_bytes: 1024,
    };
    // The next pass cleans the expired record out.
    assert!(matches!(driver.read(stored).await, Err(message) if message.contains("not available")));
  }

  #[tokio::test]
  async fn receive_rejects_unknown_uploads_and_oversized_bodies() {
    let uploads = crate::service::MemoryUploads::new();
    let driver = uploads.driver();
    let refusal = driver
      .receive_upload(DirectUploadInput {
        upload_id: "missing".to_string(),
        team_id: TEAM_ID.to_string(),
        body: b"x".to_vec(),
      })
      .await;
    assert!(matches!(
      &refusal,
      DirectUploadResult::Failed { status, code, .. }
        if *status == 404 && code == "NOT_FOUND"
    ));

    let upload_id = Uuid::now_v7().to_string();
    let driver = prepare_memory_upload(
      &uploads,
      &upload_id,
      TEAM_ID,
      now_ms().saturating_add(60_000),
      8,
    )
    .await;
    let refusal = driver
      .receive_upload(DirectUploadInput {
        upload_id,
        team_id: TEAM_ID.to_string(),
        body: b"0123456789".to_vec(),
      })
      .await;
    assert!(matches!(
      &refusal,
      DirectUploadResult::Failed { status, code, error }
        if *status == 400
          && code == "BAD_REQUEST"
          && error == "Uploaded file exceeds maximum size of 50MB."
    ));
  }

  // ---- the multipart path ---------------------------------------------------

  /// A minimal router that runs the multipart branch in isolation, the way
  /// the original's tests exercise the express app.
  async fn serve_multipart(
    app: Router,
    content_type: Option<&str>,
    body: Vec<u8>,
  ) -> (StatusCode, serde_json::Value) {
    let mut builder = axum::http::Request::builder()
      .method(axum::http::Method::POST)
      .uri("/");
    if let Some(content_type) = content_type {
      builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
    }
    let request = builder
      .body(axum::body::Body::from(body))
      .unwrap_or_else(|_| axum::http::Request::new(axum::body::Body::empty()));
    let response = match app.oneshot(request).await {
      Ok(response) => response,
      Err(never) => match never {},
    };
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
      .await
      .ok()
      .unwrap_or_default();
    let parsed = serde_json::from_slice(bytes.as_ref())
      .ok()
      .unwrap_or_default();
    (parts.status, parsed)
  }

  /// One multipart part: (field name, optional filename, optional content
  /// type, body bytes).
  type MultipartPart<'a> = (&'a str, Option<&'a str>, Option<&'a str>, &'a [u8]);

  fn multipart_body(boundary: &str, parts: &[MultipartPart<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, filename, content_type, data) in parts {
      body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
      match filename {
        Some(filename) => body.extend_from_slice(
          format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
        ),
        None => body.extend_from_slice(
          format!("Content-Disposition: form-data; name=\"{name}\"\r\n").as_bytes(),
        ),
      }
      if let Some(content_type) = content_type {
        body.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
      }
      body.extend_from_slice(b"\r\n");
      body.extend_from_slice(data);
      body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
  }

  async fn echo_multipart(multipart: axum::extract::Multipart) -> Result<Json<Value>, ApiError> {
    let (file, options) = parse_multipart(multipart, IMAGE_OCR_ENABLED).await?;
    Ok(Json(json!({
      "filename": file.filename,
      "contentType": file.content_type,
      "kind": file.kind.as_str(),
      "size": file.data.len(),
      "options": options,
    })))
  }

  #[tokio::test]
  async fn multipart_file_and_options_parse_like_the_middleware() {
    let app = Router::new().route("/", post(echo_multipart));
    let body = multipart_body(
      "XyZ123",
      &[
        (
          "file",
          Some("report.pdf"),
          Some("application/pdf"),
          b"%PDF-1.4 fake",
        ),
        ("options", None, None, b"{\"formats\":[\"markdown\"]}"),
      ],
    );
    let (status, parsed) =
      serve_multipart(app, Some("multipart/form-data; boundary=XyZ123"), body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parsed.get("filename"), Some(&json!("report.pdf")));
    assert_eq!(parsed.get("kind"), Some(&json!("pdf")));
    assert_eq!(parsed.get("size"), Some(&json!(13)));
    assert_eq!(
      parsed.get("options"),
      Some(&json!({ "formats": ["markdown"] }))
    );
  }

  #[tokio::test]
  async fn multipart_without_a_file_answers_the_missing_file_body() {
    let app = Router::new().route("/", post(echo_multipart));
    let body = multipart_body("XyZ123", &[("options", None, None, b"{}")]);
    let (status, parsed) =
      serve_multipart(app, Some("multipart/form-data; boundary=XyZ123"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
      parsed,
      json!({
        "success": false,
        "code": "BAD_REQUEST",
        "error": "Missing file upload. Send multipart/form-data with a 'file' field and optional 'options' JSON string.",
      })
    );
  }

  #[tokio::test]
  async fn multipart_unsupported_files_answer_the_extension_list() {
    let app = Router::new().route("/", post(echo_multipart));
    let body = multipart_body("XyZ123", &[("file", Some("movie.mp4"), None, b"junk")]);
    let (status, parsed) =
      serve_multipart(app, Some("multipart/form-data; boundary=XyZ123"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(parsed.get("code"), Some(&json!("UNSUPPORTED_FILE_TYPE")));
    assert_eq!(
      parsed.get("error"),
      Some(&json!(format!(
        "Unsupported upload type. Supported file extensions: {}",
        get_supported_parse_file_types(IMAGE_OCR_ENABLED)
      )))
    );
  }

  #[tokio::test]
  async fn multipart_second_file_is_an_unexpected_field() {
    // multer's `.single("file")` refuses a second file part.
    let app = Router::new().route("/", post(echo_multipart));
    let body = multipart_body(
      "XyZ123",
      &[
        ("file", Some("a.html"), None, b"<p>a</p>"),
        ("file", Some("b.html"), None, b"<p>b</p>"),
      ],
    );
    let (status, parsed) =
      serve_multipart(app, Some("multipart/form-data; boundary=XyZ123"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(parsed.get("error"), Some(&json!("Unexpected field")));

    // A file part under another name is refused too.
    let app = Router::new().route("/", post(echo_multipart));
    let body = multipart_body(
      "XyZ123",
      &[
        ("file", Some("a.html"), None, b"<p>a</p>"),
        ("file2", Some("b.html"), None, b"<p>b</p>"),
      ],
    );
    let (status, parsed) =
      serve_multipart(app, Some("multipart/form-data; boundary=XyZ123"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(parsed.get("error"), Some(&json!("Unexpected field")));
  }

  #[tokio::test]
  async fn multipart_options_must_be_a_json_object() {
    let app = Router::new().route("/", post(echo_multipart));
    let body = multipart_body(
      "XyZ123",
      &[
        ("file", Some("a.html"), None, b"<p>x</p>"),
        ("options", None, None, b"[1, 2]"),
      ],
    );
    let (status, parsed) =
      serve_multipart(app, Some("multipart/form-data; boundary=XyZ123"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
      parsed.get("error"),
      Some(&json!("The 'options' field must parse to a JSON object."))
    );

    let app = Router::new().route("/", post(echo_multipart));
    let body = multipart_body(
      "XyZ123",
      &[
        ("file", Some("a.html"), None, b"<p>x</p>"),
        ("options", None, None, b"{not json"),
      ],
    );
    let (status, parsed) =
      serve_multipart(app, Some("multipart/form-data; boundary=XyZ123"), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
      parsed.get("error"),
      Some(&json!(
        "Invalid JSON in the 'options' field. Provide a valid JSON string."
      ))
    );
  }

  #[test]
  fn validate_parse_options_rejects_raw_base64_and_bad_wait_for() {
    let raw_base64 = ScrapeOptions {
      formats: vec![Format::RawBase64],
      ..ScrapeOptions::default()
    };
    assert!(
      matches!(validate_parse_options(&raw_base64), Err(ApiError::BadRequest { message }) if message == "The rawBase64 format is not supported for parse uploads")
    );

    let long_wait = ScrapeOptions {
      wait_for: firecrawl_types::options::WaitFor::Milliseconds(6_000),
      timeout: Some(10_000),
      ..ScrapeOptions::default()
    };
    assert!(
      matches!(validate_parse_options(&long_wait), Err(ApiError::BadRequest { message }) if message == "waitFor must not exceed half of timeout")
    );

    assert!(validate_parse_options(&ScrapeOptions::default()).is_ok());
  }

  #[test]
  fn force_engine_maps_kinds_and_refuses_images() {
    assert!(matches!(
      get_parse_force_engine(UploadedFileKind::Pdf, false),
      Ok(Engine::Pdf)
    ));
    assert!(matches!(
      get_parse_force_engine(UploadedFileKind::Document, false),
      Ok(Engine::Document)
    ));
    assert!(matches!(
      get_parse_force_engine(UploadedFileKind::Html, false),
      Ok(Engine::Fetch)
    ));
    assert!(matches!(
      get_parse_force_engine(UploadedFileKind::Image, true),
      Ok(Engine::Image)
    ));
    let error = match get_parse_force_engine(UploadedFileKind::Image, false) {
      Err(ApiError::Coded { code, message, .. }) => (code, message),
      other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(error.0, "UNSUPPORTED_FILE_TYPE");
    assert!(error.1.contains("Supported file extensions: "));
  }

  // ---- S3-compatible hosted driver ----------------------------------------

  fn fixed_utc() -> DateTime<Utc> {
    use chrono::TimeZone as _;
    chrono::Utc
      .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
      .single()
      .unwrap_or_else(Utc::now)
  }

  fn s3_fixture_config(endpoint: Option<String>) -> S3UploadConfig {
    S3UploadConfig {
      bucket: "test-bucket".to_string(),
      region: "auto".to_string(),
      endpoint,
      access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
      secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
      session_token: None,
      url_ttl_seconds: 600,
      request_timeout_ms: 1_000,
      max_attempts: 3,
      retry_base_delay_ms: 1,
      allow_insecure_http: false,
    }
  }

  #[derive(Default)]
  struct MockS3State {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    requests: Mutex<Vec<MockS3Request>>,
    failures: Mutex<std::collections::VecDeque<MockS3Failure>>,
  }

  #[derive(Debug, Clone)]
  struct MockS3Request {
    method: String,
    path: String,
    authorization: Option<String>,
    body: Vec<u8>,
  }

  #[derive(Debug, Clone, Copy)]
  struct MockS3Failure {
    method: &'static str,
    status: u16,
    delay_ms: u64,
  }

  fn push_mock_failure(state: &MockS3State, method: &'static str, status: u16, delay_ms: u64) {
    state
      .failures
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .push_back(MockS3Failure {
        method,
        status,
        delay_ms,
      });
  }

  async fn mock_s3_handler(
    State(state): State<Arc<MockS3State>>,
    request: Request,
  ) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();
    let authorization = request
      .headers()
      .get("authorization")
      .and_then(|value| value.to_str().ok())
      .map(str::to_string);
    let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
      .await
      .map(|bytes| bytes.to_vec())
      .unwrap_or_default();
    state
      .requests
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .push(MockS3Request {
        method: method.clone(),
        path: path.clone(),
        authorization,
        body: body.clone(),
      });
    let failure = {
      let mut failures = state
        .failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
      match failures.front() {
        Some(front) if front.method == method => failures.pop_front(),
        _ => None,
      }
    };
    if let Some(failure) = failure {
      if failure.delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(failure.delay_ms)).await;
      }
      let status =
        StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
      return (status, "mock S3 failure").into_response();
    }
    let key = path
      .strip_prefix("/test-bucket/")
      .map(str::to_string)
      .unwrap_or_else(|| path.trim_start_matches('/').to_string());
    match method.as_str() {
      "PUT" => {
        state
          .objects
          .lock()
          .unwrap_or_else(|poisoned| poisoned.into_inner())
          .insert(key, body);
        StatusCode::OK.into_response()
      }
      "GET" => {
        let object = state
          .objects
          .lock()
          .unwrap_or_else(|poisoned| poisoned.into_inner())
          .get(&key)
          .cloned();
        match object {
          Some(bytes) => (StatusCode::OK, bytes).into_response(),
          None => StatusCode::NOT_FOUND.into_response(),
        }
      }
      "DELETE" => {
        state
          .objects
          .lock()
          .unwrap_or_else(|poisoned| poisoned.into_inner())
          .remove(&key);
        StatusCode::NO_CONTENT.into_response()
      }
      _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
  }

  async fn spawn_mock_s3()
  -> Result<(String, Arc<MockS3State>, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let state = Arc::new(MockS3State::default());
    let app = Router::new()
      .fallback(mock_s3_handler)
      .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let handle = tokio::spawn(async move {
      let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://{address}"), state, handle))
  }

  fn s3_test_object(upload_id: &str, max_bytes: u64) -> StoredUploadRef {
    StoredUploadRef {
      upload_id: upload_id.to_string(),
      team_id: TEAM_ID.to_string(),
      object_path: format!("parse-uploads/bypass/{upload_id}/a.html"),
      max_bytes,
    }
  }

  #[test]
  fn s3_sigv4_matches_botocore_reference_vectors() -> Result<(), String> {
    // Expected values were generated independently with botocore 1.44.22
    // (S3SigV4QueryAuth and SigV4Auth) for the fixed timestamp below.
    let config = s3_fixture_config(Some("http://127.0.0.1:19000".to_string()));
    let location = config
      .object_location("parse-uploads/bypass/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3/hosted.html")?;
    assert_eq!(
      location.base_url,
      "http://127.0.0.1:19000/test-bucket/parse-uploads/bypass/0193a2b0-8f6c-7cc7-8c47-b5e7f4a1d2b3/hosted.html"
    );
    assert_eq!(location.host, "127.0.0.1:19000");
    let now = fixed_utc();
    let presigned = s3_presigned_query(
      &config,
      "PUT",
      &location.host,
      &location.canonical_uri,
      now,
      600,
    );
    assert_eq!(
      presigned,
      "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20260102%2Fauto%2Fs3%2Faws4_request&X-Amz-Date=20260102T030405Z&X-Amz-Expires=600&X-Amz-SignedHeaders=host&X-Amz-Signature=f8f1103610a406e2f0e22efec98182604b5637971c2d609cbe244cb9ad3b0a93"
    );

    let get = s3_sign_headers(
      &config,
      "GET",
      &location.host,
      &location.canonical_uri,
      now,
      S3_EMPTY_PAYLOAD_SHA256,
    );
    assert_eq!(get.amz_date, "20260102T030405Z");
    assert_eq!(
      get.authorization,
      "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260102/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=838b04125b35027cc6123d3815228ac7b6bc606063677dc3f3e70241403c6e8d"
    );

    let put_hash = sha256_hex(b"hello s3");
    let put = s3_sign_headers(
      &config,
      "PUT",
      &location.host,
      &location.canonical_uri,
      now,
      &put_hash,
    );
    assert_eq!(
      put.authorization,
      "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260102/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=466fc97dfc7f6e5c06089c85c3cf555a429f5451858abeea5e383200cbe6f43d"
    );

    let delete = s3_sign_headers(
      &config,
      "DELETE",
      &location.host,
      &location.canonical_uri,
      now,
      S3_EMPTY_PAYLOAD_SHA256,
    );
    assert_eq!(
      delete.authorization,
      "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260102/auto/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=ab1a55006383e689d3eaf7c6026634d00242df8eb5dc4f458ee88edd834cb07e"
    );

    let mut token_config = config;
    token_config.session_token = Some("FwoGZXIvYXdzEBYaDKtesttoken".to_string());
    let token_query = s3_presigned_query(
      &token_config,
      "PUT",
      &location.host,
      &location.canonical_uri,
      now,
      600,
    );
    assert_eq!(
      token_query,
      "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20260102%2Fauto%2Fs3%2Faws4_request&X-Amz-Date=20260102T030405Z&X-Amz-Expires=600&X-Amz-Security-Token=FwoGZXIvYXdzEBYaDKtesttoken&X-Amz-SignedHeaders=host&X-Amz-Signature=42c10452e20037bf561dc29a6f2b5050e221797a2a40789094bb99a6662afa60"
    );
    Ok(())
  }

  #[tokio::test]
  async fn s3_prepare_builds_presigned_put_targets_and_bounds_expiry()
  -> Result<(), Box<dyn std::error::Error>> {
    let mut config = s3_fixture_config(Some("http://127.0.0.1:19000".to_string()));
    config.url_ttl_seconds = 30;
    let driver = S3UploadDriver::new(config.clone())?;
    let object = StoredUploadRef {
      upload_id: "u1".to_string(),
      team_id: TEAM_ID.to_string(),
      object_path: "parse-uploads/bypass/u1/a b.html".to_string(),
      max_bytes: PARSE_UPLOAD_MAX_BYTES,
    };
    let target = driver
      .prepare(&object, Some("text/html"), now_ms().saturating_add(60_000))
      .await
      .map_err(std::io::Error::other)?;
    assert_eq!(target.method, "PUT");
    assert_eq!(
      target.headers.get("Content-Type").map(String::as_str),
      Some("text/html")
    );
    assert!(target.fields.is_none());
    assert!(
      target
        .url
        .starts_with("http://127.0.0.1:19000/test-bucket/parse-uploads/bypass/u1/a%20b.html?")
    );
    assert!(target.url.contains("X-Amz-Expires=30&"));
    assert!(target.url.contains("X-Amz-SignedHeaders=host"));
    assert!(target.url.contains("X-Amz-Signature="));

    // The presigned lifetime never exceeds the uploadRef expiry.
    config.url_ttl_seconds = 600;
    let driver = S3UploadDriver::new(config)?;
    let short = driver
      .prepare(&object, None, now_ms().saturating_add(1_000))
      .await
      .map_err(std::io::Error::other)?;
    assert!(short.url.contains("X-Amz-Expires=1&"));
    assert_eq!(
      short.headers.get("Content-Type").map(String::as_str),
      Some("application/octet-stream")
    );
    let expired = driver
      .prepare(&object, None, now_ms().saturating_sub(1_000))
      .await;
    assert!(matches!(expired, Err(message) if message == "Upload URL has already expired."));

    let aws = S3UploadDriver::new(S3UploadConfig {
      endpoint: None,
      region: "us-east-1".to_string(),
      ..s3_fixture_config(None)
    })?;
    let aws_target = aws
      .prepare(&object, None, now_ms().saturating_add(60_000))
      .await
      .map_err(std::io::Error::other)?;
    assert!(aws_target.url.starts_with(
      "https://test-bucket.s3.us-east-1.amazonaws.com/parse-uploads/bypass/u1/a%20b.html?"
    ));
    Ok(())
  }

  #[test]
  fn s3_config_lookup_requires_credentials_and_validates_bounds() {
    let missing = S3UploadConfig::from_lookup(|_: &str| None::<String>);
    assert!(matches!(missing, Err(message) if message.contains("PARSE_UPLOAD_S3_BUCKET")));

    let complete = |name: &str| match name {
      "PARSE_UPLOAD_S3_BUCKET" => Some(" bucket ".to_string()),
      "PARSE_UPLOAD_S3_ACCESS_KEY_ID" => Some("key".to_string()),
      "PARSE_UPLOAD_S3_SECRET_ACCESS_KEY" => Some("secret".to_string()),
      _ => None,
    };
    let config = S3UploadConfig::from_lookup(complete)
      .ok()
      .unwrap_or_else(|| s3_fixture_config(None));
    assert_eq!(config.bucket, "bucket");
    assert_eq!(config.region, "us-east-1");
    assert_eq!(config.url_ttl_seconds, 600);
    assert_eq!(config.request_timeout_ms, 3_000);
    assert_eq!(config.max_attempts, 3);
    assert_eq!(config.retry_base_delay_ms, 100);
    assert!(config.endpoint.is_none());

    let custom = |name: &str| match name {
      "PARSE_UPLOAD_S3_BUCKET" => Some("bucket".to_string()),
      "PARSE_UPLOAD_S3_REGION" => Some("auto".to_string()),
      "PARSE_UPLOAD_S3_ENDPOINT" => Some("https://account.r2.cloudflarestorage.com".to_string()),
      "PARSE_UPLOAD_S3_ACCESS_KEY_ID" => Some("key".to_string()),
      "PARSE_UPLOAD_S3_SECRET_ACCESS_KEY" => Some("secret".to_string()),
      "PARSE_UPLOAD_S3_URL_TTL_SECONDS" => Some("120".to_string()),
      "PARSE_UPLOAD_S3_REQUEST_TIMEOUT_MS" => Some("1500".to_string()),
      "PARSE_UPLOAD_S3_MAX_ATTEMPTS" => Some("4".to_string()),
      "PARSE_UPLOAD_S3_RETRY_BASE_DELAY_MS" => Some("25".to_string()),
      _ => None,
    };
    let config = S3UploadConfig::from_lookup(custom)
      .ok()
      .unwrap_or_else(|| s3_fixture_config(None));
    assert_eq!(config.region, "auto");
    assert_eq!(
      config.endpoint.as_deref(),
      Some("https://account.r2.cloudflarestorage.com")
    );
    assert_eq!(config.url_ttl_seconds, 120);
    assert_eq!(config.request_timeout_ms, 1500);
    assert_eq!(config.max_attempts, 4);
    assert_eq!(config.retry_base_delay_ms, 25);

    let mut bad = s3_fixture_config(None);
    bad.max_attempts = 6;
    assert!(bad.validate().is_err());
    bad.max_attempts = 3;
    bad.url_ttl_seconds = 0;
    assert!(bad.validate().is_err());
    bad.url_ttl_seconds = 600;
    bad.endpoint = Some("ftp://example.com".to_string());
    assert!(bad.validate().is_err());
    bad.endpoint = Some("http://user:pass@example.com".to_string());
    assert!(bad.validate().is_err());
    bad.endpoint = Some("https://example.com?x=1".to_string());
    assert!(bad.validate().is_err());

    let debug = format!("{:?}", s3_fixture_config(None));
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains("wJalrXUtnFEMI"));
  }

  #[test]
  fn s3_config_rejects_invalid_bucket_region_and_non_loopback_http() {
    let mut config = s3_fixture_config(None);
    for bucket in [
      "",
      "ab",
      "Bucket",
      "bucket_name",
      "bucket/path",
      "-bucket",
      "bucket-",
      "bucket..name",
      "bucket?x",
      "bucket@evil",
    ] {
      config.bucket = bucket.to_string();
      assert!(
        config.validate().is_err(),
        "bucket {bucket:?} should be rejected"
      );
    }
    config.bucket = "valid-bucket.name".to_string();
    assert!(config.validate().is_ok());
    for region in [
      "",
      "US-EAST-1",
      "us_east_1",
      "us@evil",
      "-us-east-1",
      "us-east-1-",
    ] {
      config.region = region.to_string();
      assert!(
        config.validate().is_err(),
        "region {region:?} should be rejected"
      );
    }
    config.region = "us-east-1".to_string();
    assert!(config.validate().is_ok());

    config.endpoint = Some("http://minio.example.com:9000".to_string());
    let error = config.validate().expect_err("plaintext non-loopback http");
    assert!(error.contains("PARSE_UPLOAD_S3_ALLOW_INSECURE"), "{error}");
    config.allow_insecure_http = true;
    assert!(config.validate().is_ok());
    config.allow_insecure_http = false;
    for loopback in [
      "http://127.0.0.1:9000",
      "http://localhost:9000",
      "http://[::1]:9000",
    ] {
      config.endpoint = Some(loopback.to_string());
      assert!(config.validate().is_ok(), "{loopback} should be allowed");
    }
    config.endpoint = Some("https://minio.example.com".to_string());
    assert!(config.validate().is_ok());

    let lookup = |name: &str| match name {
      "PARSE_UPLOAD_S3_BUCKET" => Some("bucket".to_string()),
      "PARSE_UPLOAD_S3_ACCESS_KEY_ID" => Some("key".to_string()),
      "PARSE_UPLOAD_S3_SECRET_ACCESS_KEY" => Some("secret".to_string()),
      "PARSE_UPLOAD_S3_ENDPOINT" => Some("http://minio.example.com".to_string()),
      "PARSE_UPLOAD_S3_ALLOW_INSECURE" => Some("true".to_string()),
      _ => None,
    };
    let config = S3UploadConfig::from_lookup(lookup).expect("explicit opt-in accepted");
    assert!(config.allow_insecure_http);
    let bad_bool = |name: &str| match name {
      "PARSE_UPLOAD_S3_ALLOW_INSECURE" => Some("maybe".to_string()),
      _ => lookup(name),
    };
    let error = S3UploadConfig::from_lookup(bad_bool).expect_err("bad boolean");
    assert!(error.contains("PARSE_UPLOAD_S3_ALLOW_INSECURE"));
  }

  #[test]
  fn upload_storage_error_names_an_unregistered_driver() {
    let mut config = Config::from_env();
    config.parse_upload_storage_driver = Some("missing-driver".to_string());
    let error = upload_storage_error(&config).expect("unregistered driver error");
    assert!(error.contains("missing-driver"), "{error}");
    config.parse_upload_storage_driver = Some("local".to_string());
    assert!(upload_storage_error(&config).is_none());
  }

  #[test]
  fn upload_target_and_parse_upload_debug_redact_secrets_and_bytes() {
    let target = UploadTarget {
      url: "https://bucket.s3.amazonaws.com/key?X-Amz-Signature=deadbeef&X-Amz-Security-Token=session-secret".to_string(),
      method: "PUT".to_string(),
      headers: std::collections::BTreeMap::from([(
        "Authorization".to_string(),
        "Bearer header-secret".to_string(),
      )]),
      fields: Some(std::collections::BTreeMap::from([(
        "policy".to_string(),
        "form-secret".to_string(),
      )])),
    };
    let debug = format!("{target:?}");
    assert!(!debug.contains("deadbeef"), "{debug}");
    assert!(!debug.contains("session-secret"), "{debug}");
    assert!(!debug.contains("header-secret"), "{debug}");
    assert!(!debug.contains("form-secret"), "{debug}");
    assert!(debug.contains("Authorization"), "{debug}");
    assert!(debug.contains("policy"), "{debug}");
    assert!(debug.contains("redacted"), "{debug}");

    let upload = ParseUpload {
      file: UploadedFile {
        filename: "secret.pdf".to_string(),
        content_type: Some("application/pdf".to_string()),
        kind: UploadedFileKind::Pdf,
        data: b"secret-file-bytes".to_vec(),
      },
      options: serde_json::json!({"formats": ["markdown"]}),
      cleanup: None,
    };
    let debug = format!("{upload:?}");
    assert!(!debug.contains("secret-file-bytes"), "{debug}");
    assert!(debug.contains("secret.pdf"), "{debug}");
    assert!(debug.contains("file.bytes: 17"), "{debug}");
  }

  #[tokio::test]
  async fn s3_driver_read_retries_bounds_and_reports_missing_objects()
  -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, state, server) = spawn_mock_s3().await?;
    let driver = S3UploadDriver::new(s3_fixture_config(Some(endpoint)))?;
    let object = s3_test_object("read-1", 1024);
    state
      .objects
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .insert(object.object_path.clone(), b"<html>ok</html>".to_vec());
    push_mock_failure(&state, "GET", 503, 0);
    push_mock_failure(&state, "GET", 500, 0);
    let bytes = driver.read(&object).await.map_err(std::io::Error::other)?;
    assert_eq!(bytes, b"<html>ok</html>".to_vec());
    {
      let requests = state
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
      assert_eq!(requests.len(), 3);
      for request in requests.iter() {
        assert_eq!(request.method, "GET");
        assert_eq!(
          request.path,
          "/test-bucket/parse-uploads/bypass/read-1/a.html"
        );
        assert!(request.authorization.as_deref().is_some_and(|value| {
          value.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/")
        }));
      }
    }

    // Non-retryable statuses surface immediately without extra attempts.
    push_mock_failure(&state, "GET", 403, 0);
    let denied = driver.read(&object).await;
    assert!(matches!(denied, Err(message) if message.contains("HTTP 403")));
    assert_eq!(
      state
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len(),
      4
    );

    // The byte bound is enforced while reading the response.
    let small = StoredUploadRef {
      max_bytes: 4,
      ..object.clone()
    };
    let oversized = driver.read(&small).await;
    assert!(
      matches!(oversized, Err(message) if message == "Uploaded file exceeds maximum size of 50MB.")
    );

    let missing = s3_test_object("read-missing", 1024);
    let not_found = driver.read(&missing).await;
    assert!(
      matches!(not_found, Err(message) if message == "Uploaded file is not available. Upload the file before parsing.")
    );
    server.abort();
    Ok(())
  }

  #[tokio::test]
  async fn s3_driver_delete_retries_and_treats_missing_objects_as_success()
  -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, state, server) = spawn_mock_s3().await?;
    let driver = S3UploadDriver::new(s3_fixture_config(Some(endpoint)))?;
    let object = s3_test_object("delete-1", 1024);
    state
      .objects
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .insert(object.object_path.clone(), b"bytes".to_vec());
    push_mock_failure(&state, "DELETE", 500, 0);
    driver
      .delete(&object)
      .await
      .map_err(std::io::Error::other)?;
    assert_eq!(
      state
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len(),
      2
    );
    assert!(
      !state
        .objects
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains_key(&object.object_path)
    );

    // A 404 for a missing object is an idempotent success.
    push_mock_failure(&state, "DELETE", 404, 0);
    driver
      .delete(&object)
      .await
      .map_err(std::io::Error::other)?;
    // A normal delete of an already missing object is also a success.
    driver
      .delete(&object)
      .await
      .map_err(std::io::Error::other)?;

    push_mock_failure(&state, "DELETE", 403, 0);
    let before = state
      .requests
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .len();
    let denied = driver.delete(&object).await;
    assert!(matches!(denied, Err(message) if message.contains("HTTP 403")));
    assert_eq!(
      state
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len(),
      before.saturating_add(1)
    );
    server.abort();
    Ok(())
  }

  #[tokio::test]
  async fn s3_driver_put_retries_and_surfaces_failures() -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, state, server) = spawn_mock_s3().await?;
    let driver = S3UploadDriver::new(s3_fixture_config(Some(endpoint)))?;
    let object = s3_test_object("put-1", 1024);
    push_mock_failure(&state, "PUT", 503, 0);
    let Some(future) = driver.receive(&object, b"payload") else {
      return Err("S3 driver did not expose a direct upload handler".into());
    };
    future.await.map_err(std::io::Error::other)?;
    assert_eq!(
      state
        .objects
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&object.object_path),
      Some(&b"payload".to_vec())
    );
    {
      let requests = state
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
      assert_eq!(requests.len(), 2);
      assert_eq!(
        requests.first().map(|request| request.body.clone()),
        Some(b"payload".to_vec())
      );
      assert!(
        requests
          .first()
          .and_then(|request| request.authorization.as_deref())
          .is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256 Credential="))
      );
    }

    push_mock_failure(&state, "PUT", 403, 0);
    let Some(future) = driver.receive(&object, b"payload") else {
      return Err("S3 driver did not expose a direct upload handler".into());
    };
    let denied = future.await;
    assert!(matches!(denied, Err(message) if message.contains("HTTP 403")));

    // Oversized direct uploads fail before making a request.
    let before = state
      .requests
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .len();
    let small = StoredUploadRef {
      max_bytes: 4,
      ..object
    };
    let Some(future) = driver.receive(&small, b"payload") else {
      return Err("S3 driver did not expose a direct upload handler".into());
    };
    let oversized = future.await;
    assert!(
      matches!(oversized, Err(message) if message == "Uploaded file exceeds maximum size of 50MB.")
    );
    assert_eq!(
      state
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len(),
      before
    );
    server.abort();
    Ok(())
  }

  struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

  impl Drop for DropFlag {
    fn drop(&mut self) {
      self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
  }

  #[tokio::test]
  async fn storage_deadline_cancels_and_drops_in_flight_driver_future() {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&dropped);
    let future: UploadFuture<'static, ()> = Box::pin(async move {
      let _guard = DropFlag(flag);
      std::future::pending::<Result<(), String>>().await
    });
    let result = storage_result_with_deadline(future, std::time::Duration::from_millis(20)).await;
    assert!(matches!(result, Err(message) if message == "Upload storage timed out."));
    assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
  }

  #[tokio::test]
  async fn s3_driver_request_timeout_cancels_and_allows_retry()
  -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, state, server) = spawn_mock_s3().await?;
    let mut config = s3_fixture_config(Some(endpoint));
    config.request_timeout_ms = 80;
    config.max_attempts = 1;
    let driver = S3UploadDriver::new(config.clone())?;
    let object = s3_test_object("timeout-1", 1024);
    push_mock_failure(&state, "GET", 200, 1_500);
    let started = std::time::Instant::now();
    let timed_out = driver.read(&object).await;
    assert!(timed_out.is_err());
    assert!(started.elapsed() < std::time::Duration::from_millis(1_200));

    // After the cancelled attempt, a later request succeeds normally. A fresh
    // client avoids reusing the connection the cancelled request occupied.
    state
      .objects
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .insert(
        object.object_path.clone(),
        b"<html>after timeout</html>".to_vec(),
      );
    let retry_driver = S3UploadDriver::new(config)?;
    let bytes = retry_driver
      .read(&object)
      .await
      .map_err(std::io::Error::other)?;
    assert_eq!(bytes, b"<html>after timeout</html>".to_vec());
    server.abort();
    Ok(())
  }

  struct DummyDriver;

  impl ParseUploadDriver for DummyDriver {
    fn prepare<'a>(
      &'a self,
      _object: &'a StoredUploadRef,
      _content_type: Option<&'a str>,
      _expires_at_ms: i64,
    ) -> UploadFuture<'a, UploadTarget> {
      Box::pin(async { Err("dummy".to_string()) })
    }
    fn read<'a>(&'a self, _object: &'a StoredUploadRef) -> UploadFuture<'a, Vec<u8>> {
      Box::pin(async { Err("dummy".to_string()) })
    }
    fn delete<'a>(&'a self, _object: &'a StoredUploadRef) -> UploadFuture<'a, ()> {
      Box::pin(async { Err("dummy".to_string()) })
    }
  }

  #[test]
  fn upload_driver_registry_rejects_invalid_and_duplicate_names() {
    assert_eq!(
      install_parse_upload_driver("Bad Name", Box::new(DummyDriver)),
      Err("invalid external upload storage name")
    );
    assert_eq!(
      install_parse_upload_driver("local", Box::new(DummyDriver)),
      Err("invalid external upload storage name")
    );
    assert!(install_parse_upload_driver("unit-fixture", Box::new(DummyDriver)).is_ok());
    assert_eq!(
      install_parse_upload_driver("unit-fixture", Box::new(DummyDriver)),
      Err("external upload storage already registered")
    );
    let mut config = Config::from_env();
    config.parse_upload_storage_driver = Some("unit-fixture".to_string());
    assert!(external_driver(&config).is_some());
    assert!(upload_storage_configured(&config));
    config.parse_upload_storage_driver = Some("unregistered-fixture".to_string());
    assert!(external_driver(&config).is_none());
    assert!(!upload_storage_configured(&config));
    config.parse_upload_storage_driver = Some("local".to_string());
    assert!(external_driver(&config).is_none());
    assert!(upload_storage_configured(&config));
    assert!(!DummyDriver.supports_direct_upload());
    let object = StoredUploadRef {
      upload_id: String::new(),
      team_id: String::new(),
      object_path: String::new(),
      max_bytes: 0,
    };
    assert!(DummyDriver.receive(&object, b"").is_none());
  }
}
