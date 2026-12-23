//! The CODE|JSON form stored in Firecrawl job failure reasons, ported from
//! `apps/api/src/lib/error-serde.ts`: subclass-specific fields, a registry of
//! the original error classes, unknown/future codes, nested causes, and the
//! 90 KiB queue reason limit with shortening.

use serde_json::{Map, Value};
use std::borrow::Cow;

use crate::error::{
  ErrorCode, ScrapeFailure, ScrapeRetryLimitReason, ScrapeRetryStats, TimeoutProcessing,
};

const MAX_BYTES: usize = 90 * 1024;
const SHORTENED_LENGTH: usize = 4096;
const UNKNOWN_CODE: &str = "UNKNOWN_ERROR";

/// A transportable error class registered for wire dispatch, mirroring
/// `coreErrors` in `lib/error-serde.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisteredErrorClass {
  pub name: &'static str,
  pub codes: &'static [&'static str],
}

/// Every class the pinned `coreErrors` registry carries and this port can
/// rebuild. `class_for_code` dispatches a decoded code to one of these.
pub const REGISTERED_ERROR_CLASSES: &[RegisteredErrorClass] = &[
  RegisteredErrorClass {
    name: "ExchangeRefusedError",
    codes: &[
      "THIRD_PARTY_DATA_NOT_FOUND",
      "THIRD_PARTY_DATA_UNSUPPORTED_URL",
      "THIRD_PARTY_DATA_NOT_ENABLED",
      "THIRD_PARTY_DATA_ENRICHMENT_NOT_ENABLED",
    ],
  },
  RegisteredErrorClass {
    name: "SiteRestrictionError",
    codes: &["SCRAPE_SITE_RESTRICTION_BLOCKED"],
  },
  RegisteredErrorClass {
    name: "ScrapeJobTimeoutError",
    codes: &["SCRAPE_TIMEOUT"],
  },
  RegisteredErrorClass {
    name: "MapTimeoutError",
    codes: &["MAP_TIMEOUT"],
  },
  RegisteredErrorClass {
    name: "UnknownError",
    codes: &["UNKNOWN_ERROR"],
  },
  RegisteredErrorClass {
    name: "NoEnginesLeftError",
    codes: &["SCRAPE_ALL_ENGINES_FAILED"],
  },
  RegisteredErrorClass {
    name: "SSLError",
    codes: &["SCRAPE_SSL_ERROR"],
  },
  RegisteredErrorClass {
    name: "SiteError",
    codes: &["SCRAPE_SITE_ERROR"],
  },
  RegisteredErrorClass {
    name: "ProxySelectionError",
    codes: &["SCRAPE_PROXY_SELECTION_ERROR"],
  },
  RegisteredErrorClass {
    name: "PDFPrefetchFailed",
    codes: &["SCRAPE_PDF_PREFETCH_FAILED"],
  },
  RegisteredErrorClass {
    name: "DocumentPrefetchFailed",
    codes: &["SCRAPE_DOCUMENT_PREFETCH_FAILED"],
  },
  RegisteredErrorClass {
    name: "ScrapeJobCancelledError",
    codes: &["SCRAPE_JOB_CANCELLED"],
  },
  RegisteredErrorClass {
    name: "ScrapeRetryLimitError",
    codes: &["SCRAPE_RETRY_LIMIT"],
  },
  RegisteredErrorClass {
    name: "ZDRViolationError",
    codes: &["SCRAPE_ZDR_VIOLATION_ERROR"],
  },
  RegisteredErrorClass {
    name: "DNSResolutionError",
    codes: &["SCRAPE_DNS_RESOLUTION_ERROR"],
  },
  RegisteredErrorClass {
    name: "PDFInsufficientTimeError",
    codes: &["SCRAPE_PDF_INSUFFICIENT_TIME_ERROR"],
  },
  RegisteredErrorClass {
    name: "PDFAntibotError",
    codes: &["SCRAPE_PDF_ANTIBOT_ERROR"],
  },
  RegisteredErrorClass {
    name: "PDFFetchProxyError",
    codes: &["SCRAPE_PDF_FETCH_PROXY_ERROR"],
  },
  RegisteredErrorClass {
    name: "PDFOCRRequiredError",
    codes: &["SCRAPE_PDF_OCR_REQUIRED"],
  },
  RegisteredErrorClass {
    name: "DocumentAntibotError",
    codes: &["SCRAPE_DOCUMENT_ANTIBOT_ERROR"],
  },
  RegisteredErrorClass {
    name: "DocumentFetchProxyError",
    codes: &["SCRAPE_DOCUMENT_FETCH_PROXY_ERROR"],
  },
  RegisteredErrorClass {
    name: "UnsupportedFileError",
    codes: &["SCRAPE_UNSUPPORTED_FILE_ERROR"],
  },
  RegisteredErrorClass {
    name: "MarkdownNotAvailableError",
    codes: &["SCRAPE_MARKDOWN_NOT_AVAILABLE"],
  },
  RegisteredErrorClass {
    name: "NoCachedDataError",
    codes: &["SCRAPE_NO_CACHED_DATA"],
  },
  RegisteredErrorClass {
    name: "LockdownMissError",
    codes: &["SCRAPE_LOCKDOWN_CACHE_MISS"],
  },
  RegisteredErrorClass {
    name: "ActionError",
    codes: &["SCRAPE_ACTION_ERROR"],
  },
  RegisteredErrorClass {
    name: "ActionsNotSupportedError",
    codes: &["SCRAPE_ACTIONS_NOT_SUPPORTED"],
  },
  RegisteredErrorClass {
    name: "AgentIndexOnlyError",
    codes: &["AGENT_INDEX_ONLY"],
  },
  RegisteredErrorClass {
    name: "RacedRedirectError",
    codes: &["SCRAPE_RACED_REDIRECT_ERROR"],
  },
  RegisteredErrorClass {
    name: "SitemapError",
    codes: &["SCRAPE_SITEMAP_ERROR"],
  },
  RegisteredErrorClass {
    name: "CrawlDenialError",
    codes: &["CRAWL_DENIAL"],
  },
  RegisteredErrorClass {
    name: "UnsupportedSiteError",
    codes: &["UNSUPPORTED_SITE"],
  },
  RegisteredErrorClass {
    name: "PromptInjectionDetectedError",
    codes: &["SCRAPE_PROMPT_INJECTION_DETECTED"],
  },
  RegisteredErrorClass {
    name: "PaywalledContentError",
    codes: &["SCRAPE_PAYWALLED_CONTENT"],
  },
  RegisteredErrorClass {
    name: "JsonExtractionContentTooLargeError",
    codes: &["SCRAPE_JSON_CONTENT_TOO_LARGE"],
  },
  RegisteredErrorClass {
    name: "LlmNotConfiguredError",
    codes: &["LLM_NOT_CONFIGURED"],
  },
  RegisteredErrorClass {
    name: "UsOnlyUnavailableError",
    codes: &["US_ONLY_UNAVAILABLE"],
  },
  RegisteredErrorClass {
    name: "SearchModeUnavailableError",
    codes: &["SEARCH_MODE_UNAVAILABLE"],
  },
  RegisteredErrorClass {
    name: "ReservedCapacityUnavailableError",
    codes: &["RESERVED_CAPACITY_UNAVAILABLE"],
  },
  RegisteredErrorClass {
    name: "MapFailedError",
    codes: &["MAP_FAILED"],
  },
  RegisteredErrorClass {
    name: "ConcurrencyQueueTimeoutError",
    codes: &["CONCURRENCY_QUEUE_TIMEOUT"],
  },
];

