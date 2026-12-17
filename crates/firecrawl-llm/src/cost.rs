//! LLM cost calculation, ported from `apps/api/src/lib/model-prices.ts`
//! (the per-token price table, thinned to the models the ported code paths
//! actually resolve — `lib/cost-tracking.ts` contains no per-model numbers
//! itself, only the `CostLimitExceededError` and the call ledger, which is
//! the caller's concern in this port), plus the `modelCosts` override map,
//! `lookupModelCost`, `calculateCost` and `getModelLimits` from
//! `apps/api/src/scraper/scrapeURL/transformers/llmExtract.ts`.
//!
//! `modelCosts` (USD per million tokens) takes precedence over
//! `modelPrices`, exactly like the original.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// One entry of `modelPrices`, restricted to the fields the ported code
/// reads: the token limits and the per-token costs.
#[derive(Debug)]
pub struct ModelPrice {
  pub litellm_provider: &'static str,
  pub max_tokens: Option<u64>,
  pub max_input_tokens: Option<u64>,
  pub max_output_tokens: Option<u64>,
  pub input_cost_per_token: Option<f64>,
  pub output_cost_per_token: Option<f64>,
}

const fn price(
  litellm_provider: &'static str,
  max_tokens: u64,
  max_input_tokens: u64,
  max_output_tokens: u64,
  input_cost_per_token: f64,
  output_cost_per_token: f64,
) -> ModelPrice {
  ModelPrice {
    litellm_provider,
    max_tokens: Some(max_tokens),
    max_input_tokens: Some(max_input_tokens),
    max_output_tokens: Some(max_output_tokens),
    input_cost_per_token: Some(input_cost_per_token),
    output_cost_per_token: Some(output_cost_per_token),
  }
}

static GPT_4: ModelPrice = price("openai", 4096, 8192, 4096, 0.00003, 0.00006);
static GPT_4O: ModelPrice = price("openai", 16_384, 128_000, 16_384, 0.0000025, 0.00001);
static GPT_4O_MINI: ModelPrice = price("openai", 16_384, 128_000, 16_384, 1.5e-7, 6e-7);
static GPT_4_1: ModelPrice = price("openai", 32_768, 1_047_576, 32_768, 0.000002, 0.000008);
static GPT_4_1_MINI: ModelPrice = price("openai", 32_768, 1_047_576, 32_768, 4e-7, 0.0000016);
static GPT_4_1_NANO: ModelPrice = price("openai", 32_768, 1_047_576, 32_768, 1e-7, 4e-7);
static GPT_5: ModelPrice = price("openai", 128_000, 400_000, 128_000, 0.00000125, 0.00001);
static GPT_5_MINI: ModelPrice = price("openai", 128_000, 400_000, 128_000, 2.5e-7, 0.000002);
static GPT_5_NANO: ModelPrice = price("openai", 128_000, 400_000, 128_000, 5e-8, 4e-7);
static O3_MINI: ModelPrice = price("openai", 100_000, 200_000, 100_000, 0.0000011, 0.0000044);
static O1_MINI: ModelPrice = price("openai", 65_536, 128_000, 65_536, 0.0000011, 0.0000044);
static GPT_4_TURBO: ModelPrice = price("openai", 4096, 128_000, 4096, 0.00001, 0.00003);
static GPT_35_TURBO: ModelPrice = price("openai", 4097, 16_385, 4096, 0.0000015, 0.000002);
static GEMINI_20_FLASH: ModelPrice = price(
  "vertex_ai-language-models",
  8192,
  1_048_576,
  8192,
  1e-7,
  4e-7,
);
static GEMINI_25_FLASH_LITE: ModelPrice = price(
  "vertex_ai-language-models",
  65_535,
  1_048_576,
  65_535,
  1e-7,
  4e-7,
);
static GEMINI_35_FLASH_LITE: ModelPrice = price(
  "vertex_ai-language-models",
  65_536,
  1_048_576,
  65_536,
  3e-7,
  2.5e-6,
);

