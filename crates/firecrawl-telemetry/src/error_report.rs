//! Exception log records, ported from `apps/api/src/lib/otel-errors.ts`:
//! `sanitizeErrorText` (URLs, auth schemes, JWTs, API keys and key:value
//! secrets), ZDR redaction, `recordError` as one OTel log record,
//! `redactedErrorLogMeta`, and the process error handlers
//! (`installProcessErrorHandlers`). The provider assembly
//! (`createLoggerProvider`) is in [`crate::init`].
//!
//! Rust notes:
//! - "error type" is the concrete `E: Error`'s `type_name` (the analog of
//!   the original's `err.name`); "cause chain" is `Error::source()` rendered
//!   as the original's `Caused by:` stack lines (capped at five like
//!   `causesOf`); "stack" is a `std::backtrace::Backtrace` when the error
//!   provides one or `RUST_BACKTRACE` is enabled.
//! - The panic hook covers the original's `uncaughtException` /
//!   `unhandledRejection` roles; Rust has no unhandled-rejection hook, and
//!   unlike Node the process does not exit on panic, so the hook records,
//!   flushes (via `on_fatal`) and chains to the previous hook instead of
//!   calling `process.exit(1)`.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::error::Error as StdError;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock};

use opentelemetry::Key;
use opentelemetry::logs::Severity;
use opentelemetry::logs::{AnyValue, LogRecord, Logger as _, LoggerProvider as LogsLoggerProvider};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use regex::Regex;

use firecrawl_core::telemetry::in_zdr_span;
use firecrawl_types::error::ScrapeFailure;

use crate::zdr::is_zero_data_retention_active;

/// `LOGGER_NAME` from otel-errors.ts.
const LOGGER_NAME: &str = "firecrawl-api";

/// `ZDR_REDACTED` from otel-errors.ts — the body and exception.message of
/// records emitted for zero-data-retention requests.
pub const ZDR_REDACTED: &str = "[redacted: zero data retention]";

/// Where an error was observed, port of `ErrorSource` in otel-errors.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSource {
  Http,
  Worker,
  UncaughtException,
  UnhandledRejection,
  Panic,
  Cron,
  Webhook,
}

impl ErrorSource {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Http => "http",
      Self::Worker => "worker",
      Self::UncaughtException => "uncaughtException",
      Self::UnhandledRejection => "unhandledRejection",
      Self::Panic => "panic",
      Self::Cron => "cron",
      Self::Webhook => "webhook",
    }
  }
}

/// `ErrorSeverity` from otel-errors.ts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSeverity {
  Error,
  Fatal,
}

impl ErrorSeverity {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Error => "error",
      Self::Fatal => "fatal",
    }
  }

  const fn severity_number(self) -> Severity {
    match self {
      Self::Error => Severity::Error,
      Self::Fatal => Severity::Fatal,
    }
  }
}

/// `ErrorContext` from otel-errors.ts: `zdr` defaults to the active OTel ZDR
/// context exactly like the original.
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorContext {
  pub source: ErrorSource,
  /// Set when the error may carry zero-data-retention data. Defaults to the
  /// active ZDR scope.
  pub zdr: Option<bool>,
  pub severity: Option<ErrorSeverity>,
  pub route: Option<String>,
  pub worker: Option<String>,
  pub error_id: Option<String>,
  pub job_id: Option<String>,
  pub scrape_id: Option<String>,
  pub crawl_id: Option<String>,
  pub team_id: Option<String>,
  pub status_code: Option<u16>,
}

impl ErrorContext {
  /// Builds the context with everything optional left unset.
  pub fn new(source: ErrorSource) -> Self {
    Self {
      source,
      zdr: None,
      severity: None,
      route: None,
      worker: None,
      error_id: None,
      job_id: None,
      scrape_id: None,
      crawl_id: None,
      team_id: None,
      status_code: None,
    }
  }
}

// ---------------------------------------------------------------------------
// sanitizeErrorText
// ---------------------------------------------------------------------------