/// The registered class carrying `code`, if any (service registry dispatch).
pub fn class_for_code(code: &str) -> Option<&'static RegisteredErrorClass> {
  REGISTERED_ERROR_CLASSES
    .iter()
    .find(|class| class.codes.contains(&code))
}

/// Every code carried by a registered class, in registry order.
pub fn registered_codes() -> impl Iterator<Item = &'static str> {
  REGISTERED_ERROR_CLASSES
    .iter()
    .flat_map(|class| class.codes.iter().copied())
}

fn valid_code(code: &str) -> bool {
  !code.is_empty() && !code.contains('|') && !code.chars().any(char::is_whitespace)
}

fn shortened(text: &str) -> Cow<'_, str> {
  let mut units = 0usize;
  for (index, ch) in text.char_indices() {
    units = units.saturating_add(ch.len_utf16());
    if units > SHORTENED_LENGTH {
      return Cow::Owned(format!("{}... [truncated]", &text[..index]));
    }
  }
  Cow::Borrowed(text)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportedFailure {
  pub code: String,
  /// Extra fields are carried across versions, including unknown codes.
  pub payload: Map<String, Value>,
}

impl TransportedFailure {
  pub fn parse(reason: &str) -> Option<Self> {
    let (code, json) = reason.split_once('|')?;
    if !valid_code(code) {
      return None;
    }
    let payload: Map<String, Value> = serde_json::from_str(json).ok()?;
    payload.get("message")?.as_str()?;
    Some(Self {
      code: code.to_owned(),
      payload,
    })
  }

  pub fn for_message(code: &str, message: &str) -> Self {
    let payload = Map::from_iter([("message".to_owned(), Value::String(message.to_owned()))]);
    Self {
      code: code.to_owned(),
      payload,
    }
  }

