//! The plain-HTTP fetch engine, ported from
//! `apps/api/src/scraper/scrapeURL/engines/fetch/index.ts`.

use encoding_rs::Encoding;
use serde_json::json;

use crate::meta::ScrapeMeta;
use firecrawl_types::ScrapeFailure;
use firecrawl_types::net::GuardedSendError;

pub const META_CHARSET_PRESCAN_BYTES: usize = 1024;

/// `UTF16_META_CHARSET_LABELS`: labels the prescan normalizes to utf8.
const UTF16_META_CHARSET_LABELS: &[&str] = &[
  "utf-16",
  "utf-16le",
  "utf-16be",
  "ucs-2",
  "unicode",
  "csunicode",
  "iso-10646-ucs-2",
  "unicodefffe",
  "unicodefeff",
];

/// Where a detected charset came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharsetSource {
  Header,
  Meta,
}

/// Result of decoding a response body, ported from `DecodedHtmlResult`.
#[derive(Debug, Clone)]
pub struct DecodedHtml {
  pub text: String,
  pub charset: Option<(String, CharsetSource)>,
}

fn normalize_meta_charset(charset: &str) -> String {
  if UTF16_META_CHARSET_LABELS.contains(&charset.to_ascii_lowercase().as_str()) {
    "utf8".to_string()
  } else {
    charset.to_string()
  }
}

/// `HEADER_CHARSET_RE`: charset in a Content-Type header value.
fn header_charset(content_type: &str) -> Option<String> {
  let lower = content_type.to_ascii_lowercase();
  let mut rest = lower.as_str();
  let mut found = None;
  while let Some(idx) = rest.find("charset") {
    // Saturating/`get` forms of the original's offset math: every offset
    // below is find-derived and in-bounds, so saturation never kicks in.
    let after = rest
      .get(idx.saturating_add("charset".len())..)
      .unwrap_or_default();
    let after = after.trim_start_matches([' ', '\t']);
    if let Some(stripped) = after.strip_prefix('=') {
      let mut value = stripped.trim_start_matches([' ', '\t']);
      value = value.strip_prefix('"').unwrap_or(value);
      value = value.strip_prefix('\'').unwrap_or(value);
      let end = value
        .find([';', '"', '\'', ' ', '\t'])
        .unwrap_or(value.len());
      found = Some(value[..end].trim().to_string());
      break;
    }
    rest = after;
  }
  found
}

const fn is_ascii_alpha(code: u8) -> bool {
  code.is_ascii_alphabetic()
}

const fn is_ascii_whitespace(code: u8) -> bool {
  matches!(code, 0x20 | 0x09 | 0x0a | 0x0c | 0x0d)
}

const fn is_tag_name_terminator(code: u8) -> bool {
  is_ascii_whitespace(code) || matches!(code, 0x2f | 0x3e | 0x3c)
}

