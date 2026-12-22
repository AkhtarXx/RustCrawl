//! LLM cost calculation, the call ledger and provider metering.
//!
//! Ports:
//! - `apps/api/src/lib/model-prices.ts`: the full pinned `modelPrices` table
//!   (see [`crate::model_prices`]) with per-token costs and token limits.
//! - `apps/api/src/lib/cost-tracking.ts`: [`CostTracking`] (`calls`,
//!   `limit`, `addCall` with [`CostLimitExceededError`], `toJSON` with
//!   NaN-proof sums).
//! - `apps/api/src/scraper/scrapeURL/transformers/llmExtract.ts`: the
//!   `modelCosts` override map, `lookupModelCost`, `calculateCost`,
//!   `getModelLimits` and `warnedUnpricedModels`.
//! - The provider-usage accounting the original did through the AI SDK's
//!   `usage` / telemetry hooks: [`MeteringEvent`] records every provider
//!   attempt (success, transient retry, cancellation, missing usage, failure)
//!   so retries and partial jobs retain their usage instead of dropping it.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

/// One entry of `modelPrices`, restricted to the fields the ported code
/// reads: the token limits and the per-token costs.
#[derive(Debug, Clone, Copy)]
pub struct ModelPrice {
  pub litellm_provider: &'static str,
  pub max_tokens: Option<u64>,
  pub max_input_tokens: Option<u64>,
  pub max_output_tokens: Option<u64>,
  pub input_cost_per_token: Option<f64>,
  pub output_cost_per_token: Option<f64>,
}

/// `modelPriceByName.get(model)`: exact lookup against the pinned table.
pub fn model_price_by_name(model: &str) -> Option<&'static ModelPrice> {
  crate::model_prices::lookup_model_price(model)
}

/// Token usage of one provider call (`{ input, output }` in `CostTracking`'s
/// `tokens` field, `inputTokens` / `outputTokens` in the AI SDK result).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenUsage {
  pub input: u64,
  pub output: u64,
}

impl TokenUsage {
  pub const fn new(input: u64, output: u64) -> Self {
    Self { input, output }
  }

  pub const fn total(self) -> u64 {
    self.input.saturating_add(self.output)
  }
}

/// `CostLimitExceededError` from `lib/cost-tracking.ts`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Cost limit exceeded")]
pub struct CostLimitExceededError;

/// One entry of [`CostTracking::calls`].
#[derive(Debug, Clone)]
pub struct CostCall {
  /// Always `"other"` in the original; kept as a field so `toJSON` mirrors
  /// the original call shape.
  pub call_type: String,
  pub metadata: Map<String, Value>,
  pub cost: f64,
  pub model: String,
  pub tokens: Option<TokenUsage>,
  /// Captured call site (`new Error().stack` in the original).
  pub stack: String,
}

impl CostCall {
  /// An `"other"` call with empty metadata.
  pub fn other(model: impl Into<String>, cost: f64) -> Self {
    Self {
      call_type: "other".to_string(),
      metadata: Map::new(),
      cost,
      model: model.into(),
      tokens: None,
      stack: String::new(),
    }
  }

  pub fn with_metadata(mut self, metadata: Map<String, Value>) -> Self {
    self.metadata = metadata;
    self
  }

  pub fn with_tokens(mut self, tokens: TokenUsage) -> Self {
    self.tokens = Some(tokens);
    self
  }

  fn to_json_value(&self) -> Value {
    let mut out = Map::new();
    out.insert("type".into(), Value::String(self.call_type.clone()));
    out.insert("metadata".into(), Value::Object(self.metadata.clone()));
    out.insert("cost".into(), finite_or_null(self.cost));
    out.insert("model".into(), Value::String(self.model.clone()));
    if let Some(tokens) = self.tokens {
      out.insert(
        "tokens".into(),
        json!({ "input": tokens.input, "output": tokens.output }),
      );
    }
    out.insert("stack".into(), Value::String(self.stack.clone()));
    Value::Object(out)
  }
}

/// What happened to one provider attempt. The four cases the ledger must
/// distinguish are success, a transient/fallback retry, cancellation
/// (timeout/abort) and a successful response that omitted usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeteringOutcome {
  Success,
  Retry,
  Cancelled,
  MissingUsage,
  Failed,
}