type Sanitizer = LazyLock<Option<Regex>>;

/// `URL_PATTERN` from otel-errors.ts.
static URL_PATTERN: Sanitizer = LazyLock::new(|| {
  Regex::new(
    r#"(?i)\b(?:https?|wss?|rediss?|postgres(?:ql)?|amqps?|mongodb(?:\+srv)?|ftps?)://[^\s"'<>\])]+"#,
  )
  .ok()
});
/// `AUTH_SCHEME_PATTERN`.
static AUTH_SCHEME_PATTERN: Sanitizer =
  LazyLock::new(|| Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+").ok());
/// `JWT_PATTERN`.
static JWT_PATTERN: Sanitizer = LazyLock::new(|| {
  Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b").ok()
});
/// `KNOWN_KEY_PATTERN`.
static KNOWN_KEY_PATTERN: Sanitizer = LazyLock::new(|| {
  Regex::new(
    r#"(?i)\b(?:fc-[A-Za-z0-9_-]{8,}|sk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{12,}|sk_(?:live|test)_[A-Za-z0-9]{12,}|pk_(?:live|test)_[A-Za-z0-9]{12,}|gh[pousr]_[A-Za-z0-9]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{30,})\b"#,
  )
  .ok()
});
/// `KV_SECRET_PATTERN` (capturing the key prefix, like the original's $1).
static KV_SECRET_PATTERN: Sanitizer = LazyLock::new(|| {
  Regex::new(
    r#"(?i)(\b(?:api[_-]?key|access[_-]?token|refresh[_-]?token|client[_-]?secret|auth[_-]?token|x-api-key|secret|password|passwd|token)\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s"',;)\]&}]+)"#,
  )
  .ok()
});

/// Strips URLs, connection strings, bearer tokens, JWTs, and API keys from
/// error text, port of `sanitizeErrorText` in otel-errors.ts (same patterns,
/// same application order). Unbuildable patterns (impossible for these static
/// literals) are skipped rather than panicking.
pub fn sanitize_error_text(input: &str) -> String {
  let mut out = input.to_string();
  if let Some(regex) = URL_PATTERN.as_ref() {
    out = regex.replace_all(&out, "[redacted:url]").into_owned();
  }
  if let Some(regex) = AUTH_SCHEME_PATTERN.as_ref() {
    out = regex.replace_all(&out, "$1 [redacted]").into_owned();
  }
  if let Some(regex) = JWT_PATTERN.as_ref() {
    out = regex.replace_all(&out, "[redacted:jwt]").into_owned();
  }
  if let Some(regex) = KNOWN_KEY_PATTERN.as_ref() {
    out = regex.replace_all(&out, "[redacted:key]").into_owned();
  }
  if let Some(regex) = KV_SECRET_PATTERN.as_ref() {
    out = regex.replace_all(&out, "$1[redacted]").into_owned();
  }
  out
}

// ---------------------------------------------------------------------------
// Stacks / meta
// ---------------------------------------------------------------------------

/// `LOG_IDENTIFIER` from otel-errors.ts.
fn is_log_identifier(value: &str) -> bool {
  !value.is_empty()
    && value.len() <= 64
    && value
      .chars()
      .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$' | '.' | ':' | '-'))
}

fn backtrace_of(error: &(dyn StdError + 'static)) -> Option<Backtrace> {
  // Rust's `Error::provide`/`request_ref` (how an error would hand over its
  // own backtrace) is still nightly-only, so this captures at reporting time
  // instead: with RUST_BACKTRACE enabled this yields the report site's
  // frames; disabled it yields none (and stacks stay empty).
  let _ = error;
  let captured = Backtrace::capture();
  (captured.status() == BacktraceStatus::Captured).then_some(captured)
}

/// Frame lines of a backtrace render: numbered frames and `at` location
/// lines, everything else (messages, notes) dropped.
fn is_frame_line(line: &str) -> bool {
  let trimmed = line.trim_start();
  if trimmed.starts_with("at ") {
    return true;
  }
  match trimmed.split_once(':') {
    Some((index, _)) => !index.is_empty() && index.chars().all(|ch| ch.is_ascii_digit()),
    None => false,
  }
}

fn backtrace_frames(backtrace: Option<&Backtrace>) -> Vec<String> {
  let Some(backtrace) = backtrace else {
    return Vec::new();
  };
  backtrace
    .to_string()
    .lines()
    .filter(|line| is_frame_line(line))
    .map(ToString::to_string)
    .collect()
}

/// `sanitizedStack` from otel-errors.ts: the error header, its `Caused by:`
/// source chain and the backtrace frames, sanitized.
fn sanitized_stack(error: &(dyn StdError + 'static)) -> String {
  let mut parts = vec![error.to_string()];
  let mut source = error.source();
  while let Some(err) = source
    && parts.len() < 6
  {
    parts.push(format!("Caused by: {err}"));
    source = err.source();
  }
  let backtrace = backtrace_of(error);
  parts.extend(backtrace_frames(backtrace.as_ref()));
  sanitize_error_text(&parts.join("\n"))
}

/// `redactedStack` from otel-errors.ts: ZDR records keep only frame lines —
/// no messages, no causes (the original keeps local frames with identifier
/// function names; Rust backtraces carry no payload text).
fn redacted_stack(error: &(dyn StdError + 'static)) -> String {
  let backtrace = backtrace_of(error);
  backtrace_frames(backtrace.as_ref()).join("\n")
}

/// Error class, code and up to ten stack frames, without the message or
/// causes, port of `redactedErrorLogMeta` in otel-errors.ts. `errorName` is
/// the error type's name; `errorCode` reads `ScrapeFailure::code()` (the
/// port's transportable errors — the original duck-types `error.code`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RedactedErrorLogMeta {
  pub error_name: Option<String>,
  pub error_code: Option<String>,
  pub stack: Option<String>,
}

pub fn redacted_error_log_meta<E>(error: &E) -> RedactedErrorLogMeta
where
  E: StdError + 'static,
{
  let mut meta = RedactedErrorLogMeta::default();

  let name = std::any::type_name::<E>();
  if is_log_identifier(name) {
    meta.error_name = Some(name.to_string());
  }

  let dyn_error: &(dyn StdError + 'static) = error;
  if let Some(failure) = dyn_error.downcast_ref::<ScrapeFailure>()
    && let Some(code) = failure.code()
  {
    let code = code.as_str();
    if is_log_identifier(code) {
      meta.error_code = Some(code.to_string());
    }
  }

  let backtrace = backtrace_of(dyn_error);
  let frames: Vec<String> = backtrace_frames(backtrace.as_ref())
    .into_iter()
    .take(10)
    .collect();
  if !frames.is_empty() {
    meta.stack = Some(frames.join("\n"));
  }
  meta
}

// ---------------------------------------------------------------------------
// recordError
// ---------------------------------------------------------------------------

/// The process-global logger provider installed by [`crate::init::init_telemetry`];
/// `recordError` is a no-op without it, like the original's no-op global
/// logger before `logs.setGlobalLoggerProvider`.
static LOGGER_PROVIDER: OnceLock<SdkLoggerProvider> = OnceLock::new();

/// Installs the logger provider used by [`record_error`]. Called by
/// [`crate::init::init_telemetry`]; exposed for tests of other crates. The
/// `OnceLock::set` result surfaces whether a provider was already installed
/// (the passed provider comes back in the `Err`).
pub fn set_global_logger_provider(provider: SdkLoggerProvider) -> Result<(), SdkLoggerProvider> {
  LOGGER_PROVIDER.set(provider)
}

/// Emits an exception as one OTel log record, port of `recordError` in
/// otel-errors.ts. When ZDR is active (via the context or the active ZDR
/// scope), the body and exception.message are fully redacted and only frame
/// lines survive. A no-op until [`crate::init::init_telemetry`] installed a
/// logger provider.
pub fn record_error<E>(error: &E, context: ErrorContext)
where
  E: StdError + 'static,
{
  if let Some(provider) = LOGGER_PROVIDER.get() {
    emit_error_record(provider, error, &context, std::any::type_name::<E>());
  }
}

/// The record-building core of [`record_error`] against an explicit provider,
/// so tests can observe emission without the process-global state.
pub(crate) fn emit_error_record<E>(
  provider: &SdkLoggerProvider,
  error: &E,
  context: &ErrorContext,
  error_type: &'static str,
) where
  E: StdError + 'static,
{
  let is_zdr = context.zdr == Some(true) || is_zero_data_retention_active();
  let raw_message = error.to_string();
  let body = if is_zdr {
    ZDR_REDACTED.to_string()
  } else {
    sanitize_error_text(&raw_message)
  };
  let stacktrace = if is_zdr {
    redacted_stack(error)
  } else {
    sanitized_stack(error)
  };

  let severity = context.severity.unwrap_or(match context.source {
    ErrorSource::UncaughtException | ErrorSource::Panic => ErrorSeverity::Fatal,
    _ => ErrorSeverity::Error,
  });

  let mut attributes: Vec<(Key, AnyValue)> = vec![
    (Key::new("exception.type"), AnyValue::from(error_type)),
    (Key::new("exception.message"), AnyValue::from(body.clone())),
    (
      Key::new("error.source"),
      AnyValue::from(context.source.as_str()),
    ),
  ];
  if !stacktrace.is_empty() {
    attributes.push((Key::new("exception.stacktrace"), AnyValue::from(stacktrace)));
  }
  if is_zdr {
    attributes.push((Key::new("zdr"), AnyValue::from(true)));
  }
  if let Some(route) = &context.route {
    attributes.push((Key::new("route"), AnyValue::from(route.clone())));
  }
  if let Some(worker) = &context.worker {
    attributes.push((Key::new("worker"), AnyValue::from(worker.clone())));
  }
  if let Some(error_id) = &context.error_id {
    attributes.push((Key::new("error_id"), AnyValue::from(error_id.clone())));
  }
  if let Some(job_id) = &context.job_id {
    attributes.push((Key::new("job_id"), AnyValue::from(job_id.clone())));
  }
  if let Some(scrape_id) = &context.scrape_id {
    attributes.push((Key::new("scrape_id"), AnyValue::from(scrape_id.clone())));
  }
  if let Some(crawl_id) = &context.crawl_id {
    attributes.push((Key::new("crawl_id"), AnyValue::from(crawl_id.clone())));
  }
  if let Some(team_id) = &context.team_id {
    attributes.push((Key::new("team_id"), AnyValue::from(team_id.clone())));
  }
  if let Some(status_code) = context.status_code {
    attributes.push((Key::new("status_code"), AnyValue::from(status_code)));
  }

  let logger = provider.logger(LOGGER_NAME);
  let mut record = logger.create_log_record();
  record.set_severity_number(severity.severity_number());
  record.set_severity_text(severity.as_str());
  record.set_body(AnyValue::from(body));
  record.add_attributes(attributes);
  logger.emit(record);
}

// ---------------------------------------------------------------------------
// installProcessErrorHandlers
// ---------------------------------------------------------------------------

static HANDLERS_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Options of `installProcessErrorHandlers`, port of
/// `ProcessErrorHandlerOptions` in otel-errors.ts. The original's
/// `exitOnFatal: false` test escape hatch is unnecessary here (a panic does
/// not exit the process), and an uninstall function is not possible against
/// `std`'s panic hooks, so installation is one-way and idempotent.
#[derive(Default)]
pub struct ProcessErrorHandlers {
  /// Called after the panic was recorded and before the previous hook runs —
  /// the original's `onFatal` flush slot (`shutdownLogs` + `shutdownTracing`).
  pub on_fatal: Option<Box<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for ProcessErrorHandlers {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ProcessErrorHandlers")
      .field("on_fatal", &self.on_fatal.is_some())
      .finish()
  }
}

/// The payload of a panic, as the error `recordError` receives.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct PanicError {
  message: String,
}

pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
  if let Some(text) = payload.downcast_ref::<&str>() {
    (*text).to_string()
  } else if let Some(text) = payload.downcast_ref::<String>() {
    text.clone()
  } else {
    "non-string panic payload".to_string()
  }
}

/// Registers a panic hook that reports ZDR-redacted records to OTel logs,
/// flushes via `on_fatal`, and chains to the previous hook, port of
/// `installProcessErrorHandlers` in otel-errors.ts (uncaughtException role;
/// Rust has no unhandledRejection). Idempotent. Inside a ZDR span the
/// payload is withheld entirely, exactly like the core module's
/// `install_zdr_panic_hook` (which this composes with rather than replaces).
pub fn install_process_error_handlers(options: ProcessErrorHandlers) {
  if HANDLERS_INSTALLED.swap(true, Ordering::SeqCst) {
    return;
  }

  let previous = std::panic::take_hook();
  let on_fatal = options.on_fatal;
  std::panic::set_hook(Box::new(move |info| {
    let location = info
      .location()
      .map(|location| format!("{location}"))
      .unwrap_or_else(|| "<unknown>".to_string());
    if in_zdr_span() {
      let _ = writeln!(
        std::io::stderr(),
        "panicked at {location}: panic payload withheld (zero data retention)"
      );
    } else {
      let error = PanicError {
        message: panic_message(info.payload()),
      };
      let mut context = ErrorContext::new(ErrorSource::Panic);
      context.severity = Some(ErrorSeverity::Fatal);
      // Fail closed: a panic may carry customer data (the original records
      // fatal errors with zdr: true).
      context.zdr = Some(true);
      record_error(&error, context);
    }
    if let Some(on_fatal) = on_fatal.as_ref() {
      on_fatal();
    }
    previous(info);
  }));
}

#[cfg(test)]
mod tests {
  use opentelemetry_sdk::logs::InMemoryLogExporter;
  use opentelemetry_sdk::logs::SdkLogRecord;
  use opentelemetry_sdk::logs::SimpleLogProcessor;

  use super::*;
  use crate::zdr::with_zero_data_retention;

  #[derive(Debug, thiserror::Error)]
  #[error("{message}")]
  struct TestError {
    message: String,
  }

  #[derive(Debug, thiserror::Error)]
  #[error("inner failure")]
  struct InnerError;

  #[derive(Debug, thiserror::Error)]
  #[error("outer wrapper")]
  struct OuterError(#[source] InnerError);

  fn provider_with(exporter: &InMemoryLogExporter) -> SdkLoggerProvider {
    SdkLoggerProvider::builder()
      .with_log_processor(SimpleLogProcessor::new(exporter.clone()))
      .with_resource(firecrawl_core::telemetry::build_resource(
        Some("firecrawl-test"),
        None,
      ))
      .build()
  }

  // The exact cases of `sanitizeErrorText` from otel-errors.test.ts.

  #[test]
  fn sanitize_error_text_strips_urls_tokens_jwts_and_secrets() {
    let secret_msg = concat!(
      "Failed fetching https://customer.example.com/private?token=abc123 ",
      "with Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123def456 ",
      "key fc-secretkey123456 and sk-proj-1234567890abcdef and password=supersecret"
    );
    let sanitized = sanitize_error_text(secret_msg);
    for secret in [
      "customer.example.com",
      "abc123",
      "eyJhbGciOiJIUzI1NiJ9",
      "fc-secretkey123456",
      "sk-proj-1234567890abcdef",
      "supersecret",
    ] {
      assert!(!sanitized.contains(secret), "{secret} leaked: {sanitized}");
    }
    assert!(sanitized.contains("[redacted:url]"));
    assert!(sanitized.contains("Bearer [redacted]"));
    assert!(sanitized.contains("[redacted:key]"));
    assert!(sanitized.contains("password=[redacted]"));
  }

  #[test]
  fn sanitize_error_text_strips_connection_strings_quoted_secrets_and_keys() {
    // Verbatim case from otel-errors.test.ts.
    let sanitized = sanitize_error_text(
      r#"connect failed postgres://user:pass@db.internal:5432/prod password="super secret phrase" sk_live_1234567890abcdef Bearer abc at (/app/dist/db.js:12:4)"#,
    );
    assert_eq!(
      sanitized,
      "connect failed [redacted:url] password=[redacted] [redacted:key] Bearer [redacted] at (/app/dist/db.js:12:4)"
    );
  }

  fn body_text(record: &SdkLogRecord) -> String {
    match record.body() {
      Some(AnyValue::String(text)) => text.to_string(),
      _ => String::new(),
    }
  }

  fn blank_record() -> SdkLogRecord {
    // A processor-less provider still hands out records; used only as the
    // (unreachable) fallback after the length assertion below.
    let provider = SdkLoggerProvider::builder().build();
    provider.logger("blank").create_log_record()
  }

  fn first_record(exporter: &InMemoryLogExporter) -> SdkLogRecord {
    let logs = exporter.get_emitted_logs().unwrap_or_default();
    assert_eq!(logs.len(), 1, "expected exactly one log record");
    logs
      .first()
      .map(|entry| entry.record.clone())
      .unwrap_or_else(blank_record)
  }

  fn record_attributes(record: &SdkLogRecord) -> Vec<(String, AnyValue)> {
    record
      .attributes_iter()
      .map(|(key, value)| (key.as_str().to_string(), value.clone()))
      .collect()
  }

  #[test]
  fn record_error_emits_canonical_schema_fields() {
    let exporter = InMemoryLogExporter::default();
    let provider = provider_with(&exporter);

    let error = TestError {
      message: "Cannot read property foo of undefined".to_string(),
    };
    let mut context = ErrorContext::new(ErrorSource::Http);
    context.route = Some("/v2/scrape".to_string());
    context.error_id = Some("err-123".to_string());
    context.team_id = Some("team-1".to_string());
    context.status_code = Some(500);
    emit_error_record(&provider, &error, &context, "test::TestError");

    let record = first_record(&exporter);
    assert_eq!(record.severity_text(), Some("error"));
    assert_eq!(record.severity_number(), Some(Severity::Error));
    assert_eq!(body_text(&record), "Cannot read property foo of undefined");

    let attrs = record_attributes(&record);
    let attr = |name: &str| {
      attrs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
    };
    assert_eq!(
      attr("exception.type"),
      Some(AnyValue::from("test::TestError"))
    );
    assert_eq!(
      attr("exception.message"),
      Some(AnyValue::from("Cannot read property foo of undefined"))
    );
    assert_eq!(attr("error.source"), Some(AnyValue::from("http")));
    assert_eq!(attr("route"), Some(AnyValue::from("/v2/scrape")));
    assert_eq!(attr("error_id"), Some(AnyValue::from("err-123")));
    assert_eq!(attr("team_id"), Some(AnyValue::from("team-1")));
    assert_eq!(attr("status_code"), Some(AnyValue::from(500u16)));
    assert!(attr("zdr").is_none());
  }

  #[test]
  fn record_error_redacts_everything_under_zdr() {
    let exporter = InMemoryLogExporter::default();
    let provider = provider_with(&exporter);

    let outer = OuterError(InnerError);
    let mut context = ErrorContext::new(ErrorSource::Http);
    context.zdr = Some(true);

    emit_error_record(&provider, &outer, &context, "test::OuterError");
    let record = first_record(&exporter);
    assert_eq!(body_text(&record), ZDR_REDACTED);

    let attrs = record_attributes(&record);
    let attr = |name: &str| {
      attrs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
    };
    assert_eq!(
      attr("exception.message"),
      Some(AnyValue::from(ZDR_REDACTED))
    );
    assert_eq!(attr("zdr"), Some(AnyValue::from(true)));
    if let Some(AnyValue::String(stack)) = attr("exception.stacktrace") {
      let stack = stack.as_str();
      assert!(!stack.contains("outer wrapper"));
      assert!(!stack.contains("inner failure"));
    }
  }

  #[tokio::test]
  async fn zdr_redaction_applies_from_the_scope_automatically() {
    let exporter = InMemoryLogExporter::default();
    let provider = provider_with(&exporter);
    let provider_ref = &provider;

    let error = TestError {
      message: "sensitive ZDR customer data".to_string(),
    };
    let context = ErrorContext::new(ErrorSource::Worker);
    with_zero_data_retention(true, async move {
      emit_error_record(provider_ref, &error, &context, "test::TestError");
    })
    .await;

    let record = first_record(&exporter);
    assert_eq!(body_text(&record), ZDR_REDACTED);
  }

  #[test]
  fn uncaught_exception_defaults_to_fatal_severity() {
    let exporter = InMemoryLogExporter::default();
    let provider = provider_with(&exporter);

    let error = TestError {
      message: "boom".to_string(),
    };
    let mut context = ErrorContext::new(ErrorSource::UncaughtException);
    context.zdr = Some(true);
    emit_error_record(&provider, &error, &context, "test::TestError");

    let record = first_record(&exporter);
    assert_eq!(record.severity_text(), Some("fatal"));
    assert_eq!(record.severity_number(), Some(Severity::Fatal));
    assert_eq!(body_text(&record), ZDR_REDACTED);
  }

  #[test]
  fn record_error_is_a_noop_without_a_provider() {
    // The process-global provider is unset in tests; this must not panic.
    let error = TestError {
      message: "discarded".to_string(),
    };
    record_error(&error, ErrorContext::new(ErrorSource::Worker));
  }

  #[test]
  fn redacted_error_log_meta_keeps_name_code_and_capped_frames() {
    let failure = ScrapeFailure::Timeout { processing: None };
    let meta = redacted_error_log_meta(&failure);
    assert_eq!(
      meta.error_name.as_deref(),
      Some("firecrawl_types::error::ScrapeFailure")
    );
    assert_eq!(meta.error_code.as_deref(), Some("SCRAPE_TIMEOUT"));
    assert!(meta.stack.is_none() || !meta.stack.clone().unwrap_or_default().contains("timed out"));

    // Control-signal failures have no code.
    let meta = redacted_error_log_meta(&ScrapeFailure::EngineSniped);
    assert_eq!(meta.error_code, None);
  }

  #[test]
  fn redacted_error_log_meta_rejects_overlong_names() {
    #[derive(Debug)]
    struct LongName;
    impl std::fmt::Display for LongName {
      fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("x")
      }
    }
    impl StdError for LongName {}

    let meta = redacted_error_log_meta(&LongName);
    // The generic-instantiated type name includes the module path, which is
    // fine; what must never happen is a free-text name bypassing the filter —
    // checked via the identifier rule directly.
    assert!(
      meta.error_name.is_none() || is_log_identifier(meta.error_name.as_deref().unwrap_or(""))
    );
    assert!(!is_log_identifier(&"x".repeat(65)));
    assert!(is_log_identifier("Value-2.0:_ok"));
  }

  #[test]
  fn panic_message_downcasts_common_payloads() {
    let text = "boom".to_string();
    assert_eq!(panic_message(&"boom"), "boom");
    assert_eq!(panic_message(&text), "boom");
    assert_eq!(panic_message(&7usize), "non-string panic payload");
  }

  #[test]
  fn sanitized_stack_includes_the_cause_chain() {
    let outer = OuterError(InnerError);
    let stack = sanitized_stack(&outer);
    assert!(stack.contains("outer wrapper"));
    assert!(stack.contains("Caused by: inner failure"));
  }
}