/// `extractCharsetFromMetaAttrs`: pulls a charset declaration out of a tag's
/// attribute soup.
fn extract_charset_from_meta_attrs(attrs: &[u8]) -> Option<String> {
  let mut http_equiv: Option<String> = None;
  let mut content: Option<String> = None;

  let attrs = String::from_utf8_lossy(attrs);
  let mut rest = attrs.as_ref();
  while let Some(equals_idx) = rest.find('=') {
    let name = rest[..equals_idx]
      .trim_end()
      .rsplit([' ', '\t', '/'])
      .next();
    if let Some(name) = name.filter(|name| !name.is_empty()) {
      let after = rest
        .get(equals_idx.saturating_add(1)..)
        .unwrap_or_default()
        .trim_start_matches([' ', '\t']);
      let value = if let Some(stripped) = after.strip_prefix('"') {
        let end = stripped.find('"').unwrap_or(stripped.len());
        &after[1..end.saturating_add(1).min(after.len())]
      } else if let Some(stripped) = after.strip_prefix('\'') {
        let end = stripped.find('\'').unwrap_or(stripped.len());
        &after[1..end.saturating_add(1).min(after.len())]
      } else {
        let end = after
          .find([' ', '\t', '/', '>', '<', '='])
          .unwrap_or(after.len());
        &after[..end]
      };
      let raw_len = value.len();
      let value = value.trim().to_string();

      match name.to_ascii_lowercase().as_str() {
        "charset" if !value.is_empty() => return Some(normalize_meta_charset(&value)),
        "http-equiv" if http_equiv.is_none() => http_equiv = Some(value),
        "content" if content.is_none() => content = Some(value),
        _ => {}
      }

      // Skip past the value.
      let consumed = attrs
        .len()
        .saturating_sub(after.len())
        .saturating_add(raw_len)
        .saturating_add(1);
      rest = &attrs[consumed.min(attrs.len())..];
    } else {
      rest = rest.get(equals_idx.saturating_add(1)..).unwrap_or_default();
    }
  }

  if http_equiv
    .as_deref()
    .is_some_and(|v| v.eq_ignore_ascii_case("content-type"))
    && let Some(content) = content
    && let Some(charset) = header_charset(&content)
  {
    return Some(normalize_meta_charset(&charset));
  }
  None
}

/// `extractMetaCharset`: the WHATWG prescan, ported byte-for-byte from the
/// original (which itself follows the HTML spec's prescan algorithm). The
/// index arithmetic below mirrors the spec steps; every offset is derived
/// from a `position()`/bounds-checked loop variable, so the saturating/`get`
/// forms behave exactly like the original's plain slicing.
fn extract_meta_charset(buf: &[u8]) -> Option<String> {
  let prescan_len = buf.len().min(META_CHARSET_PRESCAN_BYTES);
  let prescan = buf.get(..prescan_len).unwrap_or_default();
  let mut i = 0usize;

  while let Some(offset) = prescan
    .get(i..)
    .and_then(|rest| rest.iter().position(|&b| b == b'<'))
  {
    let lt = i.saturating_add(offset);

    if prescan
      .get(lt..)
      .is_some_and(|rest| rest.starts_with(b"<!--"))
    {
      let Some(comment_end) = prescan
        .get(lt.saturating_add(2)..)
        .and_then(|rest| rest.windows(3).position(|w| w == b"-->"))
      else {
        break;
      };
      i = lt
        .saturating_add(2)
        .saturating_add(comment_end)
        .saturating_add(3);
      continue;
    }

    let next = prescan
      .get(lt.saturating_add(1))
      .copied()
      .unwrap_or_default();
    if matches!(next, 0x2f | 0x21 | 0x3f) {
      let Some(gt) = prescan
        .get(lt.saturating_add(2)..)
        .and_then(|rest| rest.iter().position(|&b| b == b'>'))
      else {
        break;
      };
      i = lt.saturating_add(2).saturating_add(gt).saturating_add(1);
      continue;
    }

    if !is_ascii_alpha(next) {
      i = lt.saturating_add(1);
      continue;
    }

    let mut name_end = lt.saturating_add(2);
    while name_end < prescan_len
      && prescan
        .get(name_end)
        .is_some_and(|&byte| !is_tag_name_terminator(byte))
    {
      name_end = name_end.saturating_add(1);
    }
    let tag_name = String::from_utf8_lossy(
      prescan
        .get(lt.saturating_add(1)..name_end)
        .unwrap_or_default(),
    )
    .to_ascii_lowercase();

    let mut pos = name_end;
    let mut closed = false;
    let mut aborted_at_lt = false;
    let mut in_quote = 0u8;
    let mut expect_attr_value = false;

    while pos < prescan_len {
      let ch = prescan.get(pos).copied().unwrap_or_default();
      if in_quote != 0 {
        if ch == in_quote {
          in_quote = 0;
        }
      } else if expect_attr_value && (ch == 0x22 || ch == 0x27) {
        in_quote = ch;
        expect_attr_value = false;
      } else if ch == 0x3e {
        closed = true;
        break;
      } else if ch == 0x3c {
        aborted_at_lt = true;
        break;
      } else if ch == 0x3d {
        expect_attr_value = true;
      } else if !is_ascii_whitespace(ch) {
        expect_attr_value = false;
      }
      pos = pos.saturating_add(1);
    }

    if aborted_at_lt {
      i = pos;
      continue;
    }
    if !closed {
      break;
    }

    if tag_name == "meta" {
      let raw_attrs = prescan.get(name_end..pos).unwrap_or_default();
      let raw_attrs = raw_attrs.strip_suffix(b"/").unwrap_or(raw_attrs);
      if let Some(charset) = extract_charset_from_meta_attrs(raw_attrs) {
        return Some(charset);
      }
    }

    i = pos.saturating_add(1);
  }

  None
}

