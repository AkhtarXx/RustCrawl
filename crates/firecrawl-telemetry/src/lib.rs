//! OpenTelemetry tracing/logs/metrics for the Firecrawl Rust port.
//!
//! Ported from the original's telemetry layer:
//! - `apps/api/src/otel.ts` — endpoint-gated OTLP http/protobuf init and
//!   bounded shutdown ([`init_telemetry`] / [`TelemetryGuard`])
//! - `apps/api/src/lib/otel-tracer.ts` — [`with_span`],
//!   [`with_zero_data_retention`], W3C trace-context propagation
//!   ([`serialize_trace_context`] / [`with_trace_context_async`])
//! - `apps/api/src/lib/otel-errors.ts` — [`record_error`],
//!   [`sanitize_error_text`], [`redacted_error_log_meta`]
//! - `apps/api/src/lib/http-metrics.ts`, `job-metrics.ts`,
//!   `search-metrics.ts`, `crawl-state-metrics.ts`,
//!   `admin-metrics-registry.ts` — [`metrics`]
//! - `apps/api/src/lib/ai-usage-telemetry.ts` + `ai-telemetry.ts` —
//!   [`ai_usage`]
//!
//! The vendored `firecrawl-core` telemetry module already implements the
//! OTel-side zero-data-retention (ZDR) enforcement (sampler, span processor,
//! 100k-capped late-discovery trace registry) and the
//! `OTEL_TRACES_SAMPLER`-parity sampler on the exact opentelemetry 0.33
//! versions this workspace pins; this crate reuses those instead of
//! duplicating them.

pub mod ai_usage;
pub mod error_report;
pub mod init;
pub mod metrics;
pub mod span;
pub mod zdr;

pub use ai_usage::{
  AI_MODEL_ID, AI_USAGE_COMPLETION_TOKENS, AI_USAGE_INPUT_TOKENS, AI_USAGE_OUTPUT_TOKENS,
  AI_USAGE_PROMPT_TOKENS, FIRECRAWL_LLM_COST_USD, LlmUsage, X_SEARCH_POSTS, X_SEARCH_PROFILES,
  llm_usage_attributes, record_llm_usage, record_x_search_usage, telemetry_metadata_key,
};
pub use error_report::{
  ErrorContext, ErrorSeverity, ErrorSource, ProcessErrorHandlers, RedactedErrorLogMeta,
  ZDR_REDACTED, install_process_error_handlers, record_error, redacted_error_log_meta,
  sanitize_error_text, set_global_logger_provider,
};
pub use init::{SHUTDOWN_TIMEOUT, TelemetryGuard, init_telemetry};
pub use metrics::{
  AdminMetricsCollector, CrawlStateSite, RequestOutcome, SearchOutcome, admin_metrics_text,
  classify_request_outcome, error_metric_code, get_admin_metrics_collectors, normalize_error_code,
  record_crawl_state_missing, record_http_request, record_job_duration, record_scrape_job_finished,
  record_scrape_job_finished_other, record_search_provider_call, redact_admin_key,
  register_admin_metrics_collector, render_prometheus, route_pattern,
};
pub use span::{
  SerializedTraceContext, TRACER_NAME, record_span_exception, record_span_exception_typed,
  serialize_trace_context, set_span_attributes, start_span, with_span, with_span_result,
  with_trace_context_async,
};
pub use zdr::{is_zero_data_retention_active, with_zero_data_retention};

/// Re-exported so callers (worker, server) can build `KeyValue` attributes
/// without declaring their own opentelemetry dependency.
pub use opentelemetry;
