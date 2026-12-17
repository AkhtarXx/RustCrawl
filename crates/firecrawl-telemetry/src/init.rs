//! Telemetry initialization, ported from `apps/api/src/otel.ts`: tracing and
//! log export stay off unless an OTLP endpoint is configured, in which case
//! telemetry goes over http/protobuf. The provider assembly reuses the
//! vendored `firecrawl-core` telemetry module: `createTracerProvider`'s
//! ZDR-protected `SdkTracerProvider` (ZDR sampler + span processor +
//! batched export) and `samplerFromEnv` are core's, and the logger provider
//! mirrors `createLoggerProvider` (batched records, service resource).
//!
//! The gate is `config.otel_exporter_otlp_endpoint`
//! (`OTEL_EXPORTER_OTLP_ENDPOINT`); the actual per-signal endpoints honor the
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT`
//! overrides exactly like the original's `OTEL_EXPORTER_OTLP_*` resolution,
//! falling back to `<base>/v1/traces` and `<base>/v1/logs`. When no endpoint
//! is configured this is a no-op: the binary keeps its own `tracing_subscriber`
//! fmt initialization (check [`TelemetryGuard::otel_enabled`] before
//! installing one).

use std::io::Write as _;
use std::sync::OnceLock;
use std::time::Duration;

use firecrawl_core::telemetry::{
  ZdrLayer, ZdrTracerProvider, build_batch_zdr_tracer_provider, build_resource,
  sampler_from_process_env, traces_endpoint, zdr_span_filter,
};
use firecrawl_types::Config;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{
  ExporterBuildError, LogExporter, Protocol, RetryPolicy, SpanExporter, WithExportConfig,
  WithHttpConfig,
};
use opentelemetry_sdk::logs::{BatchLogProcessor, SdkLoggerProvider};
use tracing_subscriber::layer::{Identity, SubscriberExt};
use tracing_subscriber::{EnvFilter, Layer, fmt};

use crate::error_report::{
  ProcessErrorHandlers, install_process_error_handlers, set_global_logger_provider,
};

/// `config.OTEL_SERVICE_NAME ?? "firecrawl-api"` from otel.ts.
const DEFAULT_SERVICE_NAME: &str = "firecrawl-api";

/// The original's `shutdownTracing`/`shutdownLogs` default timeout of 5000ms.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Owns the OTel providers so a stuck collector cannot hold up process
/// shutdown: dropping the guard (or calling [`TelemetryGuard::shutdown`])
/// flushes with the SDK's bounded `shutdown_with_timeout` — the same
/// `Promise.race(active.shutdown(), setTimeout(timeoutMs))` cap the original
/// implements by hand. Clonable (both providers are handles); shutdown is
/// idempotent.
#[derive(Debug, Clone, Default)]
pub struct TelemetryGuard {
  tracer: Option<ZdrTracerProvider>,
  logger: Option<SdkLoggerProvider>,
}

impl TelemetryGuard {
  /// Whether OTLP export was configured and installed. Binaries fall back to
  /// their own fmt-only `tracing` init when this is `false`.
  pub fn otel_enabled(&self) -> bool {
    self.tracer.is_some() || self.logger.is_some()
  }

  /// Flushes buffered spans and log records immediately (the original's
  /// `forceFlush` uses on the fatal path).
  pub fn force_flush(&self) {
    if let Some(tracer) = &self.tracer {
      let _ = tracer.force_flush();
    }
    if let Some(logger) = &self.logger {
      let _ = logger.force_flush();
    }
  }

  /// Bounded flush-and-stop of both providers, port of `shutdownTracing` +
  /// `shutdownLogs` with their shared default timeout.
  pub fn shutdown_with_timeout(&self, timeout: Duration) {
    if let Some(tracer) = &self.tracer {
      let _ = tracer.shutdown_with_timeout(timeout);
    }
    if let Some(logger) = &self.logger {
      let _ = logger.shutdown_with_timeout(timeout);
    }
  }

  /// [`TelemetryGuard::shutdown_with_timeout`] with the original's 5s
  /// default, moved onto the blocking pool so a current-thread runtime
  /// cannot deadlock on the batch processors' shutdown join (the processors
  /// run dedicated threads; only the final join blocks).
  pub async fn shutdown(&self) {
    let guard = self.clone();
    let _ =
      tokio::task::spawn_blocking(move || guard.shutdown_with_timeout(SHUTDOWN_TIMEOUT)).await;
  }
}

impl Drop for TelemetryGuard {
  fn drop(&mut self) {
    self.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
  }
}

static INITIALIZED: OnceLock<()> = OnceLock::new();

/// The per-signal log endpoint: `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` or
/// `<base>/v1/logs` (the `logsEndpoint` resolution in otel.ts; the traces
/// equivalent is core's `traces_endpoint()`).
pub fn logs_endpoint(base: Option<&str>) -> Option<String> {
  if let Ok(specific) = std::env::var("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
    && !specific.trim().is_empty()
  {
    return Some(specific.trim().to_string());
  }
  let base = base?.trim().trim_end_matches('/');
  (!base.is_empty()).then(|| format!("{base}/v1/logs"))
}

/// The default log path of a base endpoint (pure half of
/// [`logs_endpoint`], testable without touching the process environment).
#[cfg(test)]
fn logs_endpoint_from_base(base: &str) -> String {
  format!("{}/v1/logs", base.trim().trim_end_matches('/'))
}

fn env_filter(config: &Config) -> EnvFilter {
  // Same precedence as the worker binary's existing fmt init: RUST_LOG wins,
  // then LOGGING_LEVEL, then "info" (the original's winston default).
  EnvFilter::try_from_default_env()
    .or_else(|_| EnvFilter::try_new(config.logging_level.as_deref().unwrap_or("info")))
    .unwrap_or_else(|_| EnvFilter::new("info"))
}

fn exporter_failure_reason(err: &ExporterBuildError) -> &'static str {
  match err {
    ExporterBuildError::InvalidConfiguration(_) => "invalid OTLP configuration",
    ExporterBuildError::InternalFailure(_) => "internal exporter initialization error",
  }
}

fn warn(message: &str) {
  // The subscriber may not be installed yet when warnings fire; stderr keeps
  // them visible either way (the original routes these through its winston
  // logger child).
  let _ = writeln!(std::io::stderr(), "[telemetry] {message}");
}

/// Builds tracing + log export when `OTEL_EXPORTER_OTLP_ENDPOINT` is
/// configured, port of the module body of `apps/api/src/otel.ts`:
///
/// - traces: OTLP http/protobuf exporter through core's ZDR-protected batch
///   provider with the `OTEL_TRACES_SAMPLER` / `OTEL_TRACES_SAMPLER_ARG`
///   sampler (`samplerFromEnv` parity is core's `sampler_from_env`)
/// - logs: OTLP http/protobuf exporter through a batched `SdkLoggerProvider`
///   (which [`crate::record_error`] then emits through), plus the process
///   panic handlers from `otel-errors.ts`
/// - both under `service.name` (default `firecrawl-api`) and
///   `service.instance.id` from `NUQ_POD_NAME`
///
/// The installed subscriber is fmt (stderr) + tracing-opentelemetry + the
/// core ZDR layers, so the binary must not install its own global subscriber
/// when [`TelemetryGuard::otel_enabled`] is true. Idempotent per process.
pub fn init_telemetry(config: &Config) -> TelemetryGuard {
  if INITIALIZED.set(()).is_err() {
    warn("init_telemetry called twice; keeping the first initialization");
    return TelemetryGuard::default();
  }

  // Tracing and log export stay off unless an endpoint is configured.
  let Some(base_endpoint) = config
    .otel_exporter_otlp_endpoint
    .as_deref()
    .map(str::trim)
    .filter(|endpoint| !endpoint.is_empty())
  else {
    return TelemetryGuard::default();
  };

  let service_name = config
    .otel_service_name
    .as_deref()
    .map(str::trim)
    .filter(|name| !name.is_empty())
    .unwrap_or(DEFAULT_SERVICE_NAME);
  let pod_name = std::env::var("NUQ_POD_NAME").ok();
  let resource = build_resource(Some(service_name), pod_name.as_deref());

  let mut guard = TelemetryGuard::default();

  // --- traces ---------------------------------------------------------------
  // The traces endpoint resolves the specific env var first, then the base
  // endpoint + /v1/traces (core's `traces_endpoint`).
  let tracer_provider = traces_endpoint().and_then(|endpoint| {
    let exporter = SpanExporter::builder()
      .with_http()
      .with_protocol(Protocol::HttpBinary)
      .with_endpoint(&endpoint)
      // Retries would block flush on every call while the collector is
      // unavailable (mirrors the core module's choice for the same reason).
      .with_retry_policy(RetryPolicy::disabled())
      .build();
    match exporter {
      Ok(exporter) => Some(build_batch_zdr_tracer_provider(
        exporter,
        resource.clone(),
        sampler_from_process_env(),
      )),
      Err(err) => {
        warn(&format!(
          "failed to build OTLP trace exporter: {}",
          exporter_failure_reason(&err)
        ));
        None
      }
    }
  });

  // --- logs -----------------------------------------------------------------
  let logger_provider = logs_endpoint(Some(base_endpoint)).and_then(|endpoint| {
    let exporter = LogExporter::builder()
      .with_http()
      .with_protocol(Protocol::HttpBinary)
      .with_endpoint(&endpoint)
      .with_retry_policy(RetryPolicy::disabled())
      .build();
    match exporter {
      Ok(exporter) => Some(
        SdkLoggerProvider::builder()
          .with_log_processor(BatchLogProcessor::builder(exporter).build())
          .with_resource(resource.clone())
          .build(),
      ),
      Err(err) => {
        warn(&format!(
          "failed to build OTLP log exporter: {}",
          exporter_failure_reason(&err)
        ));
        None
      }
    }
  });

  // --- subscriber -------------------------------------------------------------
  let filter = env_filter(config);
  let otel_layer = tracer_provider.as_ref().map(|provider| {
    tracing_opentelemetry::layer()
      .with_tracer(provider.tracer(crate::span::TRACER_NAME))
      .with_filter(filter.clone())
  });
  let subscriber = tracing_subscriber::registry()
    // Keeps ZDR spans active regardless of RUST_LOG, without filtering the
    // ZdrLayer's event veto (the core module's composition).
    .with(Identity::new().with_filter(zdr_span_filter(filter.clone())))
    .with(
      fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(filter.clone()),
    )
    .with(otel_layer)
    .with(ZdrLayer);
  match tracing::subscriber::set_global_default(subscriber) {
    Ok(()) => {}
    Err(err) => {
      warn(&format!("could not install tracing subscriber: {err}"));
    }
  }

  if let Some(provider) = tracer_provider.as_ref() {
    opentelemetry::global::set_tracer_provider(provider.clone());
    tracing::info!(
      endpoint = "configured",
      service = service_name,
      sampler = std::env::var("OTEL_TRACES_SAMPLER")
        .ok()
        .as_deref()
        .unwrap_or("parentbased_always_on"),
      "OpenTelemetry tracing enabled"
    );
  }

  guard.tracer = tracer_provider;
  guard.logger = logger_provider.clone();

  if let Some(provider) = logger_provider.as_ref() {
    let _ = set_global_logger_provider(provider.clone());
    if !cfg!(test) {
      // The original skips the process error handlers under VITEST; the
      // fatal-path flush mirrors its `onFatal: shutdownLogs + shutdownTracing`
      // (bounded by the guard's own shutdown timeout at process exit).
      let flush_guard = guard.clone();
      install_process_error_handlers(ProcessErrorHandlers {
        on_fatal: Some(Box::new(move || flush_guard.force_flush())),
      });
    }
    tracing::info!(
      endpoint = "[configured]",
      service = service_name,
      "OpenTelemetry log export enabled"
    );
  }

  guard
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn logs_endpoint_from_base_appends_the_standard_path() {
    assert_eq!(
      logs_endpoint_from_base("http://collector:4318"),
      "http://collector:4318/v1/logs"
    );
    assert_eq!(
      logs_endpoint_from_base("http://collector:4318/"),
      "http://collector:4318/v1/logs"
    );
  }

  #[test]
  fn guard_reports_enabled_state() {
    assert!(!TelemetryGuard::default().otel_enabled());
    let exporter = opentelemetry_sdk::logs::InMemoryLogExporter::default();
    let provider = SdkLoggerProvider::builder()
      .with_log_processor(BatchLogProcessor::builder(exporter.clone()).build())
      .build();
    let mut guard = TelemetryGuard::default();
    guard.logger = Some(provider);
    assert!(guard.otel_enabled());
  }

  #[test]
  fn shutdown_is_bounded_by_the_original_default() {
    assert_eq!(SHUTDOWN_TIMEOUT, Duration::from_secs(5));
  }
}