fn decode_with(buf: &[u8], label: &str) -> Option<String> {
  let encoding = Encoding::for_label(label.as_bytes())?;
  let (text, _encoding, _had_errors) = encoding.decode(buf);
  Some(text.into_owned())
}

/// `decodeHtmlBuffer`: decode a response body using the Content-Type header
/// charset, the HTML meta prescan, or utf-8 in that order.
pub fn decode_html_buffer(buf: &[u8], content_type: Option<&str>) -> DecodedHtml {
  let header = content_type.and_then(header_charset);

  if let Some(header) = header {
    if let Some(text) = decode_with(buf, &header) {
      return DecodedHtml {
        text,
        charset: Some((header, CharsetSource::Header)),
      };
    }
    // Invalid/unsupported header charset: fall through to the meta prescan.
    if let Some(meta) = extract_meta_charset(buf)
      && !meta.eq_ignore_ascii_case(&header)
      && let Some(text) = decode_with(buf, &meta)
    {
      return DecodedHtml {
        text,
        charset: Some((meta, CharsetSource::Meta)),
      };
    }
    return DecodedHtml {
      text: String::from_utf8_lossy(buf).into_owned(),
      charset: Some((header, CharsetSource::Header)),
    };
  }

  if let Some(meta) = extract_meta_charset(buf) {
    if let Some(text) = decode_with(buf, &meta) {
      return DecodedHtml {
        text,
        charset: Some((meta, CharsetSource::Meta)),
      };
    }
    return DecodedHtml {
      text: String::from_utf8_lossy(buf).into_owned(),
      charset: Some((meta, CharsetSource::Meta)),
    };
  }

  DecodedHtml {
    text: String::from_utf8_lossy(buf).into_owned(),
    charset: None,
  }
}

/// What a fetch produced, the fetch-engine subset of `EngineScrapeResult`.
#[derive(Debug, Clone)]
pub struct FetchedPage {
  pub etag: Option<String>,
  pub url: String,
  pub html: String,
  pub status_code: i32,
  pub content_type: Option<String>,
  pub charset: Option<String>,
  /// The undecoded body, for the `rawBase64` format.
  pub body: Option<bytes::Bytes>,
}

/// The fetch-engine subset of `specialtyScrapeCheck` from
/// `apps/api/src/scraper/scrapeURL/engines/utils/specialtyHandler.ts`:
/// classify the response's content type, handing documents and PDFs to
/// their parser engines via `AddFeature` and rejecting unsupported
/// binaries. The fire-engine handoff, GCS downloads and magic-byte
/// sniffing are cloud-only and are not part of this port.
pub fn specialty_scrape_check(content_type: Option<&str>) -> Result<(), ScrapeFailure> {
  specialty_scrape_check_with_image(content_type, false)
}