impl MeteringOutcome {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Success => "success",
      Self::Retry => "retry",
      Self::Cancelled => "cancelled",
      Self::MissingUsage => "missing_usage",
      Self::Failed => "failed",
    }
  }
}

/// One metered provider attempt. Events are recorded even when no billable
/// call is added (retries, cancellations, failures) so partial jobs and
/// retries preserve what happened to provider usage.
#[derive(Debug, Clone)]
pub struct MeteringEvent {
  pub model: String,
  pub outcome: MeteringOutcome,
  /// `None` means the provider omitted usage (or the attempt never produced
  /// a completion).
  pub tokens: Option<TokenUsage>,
  pub cost: f64,
  /// `gcDetails` / retry reason (`generateObject`, `generateObject fallback`,
  /// `repairConfig`, `client retry`, `timeout`, ...).
  pub details: Option<String>,
  /// HTTP status of the attempt, when one was received.
  pub status: Option<u16>,
  pub metadata: Map<String, Value>,
}

impl MeteringEvent {
  pub fn new(model: impl Into<String>, outcome: MeteringOutcome) -> Self {
    Self {
      model: model.into(),
      outcome,
      tokens: None,
      cost: 0.0,
      details: None,
      status: None,
      metadata: Map::new(),
    }
  }

  pub fn with_tokens(mut self, tokens: TokenUsage) -> Self {
    self.tokens = Some(tokens);
    self
  }

  pub fn with_cost(mut self, cost: f64) -> Self {
    self.cost = cost;
    self
  }

  pub fn with_details(mut self, details: impl Into<String>) -> Self {
    self.details = Some(details.into());
    self
  }

  pub fn with_status(mut self, status: u16) -> Self {
    self.status = Some(status);
    self
  }

  pub fn with_metadata(mut self, metadata: Map<String, Value>) -> Self {
    self.metadata = metadata;
    self
  }

  /// Whether the provider omitted usage for this attempt.
  pub fn usage_missing(&self) -> bool {
    self.tokens.is_none()
  }

  pub fn to_json(&self) -> Value {
    let mut out = Map::new();
    out.insert("model".into(), Value::String(self.model.clone()));
    out.insert(
      "outcome".into(),
      Value::String(self.outcome.as_str().into()),
    );
    out.insert(
      "tokens".into(),
      match self.tokens {
        Some(tokens) => json!({ "input": tokens.input, "output": tokens.output }),
        None => Value::Null,
      },
    );
    out.insert("usageMissing".into(), Value::Bool(self.tokens.is_none()));
    out.insert("cost".into(), finite_or_null(self.cost));
    out.insert(
      "details".into(),
      self
        .details
        .clone()
        .map(Value::String)
        .unwrap_or(Value::Null),
    );
    out.insert(
      "status".into(),
      self.status.map(|s| json!(s)).unwrap_or(Value::Null),
    );
    out.insert("metadata".into(), Value::Object(self.metadata.clone()));
    Value::Object(out)
  }
}

/// `nanProof` from `lib/cost-tracking.ts`: `Number.isNaN(n ?? 0) ? 0 : (n ?? 0)`.
fn nan_proof(value: f64) -> f64 {
  if value.is_nan() { 0.0 } else { value }
}

fn finite_or_null(value: f64) -> Value {
  serde_json::Number::from_f64(value)
    .map(Value::Number)
    .unwrap_or(Value::Null)
}

/// `CostTracking` from `lib/cost-tracking.ts` plus the metering event log.
#[derive(Debug, Default, Clone)]
pub struct CostTracking {
  pub calls: Vec<CostCall>,
  pub events: Vec<MeteringEvent>,
  pub limit: Option<f64>,
}

impl CostTracking {
  /// `new CostTracking(limit)`.
  pub fn new(limit: Option<f64>) -> Self {
    Self {
      calls: Vec::new(),
      events: Vec::new(),
      limit,
    }
  }

  /// A ledger with a dollar limit; adding a call whose cumulative cost
  /// exceeds it returns [`CostLimitExceededError`].
  pub fn with_limit(limit: f64) -> Self {
    Self::new(Some(limit))
  }

