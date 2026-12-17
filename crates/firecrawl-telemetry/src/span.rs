//! Span helpers and W3C trace-context propagation, ported from
//! `apps/api/src/lib/otel-tracer.ts`: `withSpan`, `setSpanAttributes`,
//! `recordSpanException`, `serializeTraceContext` and
//! `withTraceContextAsync`.
//!
//! Rust port notes:
//! - `tracing`'s span macros require the span name to be a compile-time
//!   constant, so [`with_span`] creates its span from a fixed callsite
//!   (`firecrawl.span`) and overrides the *exported* OpenTelemetry name via
//!   the `otel.name` field, which `tracing-opentelemetry` 0.34 applies to the
//!   OTel `SpanBuilder` before sampling. The tracing-side callsite name stays
//!   static — the dynamic name is visible in OTel export and in the
//!   `otel.name` field.
//! - Dynamic attributes ride through [`OpenTelemetrySpanExt::set_attribute`],
//!   which routes straight into the OTel span (or its builder) — for ZDR
//!   attributes this is what flags the trace in the core registry
//!   immediately, matching `setSpanAttributes`' live-span behavior.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::future::Future;

use firecrawl_core::telemetry::ZdrContextMarker;
use opentelemetry::context::FutureExt as _;
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::Status;
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
use serde::{Deserialize, Serialize};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::Registry;
use tracing_subscriber::registry::LookupSpan as _;

use crate::zdr::is_zero_data_retention_active;

/// The tracer name shared by every Firecrawl span (`TRACER_NAME` in
/// otel-tracer.ts).
pub const TRACER_NAME: &str = "firecrawl-api";

/// Tracing target for spans created by [`with_span`]/[`start_span`].
const SPAN_TARGET: &str = "firecrawl::span";

/// W3C trace context carrier, ported from `SerializedTraceContext` in
/// `apps/api/src/lib/otel-tracer.ts`: stored on queue jobs so a worker can
/// continue the trace the API request started. Field spellings match the
/// original wire format; `baggage` is carried alongside like the original's
/// propagation inject/extract pair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerializedTraceContext {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub traceparent: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub tracestate: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub baggage: Option<String>,
}

impl Extractor for SerializedTraceContext {
  fn get(&self, key: &str) -> Option<&str> {
    if key.eq_ignore_ascii_case("traceparent") {
      self.traceparent.as_deref()
    } else if key.eq_ignore_ascii_case("tracestate") {
      self.tracestate.as_deref()
    } else if key.eq_ignore_ascii_case("baggage") {
      self.baggage.as_deref()
    } else {
      None
    }
  }

  fn keys(&self) -> Vec<&str> {
    let mut out = Vec::with_capacity(3);
    if self.traceparent.is_some() {
      out.push("traceparent");
    }
    if self.tracestate.is_some() {
      out.push("tracestate");
    }
    if self.baggage.is_some() {
      out.push("baggage");
    }
    out
  }
}

/// Injects the current span's W3C trace context into a serializable carrier,
/// ported from `serializeTraceContext` in otel-tracer.ts. Produces an empty
/// struct when no valid span is active, exactly like the original's
/// `propagation.inject` over an empty carrier.
pub fn serialize_trace_context() -> SerializedTraceContext {
  let context = tracing::Span::current().context();
  let mut carrier = HeaderCarrier::default();
  TraceContextPropagator::new().inject_context(&context, &mut carrier);
  BaggagePropagator::new().inject_context(&context, &mut carrier);

  SerializedTraceContext {
    traceparent: carrier.0.remove("traceparent"),
    tracestate: carrier.0.remove("tracestate"),
    baggage: carrier.0.remove("baggage"),
  }
}