/// `modelPriceByName` lookups. The full `model-prices.ts` table has hundreds
/// of entries; this port carries the ones the ported code paths can name
/// (the default/retry extraction models, the query chain, and the models in
/// the `modelCosts` override map), which is what `lookupModelCost` and
/// `getModelLimits` consult.
pub fn model_price_by_name(model: &str) -> Option<&'static ModelPrice> {
  Some(match model {
    "gpt-4" => &GPT_4,
    "gpt-4o" => &GPT_4O,
    "gpt-4o-mini" => &GPT_4O_MINI,
    "gpt-4.1" => &GPT_4_1,
    "gpt-4.1-mini" => &GPT_4_1_MINI,
    "gpt-4.1-nano" => &GPT_4_1_NANO,
    "gpt-5" => &GPT_5,
    "gpt-5-mini" => &GPT_5_MINI,
    "gpt-5-nano" => &GPT_5_NANO,
    "o3-mini" => &O3_MINI,
    "o1-mini" => &O1_MINI,
    "gpt-4-turbo" => &GPT_4_TURBO,
    "gpt-3.5-turbo" => &GPT_35_TURBO,
    "gemini-2.0-flash" => &GEMINI_20_FLASH,
    "gemini-2.5-flash-lite" => &GEMINI_25_FLASH_LITE,
    "gemini-3.5-flash-lite" => &GEMINI_35_FLASH_LITE,
    _ => return None,
  })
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
/// against `modelCosts`, then against `modelPrices` (scaled to per-million).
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

/// `calculateCost` from `transformers/llmExtract.ts`: the cost in USD of one
/// LLM call, with the gemini-2.5-pro tiered pricing applied on top of the
/// table lookups. Unpriced models record $0 and warn once per model per
/// process, like `warnedUnpricedModels`.
pub fn calculate_cost(model: &str, input_tokens: u64, output_tokens: u64) -> f64 {
  let mut model_cost = lookup_model_cost(model);
  // gemini-2.5-pro-exp-03-25 pricing
  if model.contains("gemini-2.5-pro") {
    model_cost = if input_tokens <= 200_000 {
      cost(1.25, 10.0)
    } else {
      cost(2.5, 15.0)
    };
  }

  let Some(model_cost) = model_cost else {
    warn_unpriced_model(model);
    return 0.0;
  };

  (input_tokens as f64 * model_cost.input_cost + output_tokens as f64 * model_cost.output_cost)
    / 1_000_000.0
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
  fn override_table_takes_precedence() {
    // gpt-4o-mini is priced 0.15/0.6 per million in modelCosts even though
    // modelPrices says 0.15/0.6 per million via per-token costs.
    assert_close(calculate_cost("gpt-4o-mini", 100_000, 10_000), 0.021);
    assert_close(calculate_cost("gpt-4o", 1_000_000, 0), 2.5);
    assert_close(calculate_cost("gpt-4.1", 0, 1_000_000), 8.0);
    assert_close(calculate_cost("gpt-4.1-mini", 500_000, 500_000), 1.0);
    assert_close(calculate_cost("o3-mini", 1_000_000, 0), 1.1);
    assert_close(calculate_cost("gpt-5", 0, 1_000_000), 10.0);
    assert_close(calculate_cost("gpt-5-mini", 1_000_000, 0), 0.25);
    assert_close(calculate_cost("gpt-5-nano", 1_000_000, 1_000_000), 0.45);
  }

  #[test]
  fn provider_prefixes_are_stripped() {
    assert_close(
      calculate_cost("google/gemini-2.0-flash-001", 1_000_000, 0),
      0.15,
    );
    assert_close(calculate_cost("deepseek/deepseek-r1", 0, 1_000_000), 2.19);
    assert_close(
      calculate_cost("google/gemini-2.0-flash-thinking-exp:free", 1_000_000, 0),
      0.55,
    );
    assert_close(calculate_cost("gemini-2.5-flash-lite", 1_000_000, 0), 0.1);
  }

  #[test]
  fn model_prices_back_the_override_table() {
    // gpt-4 has no modelCosts entry; the per-token price is scaled to
    // per-million (input $30, output $60 per million tokens).
    assert_close(calculate_cost("gpt-4", 1_000_000, 1_000_000), 90.0);
    assert_close(calculate_cost("gpt-4-turbo", 1_000_000, 0), 10.0);
    assert_close(calculate_cost("gpt-3.5-turbo", 1_000_000, 0), 1.5);
    assert_close(calculate_cost("gemini-3.5-flash-lite", 1_000_000, 0), 0.3);
  }

  #[test]
  fn gemini_25_pro_is_tiered() {
    assert_close(
      calculate_cost("gemini-2.5-pro-exp-03-25", 100_000, 0),
      0.125,
    );
    assert_close(calculate_cost("gemini-2.5-pro-exp-03-25", 300_000, 0), 0.75);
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
  }

  #[test]
  fn max_input_tokens_follows_the_price_table() {
    assert_eq!(max_input_tokens("gpt-4o-mini"), Some(128_000));
    assert_eq!(max_input_tokens("gpt-5"), Some(400_000));
    assert_eq!(max_input_tokens("unknown-model"), None);
  }
}