  /// `addCall`: records the call (capturing the call site) and enforces the
  /// limit against the cumulative `totalCost`.
  #[track_caller]
  pub fn add_call(&mut self, mut call: CostCall) -> Result<(), CostLimitExceededError> {
    if call.stack.is_empty() {
      let location = std::panic::Location::caller();
      call.stack = format!(
        "{}:{}:{}",
        location.file(),
        location.line(),
        location.column()
      );
    }
    self.calls.push(call);
    if let Some(limit) = self.limit
      && self.total_cost() > limit
    {
      return Err(CostLimitExceededError);
    }
    Ok(())
  }

  /// Convenience for the `{type:"other", model, cost, tokens, metadata}`
  /// calls every `addCall` site in `llmExtract.ts` / `query.ts` uses.
  pub fn add_other_call(
    &mut self,
    model: &str,
    cost: f64,
    tokens: Option<TokenUsage>,
    metadata: Map<String, Value>,
  ) -> Result<(), CostLimitExceededError> {
    let mut call = CostCall::other(model, cost).with_metadata(metadata);
    if let Some(tokens) = tokens {
      call = call.with_tokens(tokens);
    }
    self.add_call(call)
  }

  /// Records a metering event. Successful attempts (including successful
  /// responses with missing usage, billed as $0 like `calculateCost`) also
  /// add a [`CostCall`]; retries, cancellations and failures only add the
  /// event so the ledger totals stay identical to the original.
  pub fn record_event(&mut self, event: MeteringEvent) -> Result<(), CostLimitExceededError> {
    let billable = matches!(
      event.outcome,
      MeteringOutcome::Success | MeteringOutcome::MissingUsage
    );
    let call = billable.then(|| {
      let mut call =
        CostCall::other(event.model.clone(), event.cost).with_metadata(event.metadata.clone());
      if let Some(tokens) = event.tokens {
        call = call.with_tokens(tokens);
      }
      call
    });
    self.events.push(event);
    if let Some(call) = call {
      self.add_call(call)?;
    }
    Ok(())
  }

  /// Records a provider attempt whose response carried usage. A missing
  /// `usage` field is recorded as [`MeteringOutcome::MissingUsage`] with a $0
  /// call, exactly as the original's `result.usage?.inputTokens ?? 0`
  /// accounting priced it.
  pub fn record_usage(
    &mut self,
    model: &str,
    usage: Option<TokenUsage>,
    details: impl Into<String>,
    metadata: Map<String, Value>,
  ) -> Result<(), CostLimitExceededError> {
    let details = details.into();
    let (outcome, tokens, cost) = match usage {
      Some(tokens) => (
        MeteringOutcome::Success,
        Some(tokens),
        calculate_cost(model, tokens.input, tokens.output),
      ),
      None => (MeteringOutcome::MissingUsage, None, 0.0),
    };
    self.record_event(
      MeteringEvent::new(model, outcome)
        .with_tokens_opt(tokens)
        .with_cost(cost)
        .with_details(details)
        .with_metadata(metadata),
    )
  }

  pub fn record_retry(
    &mut self,
    model: &str,
    status: Option<u16>,
    details: impl Into<String>,
    metadata: Map<String, Value>,
  ) -> Result<(), CostLimitExceededError> {
    let mut event = MeteringEvent::new(model, MeteringOutcome::Retry)
      .with_details(details)
      .with_metadata(metadata);
    if let Some(status) = status {
      event = event.with_status(status);
    }
    self.record_event(event)
  }

  pub fn record_cancelled(
    &mut self,
    model: &str,
    details: impl Into<String>,
    metadata: Map<String, Value>,
  ) -> Result<(), CostLimitExceededError> {
    self.record_event(
      MeteringEvent::new(model, MeteringOutcome::Cancelled)
        .with_details(details)
        .with_metadata(metadata),
    )
  }

  pub fn record_failed(
    &mut self,
    model: &str,
    status: Option<u16>,
    details: impl Into<String>,
    metadata: Map<String, Value>,
  ) -> Result<(), CostLimitExceededError> {
    let mut event = MeteringEvent::new(model, MeteringOutcome::Failed)
      .with_details(details)
      .with_metadata(metadata);
    if let Some(status) = status {
      event = event.with_status(status);
    }
    self.record_event(event)
  }

  pub fn other_call_count(&self) -> usize {
    self
      .calls
      .iter()
      .filter(|call| call.call_type == "other")
      .count()
  }