/// Runs `fut` under the trace context a producer serialized onto a job
/// payload, ported from `withTraceContextAsync` in otel-tracer.ts: without a
/// usable `traceparent` it is a plain pass-through. When zero-data-retention
/// is active (task-local scope or ZDR span), the ZDR marker is merged into
/// the extracted context so the core sampler still overrides any sampled
/// remote parent — the `withZeroDataRetention`/`withTraceContextAsync`
/// composition in `scrape-worker.ts` relies on exactly this.
pub async fn with_trace_context_async<F>(
  serialized: Option<&SerializedTraceContext>,
  fut: F,
) -> F::Output
where
  F: Future,
{
  let Some(serialized) = serialized else {
    return fut.await;
  };
  if serialized.traceparent.as_deref().is_none_or(str::is_empty) {
    return fut.await;
  }

  let context = extract_trace_context(serialized);
  fut.with_context(context).await
}

fn extract_trace_context(serialized: &SerializedTraceContext) -> Context {
  // Extract with a fresh base context (not the ambient one) so a malformed
  // carrier cannot inherit an unrelated active span as its parent.
  let base = TraceContextPropagator::new().extract_with_context(&Context::new(), serialized);
  let context = BaggagePropagator::new().extract_with_context(&base, serialized);
  if is_zero_data_retention_active() {
    context.with_value(ZdrContextMarker)
  } else {
    context
  }
}

/// Creates a `tracing` span whose exported OTel name is `name`, applying
/// `attributes` up front. `kind` is the OTel span kind ("server", "client",
/// ...) recorded through the `otel.kind` field. When the caller runs inside a
/// zero-data-retention scope the span carries `zero_data_retention = true`,
/// so the core sampler drops it and its whole trace, like the original's
/// `withZeroDataRetention`-wrapped `withSpan`.
pub fn start_span(name: &str, kind: Option<&str>, attributes: Vec<KeyValue>) -> tracing::Span {
  // The callsite name is compile-time-only in tracing; the exported OTel name
  // is overridden via the `otel.name` field handled by tracing-opentelemetry.
  let span = tracing::info_span!(
    target: SPAN_TARGET,
    "firecrawl.span",
    "otel.name" = tracing::field::Empty,
    "otel.kind" = tracing::field::Empty,
  );
  let _ = span.record("otel.name", name);
  if let Some(kind) = kind {
    let _ = span.record("otel.kind", kind);
  }

  let mut attributes = attributes;
  if is_zero_data_retention_active() {
    attributes.push(KeyValue::new("zero_data_retention", true));
  }
  set_span_attributes(&span, &attributes);
  span
}

/// Sets attributes on a live span, ported from `setSpanAttributes` in
/// otel-tracer.ts. A `zero_data_retention`/`*.zero_data_retention` value
/// additionally flags the span's trace in the core ZDR registry right away
/// (the OTel span is the core module's `ZdrSpan`, whose `set_attribute`
/// marks the registry), covering everything started under it from now on.
pub fn set_span_attributes(span: &tracing::Span, attributes: &[KeyValue]) {
  for attribute in attributes {
    span.set_attribute(attribute.key.clone(), attribute.value.clone());
  }
}