  /// The registered class for this failure's code, if the code belongs to
  /// one. Future/unregistered codes have no class and stay plain payloads.
  pub fn class_name(&self) -> Option<&'static str> {
    class_for_code(&self.code).map(|class| class.name)
  }

  /// Attaches an arbitrary JSON cause (which may itself contain nested
  /// causes) to the payload, like `SitemapError`'s `cause` option.
  pub fn with_cause(mut self, cause: Value) -> Self {
    self.payload.insert("cause".to_owned(), cause);
    self
  }

  pub fn with_stack(mut self, stack: impl Into<String>) -> Self {
    self
      .payload
      .insert("stack".to_owned(), Value::String(stack.into()));
    self
  }

  pub fn cause(&self) -> Option<&Value> {
    self.payload.get("cause")
  }

  /// `serializeTransportableError` for a [`ScrapeFailure`]: writes the code
  /// and every subclass-specific field the original class's `serialize()`
  /// adds (`processing`, `reason`, `robotsBlockedUrl`, `fallbackList`,
  /// `skipTlsVerification`/`zeroDataRetention`, `errorCode`, `pageCount`,
  /// `minTimeout`, `hostname`, `feature`, `pdfType`, `contentType`, `stats`).
  pub fn from_failure(failure: &ScrapeFailure) -> Self {
    let code = failure
      .code()
      .unwrap_or(ErrorCode::UnknownError)
      .as_str()
      .to_owned();
    let mut payload = Map::new();
    payload.insert("message".to_owned(), Value::String(failure.message()));
    match failure {
      ScrapeFailure::Timeout {
        processing: Some(processing),
      } => {
        if let Ok(value) = serde_json::to_value(processing) {
          payload.insert("processing".to_owned(), value);
        }
      }
      ScrapeFailure::Ssl {
        skip_tls_verification,
        zero_data_retention,
        ..
      } => {
        payload.insert(
          "skipTlsVerification".to_owned(),
          Value::Bool(*skip_tls_verification),
        );
        payload.insert(
          "zeroDataRetention".to_owned(),
          Value::Bool(*zero_data_retention),
        );
      }
      ScrapeFailure::Site { error_code, .. } | ScrapeFailure::Action { error_code } => {
        payload.insert("errorCode".to_owned(), Value::String(error_code.clone()));
      }
      ScrapeFailure::UnsupportedFile { reason, .. } => {
        payload.insert("reason".to_owned(), Value::String(reason.clone()));
      }
      ScrapeFailure::MarkdownNotAvailable { message } => {
        if let Some(content_type) = content_type_from_markdown_message(message) {
          payload.insert("contentType".to_owned(), Value::String(content_type));
        }
      }
      ScrapeFailure::PdfInsufficientTime {
        page_count,
        min_timeout,
        ..
      } => {
        payload.insert("pageCount".to_owned(), Value::from(*page_count));
        payload.insert("minTimeout".to_owned(), Value::from(*min_timeout));
      }
      ScrapeFailure::DnsResolution { hostname } => {
        payload.insert("hostname".to_owned(), Value::String(hostname.clone()));
      }
      ScrapeFailure::ZdrViolation { feature } => {
        payload.insert("feature".to_owned(), Value::String(feature.clone()));
      }
      ScrapeFailure::PdfOcrRequired { pdf_kind } => {
        payload.insert("pdfType".to_owned(), Value::String(pdf_kind.clone()));
      }
      ScrapeFailure::CrawlDenial {
        reason,
        robots_blocked_url,
      } => {
        payload.insert("reason".to_owned(), Value::String(reason.clone()));
        payload.insert(
          "robotsBlockedUrl".to_owned(),
          robots_blocked_url
            .as_ref()
            .map_or(Value::Null, |url| Value::String(url.clone())),
        );
      }
      ScrapeFailure::NoEnginesLeft { engines } => {
        let list: Vec<Value> = if engines.is_empty() {
          Vec::new()
        } else {
          engines
            .split(", ")
            .map(|engine| Value::String(engine.to_owned()))
            .collect()
        };
        payload.insert("fallbackList".to_owned(), Value::Array(list));
      }
      ScrapeFailure::ScrapeRetryLimit { reason, stats } => {
        payload.insert(
          "reason".to_owned(),
          Value::String(reason.as_str().to_owned()),
        );
        if let Ok(value) = serde_json::to_value(stats) {
          payload.insert("stats".to_owned(), value);
        }
      }
      ScrapeFailure::Sitemap {
        cause: Some(cause), ..
      } => {
        payload.insert("cause".to_owned(), cause.clone());
      }
      _ => {}
    }
    Self { code, payload }
  }

  /// Service registry dispatch: rebuilds the typed [`ScrapeFailure`] for a
  /// registered code using the subclass-specific fields the original
  /// class's `deserialize()` reads. Returns `None` for future/unregistered
  /// codes or a payload missing a field its class requires, so callers can
  /// fall back to the plain transported failure.
  pub fn to_failure(&self) -> Option<ScrapeFailure> {
    let message = self.payload.get("message")?.as_str()?.to_owned();
    let failure = match self.code.as_str() {
      "SCRAPE_TIMEOUT" => ScrapeFailure::Timeout {
        processing: match self.payload.get("processing") {
          None | Some(Value::Null) => None,
          Some(value) => Some(serde_json::from_value::<TimeoutProcessing>(value.clone()).ok()?),
        },
      },
      "CONCURRENCY_QUEUE_TIMEOUT" => ScrapeFailure::ConcurrencyQueueTimeout,
      "UNKNOWN_ERROR" => ScrapeFailure::Unknown {
        inner: unknown_inner(&message),
      },
      "MAP_TIMEOUT" => ScrapeFailure::MapTimeout,
      "MAP_FAILED" => ScrapeFailure::MapFailed { message },
      "SCRAPE_RACED_REDIRECT_ERROR" => ScrapeFailure::RacedRedirect,
      "SCRAPE_SITEMAP_ERROR" => ScrapeFailure::Sitemap {
        message,
        cause: self.payload.get("cause").cloned(),
      },
      "CRAWL_DENIAL" => ScrapeFailure::CrawlDenial {
        reason: self.required_str("reason")?,
        robots_blocked_url: self
          .payload
          .get("robotsBlockedUrl")
          .and_then(Value::as_str)
          .map(str::to_owned),
      },
      "UNSUPPORTED_SITE" => ScrapeFailure::UnsupportedSite,
      "SCRAPE_MARKDOWN_NOT_AVAILABLE" => ScrapeFailure::MarkdownNotAvailable {
        message: markdown_not_available_message(
          self.payload.get("contentType").and_then(Value::as_str),
        ),
      },
      "SCRAPE_ACTIONS_NOT_SUPPORTED" => ScrapeFailure::ActionsNotSupported { message },
      "LLM_NOT_CONFIGURED" => ScrapeFailure::LlmNotConfigured { message },
      "US_ONLY_UNAVAILABLE" => ScrapeFailure::UsOnlyUnavailable { message },
      "SEARCH_MODE_UNAVAILABLE" => ScrapeFailure::SearchModeUnavailable {
        message: optional_message(
          message,
          "Search with this data retention mode is temporarily unavailable.",
        ),
      },
      "RESERVED_CAPACITY_UNAVAILABLE" => ScrapeFailure::ReservedCapacityUnavailable {
        message: optional_message(
          message,
          "PDF processing is unavailable for this team's configuration. Please retry later.",
        ),
      },
      "SCRAPE_ALL_ENGINES_FAILED" => {
        let list = self.payload.get("fallbackList")?.as_array()?;
        let engines: Vec<&str> = list
          .iter()
          .map(|engine| engine.as_str())
          .collect::<Option<Vec<_>>>()?;
        ScrapeFailure::NoEnginesLeft {
          engines: engines.join(", "),
        }
      }
      "SCRAPE_SSL_ERROR" => ScrapeFailure::ssl(
        self.required_bool("skipTlsVerification")?,
        self.required_bool("zeroDataRetention")?,
      ),
      "THIRD_PARTY_DATA_NOT_FOUND" => ScrapeFailure::ExchangeRefused {
        code: ErrorCode::ThirdPartyDataNotFound,
        message,
      },
      "THIRD_PARTY_DATA_UNSUPPORTED_URL" => ScrapeFailure::ExchangeRefused {
        code: ErrorCode::ThirdPartyDataUnsupportedUrl,
        message,
      },
      "THIRD_PARTY_DATA_NOT_ENABLED" => ScrapeFailure::ExchangeRefused {
        code: ErrorCode::ThirdPartyDataNotEnabled,
        message,
      },
      "THIRD_PARTY_DATA_ENRICHMENT_NOT_ENABLED" => ScrapeFailure::ExchangeRefused {
        code: ErrorCode::ThirdPartyDataEnrichmentNotEnabled,
        message,
      },
      "SCRAPE_SITE_ERROR" => ScrapeFailure::site(&self.required_str("errorCode")?),
      "SCRAPE_PROXY_SELECTION_ERROR" => ScrapeFailure::ProxySelection,
      "SCRAPE_SITE_RESTRICTION_BLOCKED" => ScrapeFailure::SiteRestriction,
      "SCRAPE_ACTION_ERROR" => ScrapeFailure::Action {
        error_code: self.required_str("errorCode")?,
      },
      "SCRAPE_UNSUPPORTED_FILE_ERROR" => {
        ScrapeFailure::unsupported_file(&self.required_str("reason")?)
      }
      "SCRAPE_PDF_ANTIBOT_ERROR" => ScrapeFailure::PdfAntibot,
      "SCRAPE_PDF_FETCH_PROXY_ERROR" => ScrapeFailure::PdfFetchProxy,
      "SCRAPE_PDF_INSUFFICIENT_TIME_ERROR" => ScrapeFailure::pdf_insufficient_time(
        self.required_u32("pageCount")?,
        self.required_u64("minTimeout")?,
      ),
      "SCRAPE_DNS_RESOLUTION_ERROR" => ScrapeFailure::DnsResolution {
        hostname: self.required_str("hostname")?,
      },
      "SCRAPE_NO_CACHED_DATA" => ScrapeFailure::NoCachedData,
      "SCRAPE_LOCKDOWN_CACHE_MISS" => ScrapeFailure::LockdownMiss,
      "SCRAPE_ZDR_VIOLATION_ERROR" => ScrapeFailure::ZdrViolation {
        feature: self.required_str("feature")?,
      },
      "SCRAPE_PDF_OCR_REQUIRED" => ScrapeFailure::PdfOcrRequired {
        pdf_kind: self.required_str("pdfType")?,
      },
      "SCRAPE_PDF_PREFETCH_FAILED" => ScrapeFailure::PdfPrefetchFailed,
      "SCRAPE_DOCUMENT_ANTIBOT_ERROR" => ScrapeFailure::DocumentAntibot,
      "SCRAPE_DOCUMENT_FETCH_PROXY_ERROR" => ScrapeFailure::DocumentFetchProxy,
      "SCRAPE_DOCUMENT_PREFETCH_FAILED" => ScrapeFailure::DocumentPrefetchFailed,
      "AGENT_INDEX_ONLY" => ScrapeFailure::AgentIndexOnly,
      "SCRAPE_PROMPT_INJECTION_DETECTED" => ScrapeFailure::PromptInjectionDetected {
        message: optional_message(
          message,
          "The scraped page content appears to contain a prompt injection attempt, so the scrape was aborted for safety.",
        ),
      },
      "SCRAPE_PAYWALLED_CONTENT" => ScrapeFailure::PaywalledContent {
        message: optional_message(
          message,
          "The page is marked as paywalled (schema.org isAccessibleForFree is false), so Safe Mode refused the scrape.",
        ),
      },
      "SCRAPE_JSON_CONTENT_TOO_LARGE" => ScrapeFailure::JsonContentTooLarge {
        message: optional_message(
          message,
          "The scraped page content is too large for JSON extraction, so extraction was aborted.",
        ),
      },
      "SCRAPE_JOB_CANCELLED" => ScrapeFailure::JobCancelled,
      "SCRAPE_RETRY_LIMIT" => {
        let reason = ScrapeRetryLimitReason::from_wire(&self.required_str("reason")?)?;
        let stats =
          serde_json::from_value::<ScrapeRetryStats>(self.payload.get("stats")?.clone()).ok()?;
        ScrapeFailure::ScrapeRetryLimit { reason, stats }
      }
      "BAD_REQUEST" => ScrapeFailure::BadRequest { message },
      _ => return None,
    };
    Some(failure)
  }

  fn required_str(&self, key: &str) -> Option<String> {
    self.payload.get(key)?.as_str().map(str::to_owned)
  }

  fn required_bool(&self, key: &str) -> Option<bool> {
    self.payload.get(key)?.as_bool()
  }

  fn required_u32(&self, key: &str) -> Option<u32> {
    u32::try_from(self.payload.get(key)?.as_u64()?).ok()
  }

  fn required_u64(&self, key: &str) -> Option<u64> {
    self.payload.get(key)?.as_u64()
  }

  /// Render a decodable reason that every queue backend can store whole.
  pub fn serialize(mut self) -> String {
    let render = |code: &str, fields: &Map<String, Value>| {
      let fields = serde_json::to_string(fields)
        .unwrap_or_else(|_| r#"{"message":"The thrown value could not be read"}"#.to_owned());
      format!("{code}|{fields}")
    };
    if valid_code(&self.code) && self.payload.get("message").is_some_and(Value::is_string) {
      let serialized = render(&self.code, &self.payload);
      if serialized.len() <= MAX_BYTES {
        return serialized;
      }
      for key in ["stack", "message"] {
        if let Some(Value::String(text)) = self.payload.get_mut(key) {
          *text = shortened(text).into_owned();
        }
        let serialized = render(&self.code, &self.payload);
        if serialized.len() <= MAX_BYTES {
          return serialized;
        }
      }
      self.payload.remove("cause");
      let serialized = render(&self.code, &self.payload);
      if serialized.len() <= MAX_BYTES {
        return serialized;
      }
      for value in self.payload.values_mut() {
        if let Value::String(text) = value {
          *text = shortened(text).into_owned();
        }
      }
      let serialized = render(&self.code, &self.payload);
      if serialized.len() <= MAX_BYTES {
        return serialized;
      }
    }
    let message = self
      .payload
      .get("message")
      .and_then(Value::as_str)
      .unwrap_or("The thrown value could not be read");
    let inner = shortened(message);
    let wrapped = format!(
      "An unexpected internal error occurred while processing your request. Error details: \"{inner}\". This is typically a temporary issue. Please try your request again. If the problem persists, contact support with your request ID and this error message for investigation."
    );
    let mut fallback = Self::for_message(UNKNOWN_CODE, &wrapped);
    if let Some(stack) = self.payload.get("stack").and_then(Value::as_str) {
      fallback
        .payload
        .insert("stack".into(), Value::String(shortened(stack).into_owned()));
    }
    render(&fallback.code, &fallback.payload)
  }
}