  pub fn other_cost(&self) -> f64 {
    self
      .calls
      .iter()
      .filter(|call| call.call_type == "other")
      .map(|call| nan_proof(call.cost))
      .sum()
  }

  pub fn total_cost(&self) -> f64 {
    self.calls.iter().map(|call| nan_proof(call.cost)).sum()
  }

  /// `toJSON`: `{ calls, otherCallCount, otherCost, totalCost }`.
  pub fn to_json(&self) -> Value {
    let calls: Vec<Value> = self.calls.iter().map(CostCall::to_json_value).collect();
    json!({
      "calls": calls,
      "otherCallCount": self.other_call_count(),
      "otherCost": self.other_cost(),
      "totalCost": self.total_cost(),
    })
  }

  pub fn events(&self) -> &[MeteringEvent] {
    &self.events
  }
}

impl MeteringEvent {
  fn with_tokens_opt(mut self, tokens: Option<TokenUsage>) -> Self {
    self.tokens = tokens;
    self
  }
}

/// USD per million tokens; takes precedence over [`model_price_by_name`].
/// Ported from the `modelCosts` map in `transformers/llmExtract.ts`.
#[derive(Debug, Clone, Copy)]
struct ModelCost {
  input_cost: f64,
  output_cost: f64,
}

const fn cost(input_cost: f64, output_cost: f64) -> Option<ModelCost> {
  Some(ModelCost {
    input_cost,
    output_cost,
  })
}

fn model_cost_override(model: &str) -> Option<ModelCost> {
  match model {
    "gpt-4o-mini" => cost(0.15, 0.6),
    "gpt-4o" => cost(2.5, 10.0),
    "gpt-4.1" => cost(2.0, 8.0),
    "gpt-4.1-mini" => cost(0.4, 1.6),
    "o3-mini" => cost(1.1, 4.4),
    "gpt-5" => cost(1.25, 10.0),
    "gpt-5-mini" => cost(0.25, 2.0),
    "gpt-5-nano" => cost(0.05, 0.4),
    "google/gemini-2.0-flash-001" => cost(0.15, 0.6),
    "gemini-2.0-flash" => cost(0.15, 0.6),
    "gemini-2.5-flash-lite" => cost(0.1, 0.4),
    "grok-4-1-fast-non-reasoning" => cost(0.2, 0.5),
    "deepseek/deepseek-r1" => cost(0.55, 2.19),
    "google/gemini-2.0-flash-thinking-exp:free" => cost(0.55, 2.19),
    _ => None,
  }
}

/// `lookupModelCost`: callers pass both bare ids and provider-prefixed ones,
/// so both the full name and the part after the first `/` are tried — first
/// against `modelCosts`, then against `modelPrices` (converted from
/// per-token to per-million units).
fn lookup_model_cost(model: &str) -> Option<ModelCost> {
  let stripped = match model.find('/') {
    Some(slash) => model.get(slash.saturating_add(1)..),
    None => None,
  };
  let candidates = [Some(model), stripped];

  for candidate in candidates.iter().flatten().copied() {
    if let Some(found) = model_cost_override(candidate) {
      return Some(found);
    }
  }
  for candidate in candidates.iter().flatten().copied() {
    if let Some(found) = model_price_by_name(candidate)
      && let (Some(input), Some(output)) = (found.input_cost_per_token, found.output_cost_per_token)
    {
      return Some(ModelCost {
        input_cost: input * 1_000_000.0,
        output_cost: output * 1_000_000.0,
      });
    }
  }
  None
}

/// The resolved USD-per-million input/output prices for a model, including
/// the `gemini-2.5-pro` tier selection at `input_tokens`.
pub fn lookup_model_cost_per_million(model: &str, input_tokens: u64) -> Option<(f64, f64)> {
  let mut model_cost = lookup_model_cost(model);
  // gemini-2.5-pro-exp-03-25 pricing
  if model.contains("gemini-2.5-pro") {
    model_cost = if input_tokens <= 200_000 {
      cost(1.25, 10.0)
    } else {
      cost(2.5, 15.0)
    };
  }
  model_cost.map(|cost| (cost.input_cost, cost.output_cost))
}

