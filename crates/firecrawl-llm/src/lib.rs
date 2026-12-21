//! The LLM layer of the Firecrawl Rust port.
//!
//! Ports the AI-backed scrape features of `apps/api/src`:
//!
//! - `lib/generic-ai.ts` (provider selection, the `MODEL_NAME` override and
//!   default models) → [`client::LlmClient`], which speaks the
//!   OpenAI-compatible chat-completions wire protocol over reqwest and uses
//!   Ollama's OpenAI-compatible `/v1` endpoint when `OLLAMA_BASE_URL` is set
//! - `scraper/scrapeURL/transformers/llmExtract.ts` +
//!   `scraper/scrapeURL/lib/jsonExtract.ts` (performLLMExtract / extractData /
//!   generateCompletions, performSummary, performCleanContent,
//!   generateSchemaFromPrompt, trimToTokenLimit, LLMRefusalError) →
//!   [`extract`], [`summary`]
//! - `generateCrawlerOptionsFromPrompt` from `llmExtract.ts` (the crawl-side
//!   prompt → crawler options call) → [`options`]
//! - `scraper/scrapeURL/transformers/query.ts` (performQuery freeform and
//!   directQuote modes, plus the span helpers of `lib/highlight-spans.ts`) →
//!   [`query`]
//! - `scraper/scrapeURL/transformers/promptInjectionGuard.ts` +
//!   `scraper/scrapeURL/lib/promptInjectionGuard.ts` → [`injection`]
//! - `lib/openai-strict-schema.ts` and the `normalizeSchemaForOpenAI` /
//!   `validateSchemaForOpenAI` checks from `controllers/v2/types.ts` →
//!   [`schema`]
//! - `lib/model-prices.ts`, `lib/cost-tracking.ts` and the cost tables of
//!   `transformers/llmExtract.ts` → [`cost`]
//!
//! Every user-visible warning the original wrote into `document.warning` is
//! preserved verbatim in this crate — but since these functions do not own a
//! [`firecrawl_types::document::Document`], warning-class outcomes that the
//! original recorded as warnings on an otherwise successful document are
//! returned as `ScrapeFailure::Unknown` with `inner` set to the exact
//! original warning text. Callers should merge `inner` into
//! `document.warning` for those cases instead of propagating the failure.

mod abstention;
pub mod client;
pub mod cost;
pub mod extract;
pub mod injection;
pub mod options;
pub mod query;
pub mod schema;
pub mod summary;

pub use client::{
  ChatMessage, GenerateOptions, Generation, LlmClient, LlmError, LlmProvider, ResponseFormat,
};
pub use cost::{ModelLimits, ModelPrice, calculate_cost, get_model_limits, max_input_tokens};
pub use extract::{
  CompletionMode, CompletionOutput, CompletionRequest, MAX_JSON_EXTRACTION_MARKDOWN_CHARS,
  OUTPUT_LIMIT_MESSAGE, clean_content, extract_json, generate_completions,
  generate_schema_from_prompt, is_truncated_json,
};
pub use injection::{check_for_prompt_injection, perform_prompt_injection_guard};
pub use options::generate_crawler_options_from_prompt;
pub use query::answer_question;
pub use schema::{
  OPENAI_SCHEMA_ERROR_MESSAGE, find_strict_schema_violation, normalize_schema_for_openai,
  normalize_schema_keywords, to_root_schema, validate_schema_for_openai,
};
pub use summary::summarize;

#[cfg(test)]
mod send_probe {
  use super::*;

  /// Guards the `Send`-ness of every public async fn's future: they are
  /// awaited from `Send`-checked contexts up the stack (axum handlers,
  /// spawned engine tasks), and a closure over borrowed data returning a
  /// future anywhere in a body silently breaks that proof (rustc's
  /// "closure is not general enough" limitation) — as the prompt-injection
  /// chunk scan once did.
  #[test]
  fn llm_futures_are_send() {
    fn assert_send<T: Send>(_: T) {}
    let config = firecrawl_types::Config::from_env();
    let fut = summarize(&config, "text");
    assert_send(fut);
    let fut = clean_content(&config, "text");
    assert_send(fut);
    let fut = perform_prompt_injection_guard(&config, Some("text"), true);
    assert_send(fut);
    let fut = extract_json(&config, "text", None, None, None);
    assert_send(fut);
    let fut = generate_crawler_options_from_prompt(&config, "prompt");
    assert_send(fut);
  }
}