fn optional_message(message: String, default: &str) -> Option<String> {
  (message != default).then_some(message)
}

fn unknown_inner(message: &str) -> String {
  const PREFIX: &str =
    "An unexpected internal error occurred while processing your request. Error details: \"";
  const SUFFIX: &str = "\". This is typically a temporary issue. Please try your request again. If the problem persists, contact support with your request ID and this error message for investigation.";
  message
    .strip_prefix(PREFIX)
    .and_then(|rest| rest.strip_suffix(SUFFIX))
    .unwrap_or(message)
    .to_owned()
}

fn content_type_from_markdown_message(message: &str) -> Option<String> {
  let marker = "(received Content-Type: ";
  let start = message.find(marker)?.checked_add(marker.len())?;
  let rest = &message[start..];
  let end = rest.find(')')?;
  Some(rest[..end].to_owned())
}

fn markdown_not_available_message(content_type: Option<&str>) -> String {
  let received = content_type
    .map(|content_type| format!(" (received Content-Type: {content_type})"))
    .unwrap_or_default();
  format!(
    r#"The site did not publish Markdown directly{received}, and sourcePreference only allows "markdown-direct". Include "html-conversion" in sourcePreference to allow HTML-to-Markdown conversion as a fallback."#
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn queue_reason_keeps_unknown_codes_and_structured_causes() {
    let raw = r#"FUTURE|{"message":"value|message","cause":{"code":"provider"}} "#;
    let error = TransportedFailure::parse(raw).expect("valid error");
    assert_eq!(error.code, "FUTURE");
    assert_eq!(error.payload["cause"]["code"], "provider");
    assert_eq!(
      TransportedFailure::parse(&error.clone().serialize()),
      Some(error)
    );
    assert!(TransportedFailure::parse(r#"not a code|{"message":"plain"}"#).is_none());
  }

  #[test]
  fn broken_codes_fall_back_to_wrapped_unknown_error() {
    let wire = TransportedFailure::for_message("TWO WORDS", "Sitemap fetch failed").serialize();
    assert!(wire.starts_with("UNKNOWN_ERROR|"));
    let decoded = TransportedFailure::parse(&wire).expect("fallback parses");
    assert_eq!(decoded.code, "UNKNOWN_ERROR");
    assert_eq!(
      decoded.to_failure(),
      Some(ScrapeFailure::Unknown {
        inner: "Sitemap fetch failed".to_string()
      })
    );
    let oversized = TransportedFailure::for_message("SCRAPE_TIMEOUT", &"x".repeat(200_000))
      .with_stack("Error: slow\n    at worker")
      .serialize();
    assert!(oversized.len() <= MAX_BYTES);
    let decoded = TransportedFailure::parse(&oversized).expect("shortened error parses");
    assert_eq!(decoded.code, "SCRAPE_TIMEOUT");
    assert!(
      decoded.payload["message"]
        .as_str()
        .is_some_and(|message| message.len() <= 4096 + "... [truncated]".len())
    );
  }

  #[test]
  fn queue_reason_stays_intact_after_utf16_shortening_and_utf8_escaping() {
    let long = format!("{}😀{}", "x".repeat(4095), "\0".repeat(35000));
    let error = TransportedFailure::for_message("SCRAPE_TIMEOUT", &long);
    let wire = error.serialize();
    assert!(wire.len() <= MAX_BYTES);
    let decoded = TransportedFailure::parse(&wire).expect("valid error");
    assert_eq!(decoded.code, "SCRAPE_TIMEOUT");
    assert_eq!(
      decoded.payload["message"],
      format!("{}... [truncated]", "x".repeat(4095))
    );
  }

  #[test]
  fn future_codes_round_trip_plain_payloads_and_keep_nested_causes() {
    let cause = json!({
      "name": "Outer",
      "cause": { "name": "Inner", "code": "ECONNRESET", "detail": [1, 2, 3] }
    });
    let original = TransportedFailure::for_message("SCRAPE_FROM_ANOTHER_BUILD", "a | b")
      .with_cause(cause.clone())
      .with_stack("Error: a | b\n    at worker");
    let wire = original.clone().serialize();
    let decoded = TransportedFailure::parse(&wire).expect("future code parses");
    assert_eq!(decoded.code, "SCRAPE_FROM_ANOTHER_BUILD");
    assert_eq!(decoded.class_name(), None);
    assert_eq!(decoded.to_failure(), None);
    assert_eq!(decoded.cause(), Some(&cause));
    assert!(decoded.payload.get("detail").is_none()); // absent, not invented
    assert_eq!(decoded, original);
    assert_eq!(decoded.serialize(), wire);
  }

  #[test]
  fn every_registered_class_round_trips_with_its_subclass_fields() {
    let processing = TimeoutProcessing {
      state: crate::error::TimeoutProcessingState::ProcessingContinues,
      document_pages: Some(700),
      job_status: crate::error::JobProcessingStatus::Running,
      estimated_remaining_seconds: 840,
      retry_after_seconds: 600,
      may_exceed_processing_window: Some(true),
    };
    let stats = ScrapeRetryStats {
      total_attempts: 9,
      add_feature_attempts: 3,
      remove_feature_attempts: 2,
      pdf_antibot_attempts: 1,
      document_antibot_attempts: 1,
      pdf_fetch_proxy_attempts: 1,
      document_fetch_proxy_attempts: 1,
    };
    let samples: Vec<(ScrapeFailure, Vec<(&str, Value)>)> = vec![
      (
        ScrapeFailure::Timeout {
          processing: Some(processing.clone()),
        },
        vec![(
          "processing",
          json!({
            "state": "processing_continues",
            "documentPages": 700,
            "jobStatus": "running",
            "estimatedRemainingSeconds": 840,
            "retryAfterSeconds": 600,
            "mayExceedProcessingWindow": true
          }),
        )],
      ),
      (ScrapeFailure::ConcurrencyQueueTimeout, vec![]),
      (
        ScrapeFailure::Unknown {
          inner: "boom | \"quotes\"".to_string(),
        },
        vec![],
      ),
      (ScrapeFailure::MapTimeout, vec![]),
      (
        ScrapeFailure::MapFailed {
          message: "Map failed: no links".to_string(),
        },
        vec![],
      ),
      (ScrapeFailure::RacedRedirect, vec![]),
      (
        ScrapeFailure::Sitemap {
          message: "Sitemap fetch failed".to_string(),
          cause: None,
        },
        vec![],
      ),
      (
        ScrapeFailure::Sitemap {
          message: "Sitemap fetch failed".to_string(),
          cause: Some(json!({"status": 503, "body": "busy | later"})),
        },
        vec![("cause", json!({"status": 503, "body": "busy | later"}))],
      ),
      (
        ScrapeFailure::Sitemap {
          message: "Sitemap fetch failed".to_string(),
          cause: Some(json!(404)),
        },
        vec![("cause", json!(404))],
      ),
      (
        ScrapeFailure::CrawlDenial {
          reason: "Blocked by robots.txt".to_string(),
          robots_blocked_url: Some("https://example.com/private".to_string()),
        },
        vec![
          ("reason", json!("Blocked by robots.txt")),
          ("robotsBlockedUrl", json!("https://example.com/private")),
        ],
      ),
      (
        ScrapeFailure::CrawlDenial {
          reason: "URL is excluded".to_string(),
          robots_blocked_url: None,
        },
        vec![
          ("reason", json!("URL is excluded")),
          ("robotsBlockedUrl", json!(null)),
        ],
      ),
      (ScrapeFailure::UnsupportedSite, vec![]),
      (
        ScrapeFailure::MarkdownNotAvailable {
          message: markdown_not_available_message(Some("text/html; charset=utf-8")),
        },
        vec![("contentType", json!("text/html; charset=utf-8"))],
      ),
      (
        ScrapeFailure::ActionsNotSupported {
          message: "Actions are not supported".to_string(),
        },
        vec![],
      ),
      (
        ScrapeFailure::NoEnginesLeft {
          engines: "fetch, playwright".to_string(),
        },
        vec![("fallbackList", json!(["fetch", "playwright"]))],
      ),
      (
        ScrapeFailure::ssl(false, false),
        vec![
          ("skipTlsVerification", json!(false)),
          ("zeroDataRetention", json!(false)),
        ],
      ),
      (
        ScrapeFailure::ssl(true, true),
        vec![
          ("skipTlsVerification", json!(true)),
          ("zeroDataRetention", json!(true)),
        ],
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataNotFound,
          message: "no record".to_string(),
        },
        vec![],
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataUnsupportedUrl,
          message: "unsupported".to_string(),
        },
        vec![],
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataNotEnabled,
          message: "not enabled".to_string(),
        },
        vec![],
      ),
      (
        ScrapeFailure::ExchangeRefused {
          code: ErrorCode::ThirdPartyDataEnrichmentNotEnabled,
          message: "enrichment disabled".to_string(),
        },
        vec![],
      ),
      (
        ScrapeFailure::site("ERR_CONNECTION_RESET"),
        vec![("errorCode", json!("ERR_CONNECTION_RESET"))],
      ),
      (ScrapeFailure::ProxySelection, vec![]),
      (ScrapeFailure::SiteRestriction, vec![]),
      (
        ScrapeFailure::Action {
          error_code: "Element not found: #submit".to_string(),
        },
        vec![("errorCode", json!("Element not found: #submit"))],
      ),
      (
        ScrapeFailure::unsupported_file("application/zip"),
        vec![("reason", json!("application/zip"))],
      ),
      (ScrapeFailure::PdfAntibot, vec![]),
      (ScrapeFailure::PdfFetchProxy, vec![]),
      (
        ScrapeFailure::pdf_insufficient_time(412, 95_000),
        vec![("pageCount", json!(412)), ("minTimeout", json!(95_000))],
      ),
      (
        ScrapeFailure::DnsResolution {
          hostname: "nowhere.example".to_string(),
        },
        vec![("hostname", json!("nowhere.example"))],
      ),
      (ScrapeFailure::NoCachedData, vec![]),
      (ScrapeFailure::LockdownMiss, vec![]),
      (
        ScrapeFailure::ZdrViolation {
          feature: "screenshot".to_string(),
        },
        vec![("feature", json!("screenshot"))],
      ),
      (
        ScrapeFailure::PdfOcrRequired {
          pdf_kind: "scanned".to_string(),
        },
        vec![("pdfType", json!("scanned"))],
      ),
      (ScrapeFailure::PdfPrefetchFailed, vec![]),
      (ScrapeFailure::DocumentAntibot, vec![]),
      (ScrapeFailure::DocumentFetchProxy, vec![]),
      (ScrapeFailure::DocumentPrefetchFailed, vec![]),
      (ScrapeFailure::AgentIndexOnly, vec![]),
      (
        ScrapeFailure::PromptInjectionDetected { message: None },
        vec![],
      ),
      (ScrapeFailure::PaywalledContent { message: None }, vec![]),
      (ScrapeFailure::JsonContentTooLarge { message: None }, vec![]),
      (ScrapeFailure::JobCancelled, vec![]),
      (
        ScrapeFailure::ScrapeRetryLimit {
          reason: ScrapeRetryLimitReason::FeatureToggle,
          stats,
        },
        vec![
          ("reason", json!("feature_toggle")),
          (
            "stats",
            json!({
              "totalAttempts": 9,
              "addFeatureAttempts": 3,
              "removeFeatureAttempts": 2,
              "pdfAntibotAttempts": 1,
              "documentAntibotAttempts": 1,
              "pdfFetchProxyAttempts": 1,
              "documentFetchProxyAttempts": 1
            }),
          ),
        ],
      ),
      (
        ScrapeFailure::LlmNotConfigured {
          message: "No provider configured".to_string(),
        },
        vec![],
      ),
      (
        ScrapeFailure::UsOnlyUnavailable {
          message: "No US-based route".to_string(),
        },
        vec![],
      ),
      (
        ScrapeFailure::SearchModeUnavailable { message: None },
        vec![],
      ),
      (
        ScrapeFailure::ReservedCapacityUnavailable { message: None },
        vec![],
      ),
    ];

    let mut seen_codes = std::collections::BTreeSet::new();
    for (failure, own_fields) in &samples {
      let code = failure.code().expect("sample has a code").as_str();
      seen_codes.insert(code.to_string());
      let class = class_for_code(code).expect("code has a registered class");
      let transported = TransportedFailure::from_failure(failure);
      assert_eq!(transported.code, code);
      assert_eq!(transported.class_name(), Some(class.name));
      assert_eq!(transported.payload["message"], json!(failure.message()));
      for (field, expected) in own_fields {
        assert_eq!(
          transported.payload.get(*field),
          Some(expected),
          "{class:?} {code} field {field}"
        );
      }
      let wire = transported.clone().serialize();
      let decoded = TransportedFailure::parse(&wire).expect("serialized error parses");
      assert_eq!(decoded.class_name(), Some(class.name));
      let revived = decoded.to_failure().expect("registered class revives");
      assert_eq!(revived.code(), failure.code(), "{class:?} code");
      assert_eq!(revived.message(), failure.message(), "{class:?} message");
      assert_eq!(
        TransportedFailure::from_failure(&revived).serialize(),
        wire,
        "{class:?} reserializes byte-for-byte"
      );
      if !matches!(
        failure,
        ScrapeFailure::Timeout { .. } | ScrapeFailure::ScrapeRetryLimit { .. }
      ) {
        assert_eq!(&revived, failure, "{class:?} full value round-trip");
      }
    }
    let registry_codes: std::collections::BTreeSet<String> =
      registered_codes().map(str::to_string).collect();
    assert_eq!(seen_codes, registry_codes);
  }

  #[test]
  fn registered_deserialize_requires_its_subclass_fields() {
    let missing =
      TransportedFailure::parse(r#"CRAWL_DENIAL|{"message":"denied"}"#).expect("generic parse");
    assert_eq!(missing.to_failure(), None);
    let missing =
      TransportedFailure::parse(r#"SCRAPE_SSL_ERROR|{"message":"tls"}"#).expect("generic parse");
    assert_eq!(missing.to_failure(), None);
  }

  #[test]
  fn nested_cause_is_kept_when_it_fits_and_dropped_when_it_does_not() {
    let nested = json!({
      "name": "Outer",
      "cause": { "name": "Inner", "cause": { "code": "EPIPE" } }
    });
    let failure = ScrapeFailure::Sitemap {
      message: "Sitemap fetch failed".to_string(),
      cause: None,
    };
    let wire = TransportedFailure::from_failure(&failure)
      .with_cause(nested.clone())
      .serialize();
    let decoded = TransportedFailure::parse(&wire).expect("parses");
    assert_eq!(decoded.cause(), Some(&nested));
    assert_eq!(
      decoded.to_failure(),
      Some(ScrapeFailure::Sitemap {
        message: "Sitemap fetch failed".to_string(),
        cause: Some(nested.clone()),
      })
    );
    // A typed cause set on the failure itself travels the same wire field.
    let typed = ScrapeFailure::Sitemap {
      message: "Sitemap fetch failed".to_string(),
      cause: Some(nested.clone()),
    };
    let wire = TransportedFailure::from_failure(&typed).serialize();
    let decoded = TransportedFailure::parse(&wire).expect("parses");
    assert_eq!(decoded.cause(), Some(&nested));
    assert_eq!(decoded.to_failure(), Some(typed));

    let huge_cause = json!({ "body": "x".repeat(100_000) });
    let wire = TransportedFailure::from_failure(&failure)
      .with_cause(huge_cause)
      .serialize();
    assert!(wire.len() <= MAX_BYTES);
    let decoded = TransportedFailure::parse(&wire).expect("parses after shortening");
    assert_eq!(decoded.cause(), None);
    assert_eq!(decoded.code, "SCRAPE_SITEMAP_ERROR");
    assert_eq!(
      decoded.to_failure(),
      Some(ScrapeFailure::Sitemap {
        message: "Sitemap fetch failed".to_string(),
        cause: None,
      })
    );
  }
}