fn specialty_scrape_check_with_image(
  content_type: Option<&str>,
  enabled: bool,
) -> Result<(), ScrapeFailure> {
  let Some(content_type) = content_type else {
    tracing::warn!("Failed to check contentType -- was not present in headers");
    return Ok(());
  };

  // Documents take precedence over PDFs, exactly like the original.
  if crate::formats::document_extension_from_content_type(Some(content_type)).is_some() {
    return Err(ScrapeFailure::AddFeature {
      feature_flags: vec![crate::meta::FeatureFlag::Document.as_str().to_string()],
    });
  }

  if content_type == "application/pdf" || content_type.starts_with("application/pdf;") {
    return Err(ScrapeFailure::AddFeature {
      feature_flags: vec![crate::meta::FeatureFlag::Pdf.as_str().to_string()],
    });
  }
  if enabled && crate::formats::image_extension_from_content_type(Some(content_type)).is_some() {
    return Err(ScrapeFailure::AddFeature {
      feature_flags: vec![crate::meta::FeatureFlag::Image.as_str().to_string()],
    });
  }

  const UNSUPPORTED_BINARY_PREFIXES: &[&str] = &[
    "image/",
    "video/",
    "audio/",
    "application/zip",
    "application/x-tar",
    "application/x-rar",
    "application/x-7z",
    "application/wasm",
    "application/x-executable",
    "application/x-sharedlib",
    "application/java-archive",
  ];
  if UNSUPPORTED_BINARY_PREFIXES
    .iter()
    .any(|prefix| content_type.starts_with(prefix))
  {
    return Err(ScrapeFailure::unsupported_file(content_type));
  }

  Ok(())
}

/// `scrapeURLWithFetch`: GET the URL, following redirects, with the request's
/// custom headers and timeout. When the meta carries a loaded mock
/// (`useMock`), the recorded response is served instead — the fetch engine's
/// mock branch — and a live fetch is recorded for playback when
/// `FIRECRAWL_SAVE_MOCKS` is enabled.
pub async fn scrape_url_with_fetch(meta: &ScrapeMeta) -> Result<FetchedPage, ScrapeFailure> {
  let url = meta.rewritten_url_or_url();

  // The fetch engine's mock branch (`meta.mock !== null`): the recordings
  // matching `url;GET`, time-sorted, replay in recording order through the
  // tracked index.
  if let Some(mock) = meta.mock.as_ref() {
    let request_id = crate::mock::make_request_type_id(url, "GET");
    let result = match mock.lock() {
      Ok(mut state) => crate::mock::take_mock_response(&mut state, &request_id),
      Err(poisoned) => {
        tracing::warn!(%poisoned, "Mock state lock poisoned");
        Err("Failed to mock request -- no mock targets found.".to_string())
      }
    };
    let result = result.map_err(|message| ScrapeFailure::Unknown { inner: message })?;
    let page = FetchedPage {
      etag: None,
      url: result.url.clone().unwrap_or_else(|| url.to_string()),
      html: result.body,
      status_code: result.status as i32,
      content_type: result.headers.content_type(),
      charset: None,
      body: None,
    };
    specialty_scrape_check_with_image(page.content_type.as_deref(), meta.image_ocr_for_url)?;
    return Ok(page);
  }

  let mut request = meta
    .http_client()
    .get(url)
    .await
    .map_err(|inner| ScrapeFailure::Unknown { inner })?;
  for (name, value) in meta.options.headers.iter().flatten() {
    request = request.header(name, value);
  }
  if let Some(timeout) = meta.options.timeout {
    request = request.timeout(std::time::Duration::from_millis(timeout));
  }

  let response = request
    .send()
    .await
    .map_err(|error| classify_fetch_error(&error, meta))?;

  let status_code = response.status().as_u16() as i32;
  let final_url = response.url().to_string();
  let etag = response
    .headers()
    .get(reqwest::header::ETAG)
    .and_then(|v| v.to_str().ok())
    .map(str::to_string);
  let content_type = response
    .headers()
    .get(reqwest::header::CONTENT_TYPE)
    .and_then(|value| value.to_str().ok())
    .map(str::to_string);
  // The full header list, captured like the original's `[...x.headers]` for
  // the mock recording.
  let header_pairs: Vec<(String, String)> = response
    .headers()
    .iter()
    .map(|(name, value)| {
      (
        name.as_str().to_string(),
        value.to_str().unwrap_or_default().to_string(),
      )
    })
    .collect();
  let buf = if meta.options.has_format("rawBase64") {
    let limit = crate::pdf::PDF_DOWNLOAD_MAX_FILE_SIZE;
    let too_large =
      || ScrapeFailure::unsupported_file(&crate::download::file_size_limit_reason(limit));
    if response.content_length().is_some_and(|n| n > limit) {
      return Err(too_large());
    }
    let mut response = response;
    let mut bytes = bytes::BytesMut::new();
    while let Some(chunk) = response
      .chunk()
      .await
      .map_err(|e| classify_fetch_error(&GuardedSendError::from(e), meta))?
    {
      if bytes.len().saturating_add(chunk.len()) as u64 > limit {
        return Err(too_large());
      }
      bytes.extend_from_slice(&chunk);
    }
    bytes.freeze()
  } else {
    response
      .bytes()
      .await
      .map_err(|error| classify_fetch_error(&GuardedSendError::from(error), meta))?
  };
  if meta.options.only_raw_base64() {
    return Ok(FetchedPage {
      etag,
      url: final_url,
      html: String::new(),
      status_code,
      content_type,
      charset: None,
      body: Some(buf),
    });
  }

  let decoded = decode_html_buffer(&buf, content_type.as_deref());

  // `if (meta.mock === null) await saveMock(mockOptions, response)` —
  // recording runs on every live fetch and is gated on
  // `FIRECRAWL_SAVE_MOCKS` inside `saveMock`, exactly like the original.
  save_fetch_recording(url, &final_url, &decoded.text, status_code, &header_pairs);

  specialty_scrape_check_with_image(content_type.as_deref(), meta.image_ocr_for_url)?;

  Ok(FetchedPage {
    etag,
    url: final_url,
    html: decoded.text,
    status_code,
    content_type,
    charset: decoded.charset.map(|(charset, _)| charset),
    body: meta.options.has_format("rawBase64").then_some(buf),
  })
}