/// `calculateCost` from `transformers/llmExtract.ts`: the cost in USD of one
/// LLM call, with the gemini-2.5-pro tiered pricing applied on top of the
/// table lookups. Unpriced models record $0 and warn once per model per
/// process, like `warnedUnpricedModels`.
pub fn calculate_cost(model: &str, input_tokens: u64, output_tokens: u64) -> f64 {
  let Some(model_cost) = lookup_model_cost_per_million(model, input_tokens) else {
    warn_unpriced_model(model);
    return 0.0;
  };

  (input_tokens as f64 * model_cost.0 + output_tokens as f64 * model_cost.1) / 1_000_000.0
}

/// Once per model per process: an unpriced model is a table gap, and every
/// call to it records $0.
fn warn_unpriced_model(model: &str) {
  static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
  let Ok(mut warned) = WARNED.get_or_init(|| Mutex::new(HashSet::new())).lock() else {
    return;
  };
  if warned.insert(model.to_string()) {
    tracing::warn!(
      module = "llmExtract",
      method = "calculateCost",
      model,
      "No price for model, recording LLM call cost as $0"
    );
  }
}

/// Token limits for a model, from `getModelLimits` in
/// `transformers/llmExtract.ts` (default fallback 8192 / 4096 / 12 288; a
/// zero or missing field falls back to `max_tokens`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLimits {
  pub max_input_tokens: u64,
  pub max_output_tokens: u64,
  pub max_tokens: u64,
}

pub fn get_model_limits(model: &str) -> ModelLimits {
  match model_price_by_name(model) {
    None => ModelLimits {
      max_input_tokens: 8192,
      max_output_tokens: 4096,
      max_tokens: 12_288,
    },
    Some(entry) => {
      let max_tokens = entry.max_tokens.unwrap_or(12_288);
      ModelLimits {
        max_input_tokens: entry
          .max_input_tokens
          .filter(|v| *v != 0)
          .unwrap_or(max_tokens),
        max_output_tokens: entry
          .max_output_tokens
          .filter(|v| *v != 0)
          .unwrap_or(max_tokens),
        max_tokens,
      }
    }
  }
}

