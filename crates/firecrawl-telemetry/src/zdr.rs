//! Zero-data-retention (ZDR) scoping, ported from the `withZeroDataRetention`
//! / `isZeroDataRetentionActive` half of `apps/api/src/lib/otel-tracer.ts`.
//!
//! The original's two enforcement layers live in the vendored
//! `firecrawl-core` telemetry module and are reused verbatim from here:
//!
//! 1. `ZeroDataRetentionSampler` drops every OTel span started under a ZDR
//!    context (or carrying a `zero_data_retention` /
//!    `*.zero_data_retention` attribute) before it is even buffered, and
//!    `ZdrLayer` marks the matching `tracing` spans so events inside them are
//!    vetoed.
//! 2. `ZeroDataRetentionSpanProcessor` + the `ZdrTraceRegistry` (capped at
//!    100 000 trace IDs, FIFO-evicting completed traces) drop spans that only
//!    learn about ZDR after they started.
//!
//! What the original adds on top — and what this module ports — is the
//! `AsyncLocalStorage<boolean>` scope: a task-local flag that stays readable
//! even when log export is enabled without a registered tracer provider, so
//! error reporting ([`crate::error_report`]) can redact records for ZDR jobs.
//! Like the original, the flag is set together with an OTel
//! `ZdrContextMarker` context attachment, which is what the core sampler
//! consults for spans started inside the scope.

use std::future::Future;

use firecrawl_core::telemetry::{ZdrContextMarker, in_zdr_span};
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;

// Re-exported for callers wiring their own subscriber (the server): these are
// the core-module pieces the scoping here is built on.
pub use firecrawl_core::telemetry::{
  ZdrLayer, install_zdr_panic_hook, is_zdr_json_value, pre_parse_zdr_from_json_str, zdr_span_filter,
};

tokio::task_local! {
  /// The port of the original's `zdrAsyncStorage` flag: task-local so it
  /// survives across `.await` points exactly like `AsyncLocalStorage`.
  static ZERO_DATA_RETENTION: bool;
}

/// Runs `fut` with zero-data-retention active, ported from
/// `withZeroDataRetention` in `apps/api/src/lib/otel-tracer.ts`: a falsy flag
/// is a plain pass-through, a truthy one sets the task-local flag and attaches
/// a `ZdrContextMarker` OTel context for the duration of the future.
pub async fn with_zero_data_retention<F>(zero_data_retention: bool, fut: F) -> F::Output
where
  F: Future,
{
  if !zero_data_retention {
    return fut.await;
  }

  let context = Context::current().with_value(ZdrContextMarker);
  ZERO_DATA_RETENTION
    .scope(true, fut.with_context(context))
    .await
}

/// Whether the caller runs under [`with_zero_data_retention`] (or inside a
/// ZDR-flagged span), ported from `isZeroDataRetentionActive` in
/// `apps/api/src/lib/otel-tracer.ts`, for code that must also switch off
/// telemetry it controls directly. Adds the core module's `in_zdr_span()` so
/// spans flagged ZDR through tracing fields are covered too.
pub fn is_zero_data_retention_active() -> bool {
  ZERO_DATA_RETENTION.try_with(|flag| *flag).unwrap_or(false)
    || in_zdr_span()
    || Context::current().get::<ZdrContextMarker>().is_some()
}

#[cfg(test)]
mod tests {
  use firecrawl_core::telemetry::{
    ZdrLayer, ZeroDataRetentionSampler, build_resource, build_zdr_tracer_provider, sampler_from_env,
  };
  use opentelemetry::KeyValue;
  use opentelemetry::trace::SpanKind;
  use opentelemetry::trace::TraceId;
  use opentelemetry::trace::TracerProvider as _;
  use opentelemetry_sdk::trace::InMemorySpanExporter;
  use opentelemetry_sdk::trace::{Sampler, SamplingDecision, ShouldSample};
  use tracing_subscriber::layer::SubscriberExt as _;

  use super::*;
  use crate::span::{record_span_exception, with_span};

  #[test]
  fn zdr_trace_registry_is_capped_and_fifo_evicts() {
    // The core module's late-discovery registry caps completed ZDR traces at
    // 100 000 (ZERO_DATA_RETENTION_TRACE_LIMIT) and evicts the oldest
    // completed trace first. Drive it through the exact sampler
    // `init_telemetry` installs, marking distinct traces with a ZDR
    // attribute until the cap turns over.
    let sampler = ZeroDataRetentionSampler::new(Sampler::AlwaysOn);
    let zdr_attrs = [KeyValue::new("zero_data_retention", true)];
    let trace_id = |n: u32| TraceId::from_bytes(u128::from(n).to_be_bytes());

    for n in 1..=100_001_u32 {
      let result = sampler.should_sample(
        None,
        trace_id(n),
        "zdr-op",
        &SpanKind::Internal,
        &zdr_attrs,
        &[],
      );
      assert_eq!(result.decision, SamplingDecision::Drop, "ZDR spans drop");
    }

    // The first marked trace was evicted by the FIFO: a non-ZDR span with
    // that trace id now falls through to the delegate sampler and records.
    let oldest = sampler.should_sample(
      None,
      trace_id(1),
      "after-eviction",
      &SpanKind::Internal,
      &[],
      &[],
    );
    assert_eq!(
      oldest.decision,
      SamplingDecision::RecordAndSample,
      "oldest ZDR trace must have been evicted"
    );

    // The newest marked trace is still suppressed.
    let newest = sampler.should_sample(
      None,
      trace_id(100_001),
      "after-eviction",
      &SpanKind::Internal,
      &[],
      &[],
    );
    assert_eq!(newest.decision, SamplingDecision::Drop);
  }

