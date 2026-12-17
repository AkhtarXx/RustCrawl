//! LLM usage telemetry attributes, ported from
//! `apps/api/src/lib/ai-usage-telemetry.ts` (the xAI X Search tool-fee
//! attributes the original's middleware stamps onto the active doGenerate
//! span) and `apps/api/src/lib/ai-telemetry.ts` (`withLegacyUsageNames`:
//! AI SDK 7 reports `ai.usage.inputTokens` / `outputTokens`, and the legacy
//! `promptTokens` / `completionTokens` names are recorded alongside so spans
//! from before and after the upgrade can be queried alike).
//!
//! Per the original, the values come from the AI SDK's own usage reporting;
//! the `cost_usd` value is whatever [`firecrawl_llm::cost::calculate_cost`]
//! computes — this crate deliberately does not depend on `firecrawl-llm`;
//! the LLM crate calls [`record_llm_usage`] with the numbers it already
//! computed.

use opentelemetry::KeyValue;

use crate::span::set_span_attributes;

/// AI SDK 7 input-token count attribute.
pub const AI_USAGE_INPUT_TOKENS: &str = "ai.usage.inputTokens";
/// Legacy spelling kept by `withLegacyUsageNames` in ai-telemetry.ts.
pub const AI_USAGE_PROMPT_TOKENS: &str = "ai.usage.promptTokens";
/// AI SDK 7 output-token count attribute.
pub const AI_USAGE_OUTPUT_TOKENS: &str = "ai.usage.outputTokens";
/// Legacy spelling kept by `withLegacyUsageNames` in ai-telemetry.ts.
pub const AI_USAGE_COMPLETION_TOKENS: &str = "ai.usage.completionTokens";
/// The model that served the call (AI SDK's `ai.model.id` convention).
pub const AI_MODEL_ID: &str = "ai.model.id";
/// USD cost of the call, from `firecrawl-llm`'s `calculateCost` port
/// (`firecrawl_llm::cost::calculate_cost`); unpriced models record $0.
pub const FIRECRAWL_LLM_COST_USD: &str = "firecrawl.llm.cost_usd";
/// Server-side xAI X Search posts fee (per-billed-item), ported from
/// `toolUsageTelemetryAttributes` in ai-usage-telemetry.ts.
pub const X_SEARCH_POSTS: &str = "firecrawl.llm.tool.x_search_posts";
/// Server-side xAI X Search profiles fee, same source.
pub const X_SEARCH_PROFILES: &str = "firecrawl.llm.tool.x_search_profiles";

/// The attribute key per-call metadata is stamped under, ported from
/// `callTracer` in ai-telemetry.ts (`ai.telemetry.metadata.<key>`).
pub fn telemetry_metadata_key(key: &str) -> String {
  format!("ai.telemetry.metadata.{key}")
}

/// One LLM call's usage: model, token counts and USD cost.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmUsage {
  pub model: String,
  pub input_tokens: u64,
  pub output_tokens: u64,
  pub cost_usd: f64,
}

/// Builds the usage attributes for one LLM call: the AI SDK names, the
/// legacy spellings (like `withLegacyUsageNames`), the model, and the cost.
pub fn llm_usage_attributes(usage: &LlmUsage) -> Vec<KeyValue> {
  vec![
    KeyValue::new(AI_MODEL_ID, usage.model.clone()),
    KeyValue::new(AI_USAGE_INPUT_TOKENS, usage.input_tokens as i64),
    KeyValue::new(AI_USAGE_PROMPT_TOKENS, usage.input_tokens as i64),
    KeyValue::new(AI_USAGE_OUTPUT_TOKENS, usage.output_tokens as i64),
    KeyValue::new(AI_USAGE_COMPLETION_TOKENS, usage.output_tokens as i64),
    KeyValue::new(FIRECRAWL_LLM_COST_USD, usage.cost_usd),
  ]
}

/// Records one LLM call's usage onto the currently active span, the
/// functional port of the `usageTelemetryMiddleware` in
/// ai-usage-telemetry.ts: the original stamps the attributes on the AI SDK's
/// active `ai.*.doGenerate` span; here the caller runs inside the LLM call's
/// span and the attributes land on `tracing::Span::current()`.
pub fn record_llm_usage(usage: &LlmUsage) {
  let span = tracing::Span::current();
  set_span_attributes(&span, &llm_usage_attributes(usage));
}

/// Records xAI X Search per-item tool fees onto the currently active span,
/// ported from `toolUsageTelemetryAttributes` in ai-usage-telemetry.ts (only
/// recorded when the provider billed for X Search items).
pub fn record_x_search_usage(posts: i64, profiles: i64) {
  let span = tracing::Span::current();
  set_span_attributes(
    &span,
    &[
      KeyValue::new(X_SEARCH_POSTS, posts),
      KeyValue::new(X_SEARCH_PROFILES, profiles),
    ],
  );
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn attribute_names_match_the_original() {
    assert_eq!(AI_USAGE_INPUT_TOKENS, "ai.usage.inputTokens");
    assert_eq!(AI_USAGE_PROMPT_TOKENS, "ai.usage.promptTokens");
    assert_eq!(AI_USAGE_OUTPUT_TOKENS, "ai.usage.outputTokens");
    assert_eq!(AI_USAGE_COMPLETION_TOKENS, "ai.usage.completionTokens");
    assert_eq!(AI_MODEL_ID, "ai.model.id");
    assert_eq!(FIRECRAWL_LLM_COST_USD, "firecrawl.llm.cost_usd");
    assert_eq!(X_SEARCH_POSTS, "firecrawl.llm.tool.x_search_posts");
    assert_eq!(X_SEARCH_PROFILES, "firecrawl.llm.tool.x_search_profiles");
  }

  #[test]
  fn usage_attributes_cover_current_and_legacy_names() {
    let usage = LlmUsage {
      model: "gpt-4o-mini".to_string(),
      input_tokens: 1_000,
      output_tokens: 200,
      cost_usd: 0.021,
    };
    let attributes = llm_usage_attributes(&usage);
    let pairs: Vec<(String, opentelemetry::Value)> = attributes
      .iter()
      .map(|kv| (kv.key.as_str().to_string(), kv.value.clone()))
      .collect();
    let value = |name: &str| {
      pairs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
    };
    assert_eq!(
      value(AI_MODEL_ID),
      Some(opentelemetry::Value::String("gpt-4o-mini".into()))
    );
    assert_eq!(
      value(AI_USAGE_INPUT_TOKENS),
      Some(opentelemetry::Value::I64(1_000))
    );
    assert_eq!(
      value(AI_USAGE_PROMPT_TOKENS),
      Some(opentelemetry::Value::I64(1_000))
    );
    assert_eq!(
      value(AI_USAGE_OUTPUT_TOKENS),
      Some(opentelemetry::Value::I64(200))
    );
    assert_eq!(
      value(AI_USAGE_COMPLETION_TOKENS),
      Some(opentelemetry::Value::I64(200))
    );
    assert!(matches!(
      value(FIRECRAWL_LLM_COST_USD),
      Some(opentelemetry::Value::F64(_))
    ));
  }

  #[test]
  fn metadata_keys_are_namespaced() {
    assert_eq!(
      telemetry_metadata_key("function"),
      "ai.telemetry.metadata.function"
    );
  }
}