/// `modelPriceByName.get(modelId)?.max_input_tokens` — the context-window
/// bound `generateCompletions` and `query.ts` trim content against.
pub fn max_input_tokens(model: &str) -> Option<u64> {
  model_price_by_name(model).and_then(|entry| entry.max_input_tokens)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn assert_close(actual: f64, expected: f64) {
    assert!(
      (actual - expected).abs() < 1e-9,
      "expected {expected}, got {actual}"
    );
  }

  #[test]
  fn pinned_price_table_carries_every_upstream_entry() {
    assert_eq!(crate::model_prices::MODEL_PRICE_COUNT, 1698);
    assert_eq!(crate::model_prices::MODEL_PRICES.len(), 1698);
    // sorted + lookup agrees with every key
    let mut previous: Option<&str> = None;
    for (key, price) in crate::model_prices::MODEL_PRICES {
      if let Some(prev) = previous {
        assert!(prev < *key, "table not sorted: {prev:?} >= {key:?}");
      }
      previous = Some(key);
      let found = model_price_by_name(key).expect("entry must be found");
      assert_eq!(found.input_cost_per_token, price.input_cost_per_token);
    }
    assert!(model_price_by_name("not-a-pinned-model").is_none());
  }

  #[test]
  fn upstream_calculate_cost_cases() {
    // [model, $ per 1M input tokens, $ per 1M output tokens]
    let cases: &[(&str, f64, f64)] = &[
      ("gpt-4o", 2.5, 10.0),
      ("openai/gpt-4o", 2.5, 10.0),
      ("gpt-4o-mini", 0.15, 0.6),
      ("gpt-4.1", 2.0, 8.0),
      ("gpt-4.1-mini", 0.4, 1.6),
      ("o3-mini", 1.1, 4.4),
      ("openai/o3-mini", 1.1, 4.4),
      ("gemini-2.5-flash-lite", 0.1, 0.4),
      ("google/gemini-2.5-flash-lite", 0.1, 0.4),
      ("gemini-3.5-flash", 1.5, 9.0),
      ("gemini-3.5-flash-lite", 0.3, 2.5),
      ("gpt-5-mini", 0.25, 2.0),
      (
        "fireworks_ai/accounts/fireworks/models/gpt-oss-20b",
        0.05,
        0.2,
      ),
    ];
    for (model, input_per_m, output_per_m) in cases {
      assert_close(calculate_cost(model, 1_000_000, 0), *input_per_m);
      assert_close(calculate_cost(model, 0, 1_000_000), *output_per_m);
    }
  }

  #[test]
  fn override_table_takes_precedence_and_mixed_usage_is_linear() {
    assert_close(calculate_cost("gpt-4o-mini", 100_000, 10_000), 0.021);
    assert_close(calculate_cost("gpt-4.1", 0, 1_000_000), 8.0);
    assert_close(calculate_cost("gpt-4.1-mini", 500_000, 500_000), 1.0);
    assert_close(calculate_cost("gpt-5-nano", 1_000_000, 1_000_000), 0.45);
    // mixed input/output with provider alias: 300k input * $2.5/M + 200k output * $10/M
    assert_close(calculate_cost("openai/gpt-4o", 300_000, 200_000), 2.75);
  }

  #[test]
  fn provider_prefixes_are_stripped_and_table_backs_the_override_map() {
    assert_close(
      calculate_cost("google/gemini-2.0-flash-001", 1_000_000, 0),
      0.15,
    );
    assert_close(calculate_cost("deepseek/deepseek-r1", 0, 1_000_000), 2.19);
    assert_close(
      calculate_cost("google/gemini-2.0-flash-thinking-exp:free", 1_000_000, 0),
      0.55,
    );
    // gpt-4 has no modelCosts entry; per-token costs are converted to
    // per-million units (input $30, output $60 per million tokens).
    assert_close(calculate_cost("gpt-4", 1_000_000, 1_000_000), 90.0);
    assert_close(calculate_cost("gpt-4-turbo", 1_000_000, 0), 10.0);
    assert_close(calculate_cost("gpt-3.5-turbo", 1_000_000, 0), 1.5);
    // gpt-4.1-nano is only in model-prices.ts.
    assert_close(calculate_cost("gpt-4.1-nano", 1_000_000, 1_000_000), 0.5);
    let price = model_price_by_name("gpt-4.1-nano").expect("pinned entry");
    assert_close(
      price.input_cost_per_token.unwrap_or_default() * 1_000_000.0,
      0.1,
    );
    assert_close(
      price.output_cost_per_token.unwrap_or_default() * 1_000_000.0,
      0.4,
    );
  }

  #[test]
  fn gemini_25_pro_is_tiered_at_200k_input_tokens() {
    assert_close(calculate_cost("gemini-2.5-pro", 200_000, 0), 0.25);
    assert_close(calculate_cost("gemini-2.5-pro", 200_000, 1_000_000), 10.25);
    assert_close(calculate_cost("gemini-2.5-pro", 200_001, 0), 0.5000025);
    assert_close(
      calculate_cost("gemini-2.5-pro", 200_001, 1_000_000),
      15.5000025,
    );
  }

  #[test]
  fn unknown_models_cost_zero() {
    assert_close(calculate_cost("totally-unknown-model", 123_456, 789), 0.0);
  }

  #[test]
  fn model_limits_default_like_the_original() {
    let limits = get_model_limits("gpt-4o-mini");
    assert_eq!(limits.max_input_tokens, 128_000);
    assert_eq!(limits.max_output_tokens, 16_384);
    assert_eq!(limits.max_tokens, 16_384);

    let limits = get_model_limits("unknown-model");
    assert_eq!(limits.max_input_tokens, 8192);
    assert_eq!(limits.max_output_tokens, 4096);
    assert_eq!(limits.max_tokens, 12_288);

    let limits = get_model_limits("gpt-4.1");
    assert_eq!(limits.max_input_tokens, 1_047_576);
    assert_eq!(limits.max_output_tokens, 32_768);

    // An entry with no cost fields still has limits (pinned table gap).
    let limits = get_model_limits("gpt-4o-mini-2024-07-18");
    assert!(limits.max_input_tokens > 0);
  }

  #[test]
  fn max_input_tokens_follows_the_price_table() {
    assert_eq!(max_input_tokens("gpt-4o-mini"), Some(128_000));
    assert_eq!(max_input_tokens("gpt-5"), Some(400_000));
    assert_eq!(max_input_tokens("unknown-model"), None);
  }

  #[test]
  fn cost_tracking_ledger_matches_upstream_to_json() {
    let mut tracking = CostTracking::new(None);
    tracking
      .add_other_call(
        "gpt-4o-mini",
        0.001,
        Some(TokenUsage::new(100, 50)),
        Map::new(),
      )
      .expect("within limit");
    tracking
      .add_call(CostCall::other("gpt-4o", f64::NAN))
      .expect("within limit");
    let json = tracking.to_json();
    assert_eq!(json.get("otherCallCount"), Some(&json!(2)));
    assert_close(
      json
        .get("otherCost")
        .and_then(Value::as_f64)
        .unwrap_or_default(),
      0.001,
    );
    assert_close(
      json
        .get("totalCost")
        .and_then(Value::as_f64)
        .unwrap_or_default(),
      0.001,
    );
    let calls = json
      .get("calls")
      .and_then(Value::as_array)
      .cloned()
      .unwrap_or_default();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].get("type"), Some(&json!("other")));
    assert_eq!(
      calls[0].get("tokens"),
      Some(&json!({"input": 100, "output": 50}))
    );
    assert!(
      calls[0]
        .get("stack")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    );
    assert_eq!(calls[1].get("cost"), Some(&Value::Null));
  }

  #[test]
  fn cost_tracking_limit_throws_after_push() {
    let mut tracking = CostTracking::with_limit(0.01);
    tracking
      .add_other_call("gpt-4o-mini", 0.005, None, Map::new())
      .expect("below limit");
    let error = tracking
      .add_other_call("gpt-4o-mini", 0.006, None, Map::new())
      .expect_err("over limit");
    assert_eq!(error.to_string(), "Cost limit exceeded");
    // The original pushes the call before checking the limit.
    assert_eq!(tracking.calls.len(), 2);
    assert_close(tracking.total_cost(), 0.011);
  }

  #[test]
  fn metering_events_distinguish_success_retry_cancel_and_missing_usage() {
    let mut tracking = CostTracking::default();
    tracking
      .record_usage(
        "gpt-4o-mini",
        Some(TokenUsage::new(1_000_000, 0)),
        "generateObject",
        Map::new(),
      )
      .expect("success");
    tracking
      .record_retry("gpt-4o-mini", Some(429), "client retry", Map::new())
      .expect("retry");
    tracking
      .record_cancelled("gpt-4o-mini", "timeout", Map::new())
      .expect("cancel");
    tracking
      .record_usage("gpt-4o-mini", None, "generateObject", Map::new())
      .expect("missing usage");

    let outcomes: Vec<MeteringOutcome> = tracking.events().iter().map(|e| e.outcome).collect();
    assert_eq!(
      outcomes,
      vec![
        MeteringOutcome::Success,
        MeteringOutcome::Retry,
        MeteringOutcome::Cancelled,
        MeteringOutcome::MissingUsage,
      ]
    );
    assert_eq!(
      tracking.events()[0].tokens,
      Some(TokenUsage::new(1_000_000, 0))
    );
    assert!(tracking.events()[1].usage_missing());
    assert!(tracking.events()[2].usage_missing());
    assert!(tracking.events()[3].usage_missing());
    // Only the two successful attempts add calls; missing usage bills $0.
    assert_eq!(tracking.calls.len(), 2);
    assert_close(tracking.total_cost(), 0.15);
    let event_json = tracking.events()[3].to_json();
    assert_eq!(event_json.get("outcome"), Some(&json!("missing_usage")));
    assert_eq!(event_json.get("usageMissing"), Some(&json!(true)));
    assert_eq!(event_json.get("cost"), Some(&json!(0.0)));
  }

  #[test]
  fn cost_tracking_usage_events_respect_limit() {
    let mut tracking = CostTracking::with_limit(0.1);
    let error = tracking
      .record_usage(
        "gpt-4o-mini",
        Some(TokenUsage::new(1_000_000, 0)),
        "generateObject",
        Map::new(),
      )
      .expect_err("exceeds limit");
    assert_eq!(error, CostLimitExceededError);
    // The event and call are retained for partial-job accounting.
    assert_eq!(tracking.events.len(), 1);
    assert_eq!(tracking.calls.len(), 1);
  }
}