  #[test]
  fn sampler_from_env_selects_the_standard_names() {
    use firecrawl_core::telemetry::sampler_from_env;
    use opentelemetry_sdk::trace::{SamplingDecision, ShouldSample};

    let decides = |name: Option<&str>, arg: Option<&str>, expected: SamplingDecision| {
      let sampler = ZeroDataRetentionSampler::new(sampler_from_env(name, arg));
      let result = sampler.should_sample(
        None,
        TraceId::from_bytes([7; 16]),
        "probe",
        &SpanKind::Internal,
        &[],
        &[],
      );
      assert_eq!(result.decision, expected, "sampler {name:?}/{arg:?}");
    };

    decides(Some("always_on"), None, SamplingDecision::RecordAndSample);
    decides(Some("always_off"), None, SamplingDecision::Drop);
    decides(Some("traceidratio"), Some("0.0"), SamplingDecision::Drop);
    decides(
      Some("traceidratio"),
      Some("invalid-ratio"),
      SamplingDecision::RecordAndSample,
    );
    decides(Some("parentbased_always_off"), None, SamplingDecision::Drop);
    decides(
      Some("unknown_sampler"),
      None,
      SamplingDecision::RecordAndSample,
    );
    decides(None, None, SamplingDecision::RecordAndSample);
  }

  #[test]
  fn flag_is_visible_inside_the_scope_only() {
    assert!(!is_zero_data_retention_active());
    let inside = futures::executor::block_on(with_zero_data_retention(true, async {
      is_zero_data_retention_active()
    }));
    assert!(inside);
    assert!(!is_zero_data_retention_active());
  }

  #[test]
  fn false_flag_is_a_plain_passthrough() {
    let inside = futures::executor::block_on(with_zero_data_retention(false, async {
      is_zero_data_retention_active()
    }));
    assert!(!inside);
  }

  #[test]
  fn zdr_scope_suppresses_wrapped_spans() {
    let exporter = InMemorySpanExporter::default();
    let provider = build_zdr_tracer_provider(
      exporter.clone(),
      build_resource(Some("firecrawl-test"), None),
      sampler_from_env(Some("always_on"), None),
    );
    let tracer = provider.tracer("firecrawl-test");
    let subscriber = tracing_subscriber::registry()
      .with(ZdrLayer)
      .with(tracing_opentelemetry::layer().with_tracer(tracer));

    tracing::subscriber::with_default(subscriber, || {
      // The task-local scope and the OTel context attachment both apply while
      // the future is polled on this thread.
      futures::executor::block_on(with_zero_data_retention(true, async {
        let value = with_span("zdr-op", Vec::new(), async { 7 }).await;
        assert_eq!(value, 7);
      }));
    });

    let _ = provider.force_flush();
    let spans = exporter.get_finished_spans();
    assert!(spans.is_ok(), "get_finished_spans failed: {spans:?}");
    assert!(
      spans.unwrap_or_default().is_empty(),
      "ZDR scope must not export spans"
    );
  }

  #[test]
  fn late_zdr_attribute_via_set_span_attributes_marks_the_trace() {
    let exporter = InMemorySpanExporter::default();
    let provider = build_zdr_tracer_provider(
      exporter.clone(),
      build_resource(Some("firecrawl-test"), None),
      sampler_from_env(Some("always_on"), None),
    );
    let tracer = provider.tracer("firecrawl-test");
    let subscriber = tracing_subscriber::registry()
      .with(ZdrLayer)
      .with(tracing_opentelemetry::layer().with_tracer(tracer));

    // Late ZDR discovery on a live recording span, exactly like
    // `setSpanAttributes` in otel-tracer.ts: the span carrying the flag and
    // everything started under it from then on must not export.
    tracing::subscriber::with_default(subscriber, || {
      futures::executor::block_on(with_span("late-root", Vec::new(), async {
        let span = tracing::Span::current();
        crate::set_span_attributes(&span, &[KeyValue::new("zero_data_retention", true)]);
        with_span("late-child", Vec::new(), async {}).await;
      }));
    });

    let _ = provider.force_flush();
    let spans = exporter.get_finished_spans();
    let count = spans.map(|s| s.len()).unwrap_or(usize::MAX);
    assert_eq!(
      count, 0,
      "late ZDR attribute must suppress export, got {count} spans"
    );
  }

  #[test]
  fn record_span_exception_is_safe_under_zdr() {
    futures::executor::block_on(with_zero_data_retention(true, async {
      let span = tracing::info_span!("manual");
      let error = std::io::Error::other("customer secret boom");
      record_span_exception(&span, &error);
    }));
  }
}