/// Marks a span as failed with the error as an `exception` event, ported from
/// `recordSpanException` in otel-tracer.ts for failures that are handled
/// rather than returned out of [`with_span_result`]. The wrapper keeps the
/// error status this sets (the original's `erroredSpans` WeakSet behavior —
/// implemented here as a marker in the span's registry extensions).
pub fn record_span_exception(span: &tracing::Span, error: &(dyn StdError + 'static)) {
  mark_span_errored(span);
  span.add_event("exception", exception_event_attributes(None, error));
  span.set_status(Status::error(error.to_string()));
}

/// [`record_span_exception`] with a concrete error type, so the OTel
/// exception event can also carry `exception.type` (the Rust analog of the
/// original's `err.name`).
pub fn record_span_exception_typed<E>(span: &tracing::Span, error: &E)
where
  E: StdError + 'static,
{
  mark_span_errored(span);
  span.add_event(
    "exception",
    exception_event_attributes(Some(std::any::type_name::<E>()), error),
  );
  span.set_status(Status::error(error.to_string()));
}

/// Runs `fut` inside a new span, ported from the non-throwing half of
/// `withSpan` in otel-tracer.ts: the span completes with `Status::Ok` unless
/// [`record_span_exception`] marked it failed while running.
pub async fn with_span<F>(name: &str, attributes: Vec<KeyValue>, fut: F) -> F::Output
where
  F: Future,
{
  let span = start_span(name, None, attributes);
  let output = fut.instrument(span.clone()).await;
  if !span_is_errored(&span) {
    span.set_status(Status::Ok);
  }
  output
}

/// Runs a `Result`-producing future inside a new span, ported from
/// `withSpan`'s try/catch in otel-tracer.ts: `Ok` sets `Status::Ok`,
/// `Err` records the exception event and sets `Status::Error` with the
/// error's message, then returns the error untouched.
pub async fn with_span_result<F, T, E>(
  name: &str,
  attributes: Vec<KeyValue>,
  fut: F,
) -> Result<T, E>
where
  F: Future<Output = Result<T, E>>,
  E: StdError + 'static,
{
  let span = start_span(name, None, attributes);
  let output = fut.instrument(span.clone()).await;
  match output {
    Ok(value) => {
      if !span_is_errored(&span) {
        span.set_status(Status::Ok);
      }
      Ok(value)
    }
    Err(error) => {
      record_span_exception_typed(&span, &error);
      Err(error)
    }
  }
}

/// The `erroredSpans` WeakSet marker: stored in the span's registry
/// extensions (the same mechanism `firecrawl-core`'s `ZdrLayer` uses) so
/// [`with_span`] does not overwrite a manually recorded error status with
/// `Status::Ok`.
#[derive(Debug)]
pub(crate) struct SpanErrored;

pub(crate) fn mark_span_errored(span: &tracing::Span) {
  span.with_subscriber(|(id, dispatch)| {
    if let Some(registry) = dispatch.downcast_ref::<Registry>()
      && let Some(data) = registry.span(id)
    {
      data.extensions_mut().insert(SpanErrored);
    }
  });
}

pub(crate) fn span_is_errored(span: &tracing::Span) -> bool {
  span
    .with_subscriber(|(id, dispatch)| {
      dispatch
        .downcast_ref::<Registry>()
        .and_then(|registry| registry.span(id))
        .is_some_and(|data| data.extensions().get::<SpanErrored>().is_some())
    })
    .unwrap_or(false)
}

fn exception_event_attributes(ty: Option<&str>, error: &(dyn StdError + 'static)) -> Vec<KeyValue> {
  let mut attributes = Vec::with_capacity(3);
  if let Some(ty) = ty {
    attributes.push(KeyValue::new("exception.type", ty.to_string()));
  }
  attributes.push(KeyValue::new("exception.message", error.to_string()));
  let chain = source_chain(error);
  if !chain.is_empty() {
    // The original puts the exception's stack on the event; Rust errors carry
    // their cause chain instead, rendered like the original's
    // "Caused by:" stack lines (capped at five like `causesOf`).
    attributes.push(KeyValue::new("exception.stacktrace", chain));
  }
  attributes
}

fn source_chain(error: &(dyn StdError + 'static)) -> String {
  let mut parts = Vec::new();
  let mut source = error.source();
  while let Some(err) = source
    && parts.len() < 5
  {
    parts.push(format!("Caused by: {err}"));
    source = err.source();
  }
  parts.join("\n")
}

#[derive(Debug, Default)]
struct HeaderCarrier(HashMap<String, String>);

impl Injector for HeaderCarrier {
  fn set(&mut self, key: &str, value: String) {
    self.0.insert(key.to_ascii_lowercase(), value);
  }
}

#[cfg(test)]
mod tests {
  use firecrawl_core::telemetry::{
    ZdrLayer, build_resource, build_zdr_tracer_provider, sampler_from_env,
  };
  use opentelemetry::trace::{TraceId, TracerProvider as _};
  use opentelemetry_sdk::trace::InMemorySpanExporter;
  use tracing_subscriber::layer::SubscriberExt as _;

  use super::*;
  use crate::zdr::with_zero_data_retention;

  #[derive(Debug, PartialEq, Eq, thiserror::Error)]
  #[error("test failure: {0}")]
  struct TestFailure(String);

  fn setup() -> (
    InMemorySpanExporter,
    firecrawl_core::telemetry::ZdrTracerProvider,
    tracing::subscriber::DefaultGuard,
  ) {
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
    let guard = tracing::subscriber::set_default(subscriber);
    (exporter, provider, guard)
  }

  fn exported_names(exporter: &InMemorySpanExporter) -> Vec<String> {
    exporter
      .get_finished_spans()
      .map(|spans| {
        spans
          .iter()
          .map(|span| span.name.to_string())
          .collect::<Vec<_>>()
      })
      .unwrap_or_default()
  }

  #[test]
  fn serialized_trace_context_round_trips_through_the_wire_format() {
    let raw = r#"{"traceparent":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01","tracestate":"vendor=value","baggage":"k=v"}"#;
    let serialized: SerializedTraceContext = serde_json::from_str(raw).unwrap_or_default();
    assert_eq!(
      serialized.traceparent.as_deref(),
      Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
    );
    assert_eq!(serialized.tracestate.as_deref(), Some("vendor=value"));
    assert_eq!(serialized.baggage.as_deref(), Some("k=v"));
    assert_eq!(
      serde_json::to_value(&serialized).unwrap_or(serde_json::Value::Null),
      serde_json::from_str::<serde_json::Value>(raw).unwrap_or(serde_json::Value::Null)
    );
  }

  // These tests end recorded spans (or emit log records) *inside* the
  // executor: opentelemetry_sdk 0.33's Simple processors export synchronously
  // via an internal `futures_executor::block_on`, which cannot nest inside
  // `futures::executor::block_on`. Tokio's runtime does not hold
  // futures-executor's thread-local enter guard, so `#[tokio::test]` runs the
  // same in-memory export path safely.
  #[tokio::test]
  async fn serialize_and_continue_yields_the_same_trace_id() {
    let (exporter, provider, _guard) = setup();

    let serialized = {
      let root = start_span("http.request", Some("server"), Vec::new());
      let context = root.in_scope(serialize_trace_context);
      drop(root);
      context
    };
    let traceparent = serialized.traceparent.clone().unwrap_or_default();
    let expected_trace = traceparent
      .get(3..35)
      .and_then(|hex| TraceId::from_hex(hex).ok())
      .filter(|id| *id != TraceId::INVALID);
    assert!(
      expected_trace.is_some(),
      "serialize must produce a traceparent"
    );

    with_trace_context_async(Some(&serialized), async {
      with_span("scrape.job", Vec::new(), async {}).await;
    })
    .await;

    let _ = provider.force_flush();
    let spans = exporter.get_finished_spans().unwrap_or_default();
    assert_eq!(spans.len(), 2, "root + continued child");
    for span in &spans {
      assert_eq!(Some(span.span_context.trace_id()), expected_trace);
    }
    assert!(spans.iter().any(|span| span.name.as_ref() == "scrape.job"));
  }

  #[test]
  fn without_traceparent_the_future_runs_unwrapped() {
    let empty = SerializedTraceContext::default();
    let output = futures::executor::block_on(with_trace_context_async(Some(&empty), async { 41 }));
    assert_eq!(output, 41);
    assert!(futures::executor::block_on(with_trace_context_async(
      None,
      async { true }
    )));
  }

  #[test]
  fn zdr_context_wins_over_a_sampled_remote_parent() {
    let (exporter, provider, _guard) = setup();

    let serialized = SerializedTraceContext {
      traceparent: Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_string()),
      tracestate: None,
      baggage: None,
    };

    futures::executor::block_on(with_zero_data_retention(true, async {
      with_trace_context_async(Some(&serialized), async {
        with_span("zdr-continued", Vec::new(), async {}).await;
      })
      .await;
    }));

    let _ = provider.force_flush();
    assert!(
      exported_names(&exporter).is_empty(),
      "ZDR must override a sampled remote parent"
    );
  }

  #[tokio::test]
  async fn with_span_result_sets_ok_status_and_the_dynamic_name() {
    let (exporter, provider, _guard) = setup();

    let outcome = with_span_result(
      "scrape.job",
      vec![KeyValue::new("worker.job_id", "job-1")],
      async { Ok::<_, TestFailure>(5) },
    )
    .await;
    assert_eq!(outcome, Ok(5));

    let _ = provider.force_flush();
    let spans = exporter.get_finished_spans().unwrap_or_default();
    assert_eq!(spans.len(), 1);
    if let Some(span) = spans.first() {
      assert_eq!(span.name, "scrape.job");
      assert_eq!(span.status, Status::Ok);
      assert!(
        span
          .attributes
          .iter()
          .any(|kv| kv.key.as_str() == "worker.job_id")
      );
    }
  }

  #[tokio::test]
  async fn with_span_result_records_the_exception_on_error() {
    let (exporter, provider, _guard) = setup();

    let outcome = with_span_result("scrape.job", Vec::new(), async {
      Err::<(), _>(TestFailure("engine exploded".to_string()))
    })
    .await;
    assert!(outcome.is_err());

    let _ = provider.force_flush();
    let spans = exporter.get_finished_spans().unwrap_or_default();
    assert_eq!(spans.len(), 1);
    if let Some(span) = spans.first() {
      assert!(matches!(span.status, Status::Error { .. }));
      assert_eq!(span.name, "scrape.job");
      assert!(
        span
          .events
          .iter()
          .any(|event| event.name.as_ref() == "exception")
      );
    }
  }

  #[tokio::test]
  async fn manual_record_span_exception_survives_an_ok_completion() {
    let (exporter, provider, _guard) = setup();

    // The original's `erroredSpans` behavior: a handled failure recorded on
    // the span keeps Status::Error even though withSpan's body returns Ok.
    let outcome = with_span_result("handled", Vec::new(), async {
      record_span_exception(
        &tracing::Span::current(),
        &TestFailure("handled failure".to_string()),
      );
      Ok::<(), TestFailure>(())
    })
    .await;
    assert_eq!(outcome, Ok(()));

    let _ = provider.force_flush();
    let spans = exporter.get_finished_spans().unwrap_or_default();
    assert_eq!(spans.len(), 1);
    if let Some(span) = spans.first() {
      assert!(
        matches!(span.status, Status::Error { .. }),
        "manual error status must not be overwritten with Ok"
      );
    }
  }

  #[test]
  fn set_span_attributes_reaches_the_exported_span() {
    let (exporter, provider, _guard) = setup();

    let span = start_span("attr-check", None, Vec::new());
    set_span_attributes(&span, &[KeyValue::new("some.attr", "value")]);
    drop(span);

    let _ = provider.force_flush();
    let spans = exporter.get_finished_spans().unwrap_or_default();
    assert_eq!(spans.len(), 1);
    if let Some(span) = spans.first() {
      assert!(
        span
          .attributes
          .iter()
          .any(|kv| kv.key.as_str() == "some.attr")
      );
    }
  }

  #[test]
  fn zdr_scope_adds_the_zdr_attribute_to_wrapped_spans() {
    let (exporter, provider, _guard) = setup();

    futures::executor::block_on(with_zero_data_retention(true, async {
      with_span("zdr-op", Vec::new(), async {}).await;
    }));

    let _ = provider.force_flush();
    assert!(
      exported_names(&exporter).is_empty(),
      "spans started inside a ZDR scope must not export"
    );
  }

  #[test]
  fn span_errored_marker_only_applies_to_marked_spans() {
    let span = tracing::Span::none();
    assert!(!span_is_errored(&span));
  }
}