/// The fetch engine's `saveMock(mockOptions, response)`: the request
/// descriptor (`url`, `method: "GET"` and the irrelevant retry knobs the
/// original fills in) next to the decoded response, header pairs included.
fn save_fetch_recording(
  requested_url: &str,
  final_url: &str,
  body: &str,
  status_code: i32,
  headers: &[(String, String)],
) {
  let options = json!({
    "url": requested_url,
    "method": "GET",
    "ignoreResponse": false,
    "ignoreFailure": false,
    "tryCount": 1,
  });
  let result = json!({
    "url": final_url,
    "body": body,
    "status": status_code,
    "headers": headers,
  });
  crate::mock::save_mock(&options, &result);
}

/// Map transport failures onto the original's error taxonomy: TLS certificate
/// failures become `SSLError`, DNS failures become `DNSResolutionError`, and
/// anything else stays an engine error.
fn classify_fetch_error(error: &GuardedSendError, meta: &ScrapeMeta) -> ScrapeFailure {
  let causes = error.causes();
  let lowered = causes.to_ascii_lowercase();
  // The guard refuses inside DNS resolution or while following a redirect,
  // which is not a DNS failure.
  if error.is_refused() || causes.contains(firecrawl_types::net::INSECURE_CONNECTION) {
    let inner = if causes.is_empty() {
      error.to_string()
    } else {
      causes
    };
    return ScrapeFailure::Unknown { inner };
  }
  if lowered.contains("dns") || lowered.contains("resolve") || lowered.contains("lookup") {
    let hostname = url::Url::parse(meta.rewritten_url_or_url())
      .ok()
      .and_then(|parsed| parsed.host_str().map(str::to_string))
      .unwrap_or_default();
    return ScrapeFailure::DnsResolution { hostname };
  }
  if lowered.contains("tls") || lowered.contains("certificate") || lowered.contains("rustls") {
    return ScrapeFailure::ssl(
      meta.options.skip_tls_verification,
      meta.internal.zero_data_retention_active(),
    );
  }
  if lowered.contains("too many open files")
    || lowered.contains("cannot assign requested address")
    || lowered.contains("no buffer space")
  {
    return ScrapeFailure::CapacityExceeded;
  }
  if error.is_timeout() {
    return ScrapeFailure::Timeout { processing: None };
  }
  if error.is_connect() || error.is_body() {
    return ScrapeFailure::UpstreamConnection;
  }
  ScrapeFailure::Unknown {
    inner: if causes.is_empty() {
      error.to_string()
    } else {
      format!("{error}: {causes}")
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn decodes_utf8_without_charset() {
    let decoded = decode_html_buffer(b"<html><body>hello</body></html>", None);
    assert_eq!(decoded.text, "<html><body>hello</body></html>");
    assert!(decoded.charset.is_none());
  }

  #[test]
  fn header_charset_wins() {
    let decoded = decode_html_buffer(b"caf\xc3\xa9", Some("text/html; charset=utf-8"));
    assert_eq!(decoded.text, "café");
    assert_eq!(
      decoded.charset.as_ref().map(|(c, s)| (c.as_str(), *s)),
      Some(("utf-8", CharsetSource::Header))
    );
  }

  #[test]
  fn meta_charset_used_when_header_missing() {
    let html = b"<html><head><meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>";
    let decoded = decode_html_buffer(html, Some("text/html"));
    assert!(decoded.text.contains("café"));
    assert_eq!(
      decoded.charset.as_ref().map(|(c, _)| c.as_str()),
      Some("windows-1252")
    );
  }

  #[test]
  fn meta_charset_via_content_type_attrs() {
    let html = b"<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=iso-8859-1\"></head><body>caf\xe9</body></html>";
    let decoded = decode_html_buffer(html, None);
    assert!(decoded.text.contains("café"));
  }

  #[test]
  fn unknown_header_charset_falls_back_to_meta() {
    let html = b"<html><head><meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>";
    let decoded = decode_html_buffer(html, Some("text/html; charset=bogus-label"));
    assert!(decoded.text.contains("café"));
  }

  #[test]
  fn utf16_labels_normalize_to_utf8() {
    let decoded = decode_html_buffer(
      "<html><head><meta charset=\"UTF-16\"></head></html>".as_bytes(),
      None,
    );
    assert_eq!(
      decoded.charset.as_ref().map(|(c, _)| c.as_str()),
      Some("utf8")
    );
  }

  // ---- specialtyScrapeCheck, the fetch-engine subset of ------------------
  // engines/utils/specialtyHandler.ts --------------------------------------

  #[test]
  fn specialty_check_hands_documents_to_the_document_engine() {
    for content_type in [
      "application/msword; charset=utf-8",
      "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
      "text/csv",
    ] {
      assert!(
        matches!(specialty_scrape_check(Some(content_type)), Err(ScrapeFailure::AddFeature { feature_flags })
          if feature_flags == ["document"]),
        "content type {content_type} should add the document feature"
      );
    }
  }

  #[test]
  fn specialty_check_hands_pdfs_to_the_pdf_engine() {
    assert!(matches!(
      specialty_scrape_check(Some("application/pdf")),
      Err(ScrapeFailure::AddFeature { feature_flags }) if feature_flags == ["pdf"]
    ));
    assert!(matches!(
      specialty_scrape_check(Some("application/pdf; charset=utf-8")),
      Err(ScrapeFailure::AddFeature { feature_flags }) if feature_flags == ["pdf"]
    ));
  }

  #[test]
  fn specialty_check_rejects_unsupported_binaries() {
    for content_type in [
      "image/png",
      "image/webp; charset=binary",
      "video/mp4",
      "audio/ogg",
      "application/zip",
      "application/x-tar",
      "application/x-rar",
      "application/x-7z",
      "application/wasm",
      "application/x-executable",
      "application/x-sharedlib",
      "application/java-archive",
    ] {
      assert!(
        matches!(specialty_scrape_check(Some(content_type)), Err(ScrapeFailure::UnsupportedFile { reason, .. })
          if reason == content_type),
        "content type {content_type} should be unsupported"
      );
    }
  }

  #[test]
  fn specialty_check_passes_html_and_missing_content_type() {
    assert!(specialty_scrape_check(Some("text/html; charset=utf-8")).is_ok());
    assert!(specialty_scrape_check(Some("application/json")).is_ok());
    assert!(specialty_scrape_check(Some("text/plain")).is_ok());
    assert!(specialty_scrape_check(None).is_ok());
  }

  /// A tiny HTTP proxy for fetch-engine redirect tests: records each request
  /// line and answers with the scripted responses in order.
  async fn fetch_test_proxy(
    responses: Vec<&'static str>,
  ) -> (
    u16,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
  ) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind proxy");
    let port = listener.local_addr().expect("proxy address").port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&seen);
    let task = tokio::spawn(async move {
      let mut remaining = responses.into_iter();
      loop {
        let Ok((mut stream, _)) = listener.accept().await else {
          break;
        };
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
          let Ok(read) = stream.read(&mut buffer).await else {
            break;
          };
          if read == 0 {
            break;
          }
          request.extend_from_slice(&buffer[..read]);
          if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
          }
        }
        if request.is_empty() {
          continue;
        }
        let head = String::from_utf8_lossy(&request);
        let line = head.lines().next().unwrap_or_default().to_string();
        recorded
          .lock()
          .unwrap_or_else(|poison| poison.into_inner())
          .push(line);
        let response = remaining.next().unwrap_or(
          "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
      }
    });
    (port, seen, task)
  }

  fn proxied_fetch_meta(port: u16, id: &str) -> ScrapeMeta {
    use crate::internal::InternalOptions;
    use firecrawl_types::{Config, ScrapeOptions};

    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config.proxy_server = Some(format!("http://127.0.0.1:{port}"));
    config.proxy_username = None;
    config.proxy_password = None;
    ScrapeMeta::new_with_config(
      id.to_string(),
      "http://localhost:9/start".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
      &config,
    )
  }

  #[tokio::test]
  async fn proxied_fetch_refuses_metadata_redirect_before_second_request() {
    let (port, seen, task) = fetch_test_proxy(vec![
      "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
    ])
    .await;
    let meta = proxied_fetch_meta(port, "proxy-redirect-metadata");
    let failure = scrape_url_with_fetch(&meta)
      .await
      .expect_err("metadata redirect must be refused");
    assert!(
      matches!(&failure, ScrapeFailure::Unknown { inner } if inner.contains(firecrawl_types::net::INSECURE_CONNECTION)),
      "unexpected failure: {failure:?}"
    );
    let requests = seen
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .clone();
    assert_eq!(
      requests.len(),
      1,
      "the redirect target must not be requested: {requests:?}"
    );
    task.abort();
  }

  #[tokio::test]
  async fn proxied_fetch_follows_safe_redirect() {
    let (port, seen, task) = fetch_test_proxy(vec![
      "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world",
    ])
    .await;
    let meta = proxied_fetch_meta(port, "proxy-redirect-safe");
    let page = scrape_url_with_fetch(&meta)
      .await
      .expect("safe redirect should be followed");
    assert_eq!(page.status_code, 200);
    assert_eq!(page.url, "http://localhost:9/final");
    assert_eq!(page.html, "hello world");
    let requests = seen
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .clone();
    assert_eq!(
      requests.len(),
      2,
      "both hops should reach the proxy: {requests:?}"
    );
    task.abort();
  }
}
