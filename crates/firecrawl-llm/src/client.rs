//! The LLM client, ported from `apps/api/src/lib/generic-ai.ts` plus the
//! OpenAI chat-completions wire requests that the `ai` SDK +
//! `@ai-sdk/openai` produced for the original's `generateText` /
//! `generateObject` calls.
//!
//! Provider selection mirrors `getModel`: `OLLAMA_BASE_URL` set (after trim)
//! selects the Ollama provider — reached through Ollama's documented
//! OpenAI-compatible `/v1/chat/completions` endpoint, which supports the
//! `response_format` field — otherwise OpenAI at `OPENAI_BASE_URL` or the
//! default `https://api.openai.com/v1`. `MODEL_NAME` overrides whichever
//! model name a feature asks for. The o3-mini special case of
//! `coreLlmProviders` (client.chat vs client) is a construction detail of
//! the SDK and does not change the wire request, so it is not ported.

use std::time::Duration;

use firecrawl_types::Config;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The default OpenAI base URL, as `@ai-sdk/openai` falls back to.
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// The name `@ai-sdk/openai` sends as the strict-mode json schema name.
const JSON_SCHEMA_NAME: &str = "response_format";

/// Which built-in provider a request goes to (`coreLlmProviders`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmProvider {
  OpenAi,
  Ollama,
}

impl LlmProvider {
  /// The provider name, as `service.llmProviders` keys it.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::OpenAi => "openai",
      Self::Ollama => "ollama",
    }
  }
}

/// One chat-completions message (`role` + `content`).
#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
  pub role: String,
  pub content: String,
}

impl ChatMessage {
  /// A `system` message.
  pub fn system(content: impl Into<String>) -> Self {
    Self {
      role: "system".to_string(),
      content: content.into(),
    }
  }

  /// A `user` message.
  pub fn user(content: impl Into<String>) -> Self {
    Self {
      role: "user".to_string(),
      content: content.into(),
    }
  }
}

/// The `response_format` of a chat completion.
///
/// `JsonObject` is what `generateObject` with `output: "no-schema"` sends;
/// `JsonSchema` is what it sends with a schema and `strictJsonSchema: true`.
#[derive(Debug, Clone)]
pub enum ResponseFormat {
  /// `{ "type": "json_object" }` — JSON mode.
  JsonObject,
  /// `{ "type": "json_schema", ... }` — structured outputs, strict.
  JsonSchema { schema: Value },
}

/// Options for [`LlmClient::generate`].
#[derive(Debug, Clone)]
pub struct GenerateOptions {
  pub model: String,
  pub temperature: Option<f64>,
  /// OpenAI `reasoning_effort`; the original sent
  /// `providerOptions.openai.reasoning = { effort: "minimal" }` for summary
  /// and clean-content calls.
  pub reasoning_effort: Option<String>,
  pub response_format: Option<ResponseFormat>,
}

impl GenerateOptions {
  /// A plain text completion (`generateText`).
  pub fn text(model: impl Into<String>) -> Self {
    Self {
      model: model.into(),
      temperature: None,
      reasoning_effort: None,
      response_format: None,
    }
  }

  /// JSON mode (`generateObject` without a schema).
  pub fn json_object(model: impl Into<String>) -> Self {
    Self {
      model: model.into(),
      temperature: None,
      reasoning_effort: None,
      response_format: Some(ResponseFormat::JsonObject),
    }
  }

  /// Strict structured outputs (`generateObject` with a schema).
  pub fn json_schema(model: impl Into<String>, schema: Value) -> Self {
    Self {
      model: model.into(),
      temperature: None,
      reasoning_effort: None,
      response_format: Some(ResponseFormat::JsonSchema { schema }),
    }
  }

  /// Sets the sampling temperature.
  pub fn temperature(mut self, temperature: f64) -> Self {
    self.temperature = Some(temperature);
    self
  }

  /// Sets `providerOptions.openai.reasoning.effort`.
  pub fn reasoning_effort(mut self, effort: impl Into<String>) -> Self {
    self.reasoning_effort = Some(effort.into());
    self
  }
}

/// A finished generation: the text, the token usage and the model used.
#[derive(Debug, Clone)]
pub struct Generation {
  pub text: String,
  pub input_tokens: u64,
  pub output_tokens: u64,
  pub model: String,
}

/// Any failure of an LLM call. `message()` is the string the original's
/// error-message checks (`includes("refused")`, the quota substrings) ran
/// against.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
  /// The API answered with a non-2xx status; `message` is the response body.
  #[error("LLM API error ({status}): {message}")]
  Api { status: u16, message: String },
  /// The model refused (OpenAI `message.refusal`, or "refused" in the body).
  #[error("LLM refused to extract the website's content: {0}")]
  Refusal(String),
  /// The request could not be made at all.
  #[error("LLM request failed: {0}")]
  Request(String),
  /// The response was not a usable chat completion.
  #[error("LLM response could not be decoded: {0}")]
  Decode(String),
  /// Structured output was cut off at the model's output token limit
  /// (`OUTPUT_LIMIT_MESSAGE` in `llmExtract.ts`).
  #[error("{0}")]
  OutputLimit(String),
}

impl LlmError {
  /// The human-readable error text.
  pub fn message(&self) -> String {
    match self {
      Self::Api { message, .. } => message.clone(),
      Self::Refusal(message)
      | Self::Request(message)
      | Self::Decode(message)
      | Self::OutputLimit(message) => message.clone(),
    }
  }

  /// The quota check `generateCompletions` runs before retrying with the
  /// fallback model (message includes one of the three substrings).
  pub fn is_quota_error(&self) -> bool {
    let message = self.message();
    message.contains("Quota exceeded")
      || message.contains("You exceeded your current quota")
      || message.contains("rate limit")
  }

  /// The refusal check `generateCompletions` runs to throw
  /// `LLMRefusalError` (message includes "refused").
  pub fn is_refusal(&self) -> bool {
    matches!(self, Self::Refusal(_)) || self.message().contains("refused")
  }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Long enough for a slow local model, short enough that a stuck one does not
/// hold the request forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// The AI SDK's default of two retries, with its exponential delays.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(4)];

/// The chat-completions client. One instance holds one provider; it is cheap
/// to construct, so the free functions in this crate build one per call from
/// the [`Config`] they are handed.
#[derive(Debug, Clone)]
pub struct LlmClient {
  http: reqwest::Client,
  base_url: String,
  api_key: Option<String>,
  model_name: Option<String>,
  provider: LlmProvider,
}

impl LlmClient {
  /// Selects the provider and endpoints from the config, mirroring
  /// `coreLlmProviders`'s `enabled()` checks and `getModel`'s
  /// `MODEL_NAME` override.
  pub fn new(config: &Config) -> Result<Self, LlmError> {
    let http = reqwest::Client::builder()
      .connect_timeout(CONNECT_TIMEOUT)
      .timeout(REQUEST_TIMEOUT)
      .build()
      .map_err(|error| LlmError::Request(error.to_string()))?;

    let ollama_base = trimmed_or_none(config.ollama_base_url.as_deref());
    let (base_url, api_key, provider) = if let Some(ollama) = ollama_base {
      // Ollama serves the OpenAI-compatible API under /v1 (default
      // OLLAMA_BASE_URL is http://localhost:11434); auth is not required.
      let mut base = ollama.trim_end_matches('/').to_string();
      if !base.ends_with("/v1") {
        base.push_str("/v1");
      }
      (base, None, LlmProvider::Ollama)
    } else {
      let base = trimmed_or_none(config.openai_base_url.as_deref())
        .map(|value| value.trim_end_matches('/').to_string())
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string());
      (base, config.openai_api_key.clone(), LlmProvider::OpenAi)
    };

    Ok(Self {
      http,
      base_url,
      api_key,
      model_name: trimmed_or_none(config.model_name.as_deref()).map(str::to_string),
      provider,
    })
  }

  /// The provider this client talks to.
  pub const fn provider(&self) -> LlmProvider {
    self.provider
  }

  /// The chat-completions base URL (`{base}/chat/completions` is the
  /// endpoint).
  pub fn base_url(&self) -> &str {
    &self.base_url
  }

  /// `getModel`: `config.MODEL_NAME?.trim() || name`.
  pub fn resolve_model(&self, requested: &str) -> String {
    self
      .model_name
      .clone()
      .unwrap_or_else(|| requested.to_string())
  }

  /// One OpenAI-compatible chat completion. Builds
  /// `{base_url}/chat/completions` with a bearer key when one is configured.
  pub async fn generate(
    &self,
    messages: &[ChatMessage],
    options: &GenerateOptions,
  ) -> Result<Generation, LlmError> {
    let mut payload = json!({
      "model": options.model,
      "messages": messages,
    });
    let Some(body) = payload.as_object_mut() else {
      return Err(LlmError::Request("could not build the request body".into()));
    };
    if let Some(temperature) = options.temperature {
      body.insert("temperature".into(), json!(temperature));
    }
    if let Some(effort) = &options.reasoning_effort {
      body.insert("reasoning_effort".into(), json!(effort));
    }
    match &options.response_format {
      Some(ResponseFormat::JsonObject) => {
        body.insert("response_format".into(), json!({ "type": "json_object" }));
      }
      Some(ResponseFormat::JsonSchema { schema }) => {
        body.insert(
          "response_format".into(),
          json!({
            "type": "json_schema",
            "json_schema": {
              "name": JSON_SCHEMA_NAME,
              "strict": true,
              "schema": schema,
            },
          }),
        );
      }
      None => {}
    }

    let endpoint = format!("{}/chat/completions", self.base_url);
    let mut retries = RETRY_DELAYS.into_iter();
    let response = loop {
      let mut request = self.http.post(&endpoint);
      if let Some(api_key) = &self.api_key {
        request = request.bearer_auth(api_key);
      }
      let sent = request.json(&payload).send().await;
      // A timed-out call already used up minutes; asking again would not help.
      let transient = match &sent {
        Ok(response) => {
          let status = response.status();
          status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
        }
        Err(error) => !error.is_timeout(),
      };
      if transient && let Some(delay) = retries.next() {
        tracing::warn!(?delay, "LLM request failed, retrying");
        tokio::time::sleep(delay).await;
        continue;
      }
      break sent.map_err(|error| {
        let causes = firecrawl_types::net::error_causes(&error);
        LlmError::Request(format!("{error}: {causes}"))
      })?;
    };

    let status = response.status();
    if !status.is_success() {
      let message = response.text().await.unwrap_or_default();
      return Err(LlmError::Api {
        status: status.as_u16(),
        message,
      });
    }

    let completion: ChatCompletionResponse = response
      .json()
      .await
      .map_err(|error| LlmError::Decode(error.to_string()))?;
    let choice = completion
      .choices
      .first()
      .ok_or_else(|| LlmError::Decode("the completion had no choices".into()))?;
    if let Some(refusal) = &choice.message.refusal {
      return Err(LlmError::Refusal(refusal.clone()));
    }
    let usage = completion.usage.unwrap_or_default();
    Ok(Generation {
      text: choice.message.content.clone().unwrap_or_default(),
      input_tokens: usage.prompt_tokens.unwrap_or_default(),
      output_tokens: usage.completion_tokens.unwrap_or_default(),
      model: options.model.clone(),
    })
  }
}

/// Maps a raw client failure to the scrape taxonomy, the way an unexpected
/// internal error surfaces in the original (generic 500 path).
pub(crate) fn llm_error_to_failure(error: LlmError) -> firecrawl_types::ScrapeFailure {
  firecrawl_types::ScrapeFailure::Unknown {
    inner: error.message(),
  }
}

/// Truncates a string to at most `limit` characters, like
/// `reason.slice(0, 300)` in the original warning texts.
pub(crate) fn truncate_chars(text: &str, limit: usize) -> String {
  text.chars().take(limit).collect()
}

/// `value?.trim() || undefined` — None for blank strings.
fn trimmed_or_none(value: Option<&str>) -> Option<&str> {
  value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
  #[serde(default)]
  choices: Vec<ChatChoice>,
  #[serde(default)]
  usage: Option<ChatUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
  message: ChatResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ChatResponseMessage {
  #[serde(default)]
  content: Option<String>,
  #[serde(default)]
  refusal: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ChatUsage {
  #[serde(default)]
  prompt_tokens: Option<u64>,
  #[serde(default)]
  completion_tokens: Option<u64>,
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;

  /// A Config whose LLM-relevant fields are fully controlled; everything
  /// else is the `from_env` default. Constructing directly keeps the tests
  /// independent of the process environment (std::env::set_var is unsafe in
  /// edition 2024).
  pub(crate) fn test_config(
    openai_api_key: Option<&str>,
    openai_base_url: Option<&str>,
    model_name: Option<&str>,
    ollama_base_url: Option<&str>,
  ) -> Config {
    Config {
      env: None,
      host: "localhost".to_string(),
      port: 3002,
      api_listen_backlog: 4096,
      api_max_active_requests: 256,
      api_max_queued_requests: 1024,
      api_queue_timeout_ms: 5_000,
      logging_level: None,
      bull_auth_key: None,
      bull_auth_key_previous: None,
      openai_api_key: openai_api_key.map(str::to_string),
      openai_base_url: openai_base_url.map(str::to_string),
      model_name: model_name.map(str::to_string),
      ollama_base_url: ollama_base_url.map(str::to_string),
      redis_url: None,
      redis_rate_limit_url: None,
      num_workers_per_queue: 8,
      crawl_concurrent_requests: 10,
      max_concurrent_jobs: 5,
      browser_pool_size: 5,
      browser_max_queued_pages: 64,
      browser_queue_timeout_ms: 5_000,
      worker_port: 3005,
      proxy_server: None,
      proxy_username: None,
      proxy_password: None,
      playwright_microservice_url: None,
      searxng_endpoint: None,
      searxng_engines: None,
      searxng_categories: None,
      self_hosted_webhook_url: None,
      self_hosted_webhook_hmac_secret: None,
      allow_local_webhooks: false,
      scrapeurl_engine_waterfall_delay_ms: 0,
      scrape_max_attempts: 6,
      scrape_max_feature_toggles: 3,
      scrape_max_feature_removals: 3,
      scrape_max_pdf_prefetches: 2,
      scrape_max_document_prefetches: 2,
      job_lock_extend_interval: 10_000,
      job_lock_extension_time: 60_000,
      parse_upload_storage_driver: None,
      test_api_key: None,
      test_suite_self_hosted: false,
      otel_exporter_otlp_endpoint: None,
      otel_service_name: None,
      restricted_countries: Vec::new(),
      geoip_country_db: None,
      express_trust_proxy: 0,
      ocr_languages: "eng".to_string(),
      image_ocr_enabled: false,
      pdf_source_text: false,
      forced_engine_domains: None,
      wikipedia_enterprise_username: None,
      wikipedia_enterprise_password: None,
    }
  }

  #[test]
  fn openai_is_the_default_provider() {
    let config = test_config(Some("sk-test"), None, None, None);
    let client = LlmClient::new(&config).expect("client construction failed");
    assert_eq!(client.provider(), LlmProvider::OpenAi);
    assert_eq!(client.base_url(), "https://api.openai.com/v1");
    assert_eq!(client.resolve_model("gpt-4o-mini"), "gpt-4o-mini");
  }

  #[test]
  fn openai_base_url_is_honored_and_trimmed() {
    let config = test_config(
      Some("sk-test"),
      Some("https://proxy.example/v1/"),
      None,
      None,
    );
    let client = LlmClient::new(&config).expect("client construction failed");
    assert_eq!(client.base_url(), "https://proxy.example/v1");
  }

  #[test]
  fn ollama_selects_the_openai_compatible_v1_endpoint() {
    let config = test_config(
      None,
      Some("https://api.openai.com/v1"),
      None,
      Some("http://localhost:11434"),
    );
    let client = LlmClient::new(&config).expect("client construction failed");
    assert_eq!(client.provider(), LlmProvider::Ollama);
    assert_eq!(client.base_url(), "http://localhost:11434/v1");
    assert_eq!(client.resolve_model("gpt-4o-mini"), "gpt-4o-mini");
  }

  #[test]
  fn ollama_base_url_with_v1_is_not_doubled() {
    let config = test_config(None, None, None, Some("http://localhost:11434/v1"));
    let client = LlmClient::new(&config).expect("client construction failed");
    assert_eq!(client.base_url(), "http://localhost:11434/v1");
  }

  #[test]
  fn model_name_overrides_the_requested_model() {
    let config = test_config(Some("sk-test"), None, Some(" llama3.1 "), None);
    let client = LlmClient::new(&config).expect("client construction failed");
    assert_eq!(client.resolve_model("gpt-4o-mini"), "llama3.1");
  }

  #[test]
  fn blank_model_name_does_not_override() {
    let config = test_config(Some("sk-test"), None, Some("   "), None);
    let client = LlmClient::new(&config).expect("client construction failed");
    assert_eq!(client.resolve_model("gpt-4o-mini"), "gpt-4o-mini");
  }

  #[test]
  fn quota_errors_match_the_original_substrings() {
    let error = LlmError::Api {
      status: 429,
      message: "You exceeded your current quota".to_string(),
    };
    assert!(error.is_quota_error());
    let error = LlmError::Api {
      status: 429,
      message: "Quota exceeded for this key".to_string(),
    };
    assert!(error.is_quota_error());
    let error = LlmError::Api {
      status: 429,
      message: "rate limit reached".to_string(),
    };
    assert!(error.is_quota_error());
    let error = LlmError::Api {
      status: 500,
      message: "internal error".to_string(),
    };
    assert!(!error.is_quota_error());
  }

  #[test]
  fn refusal_is_detected_from_the_variant_or_the_message() {
    assert!(LlmError::Refusal("no".into()).is_refusal());
    let error = LlmError::Api {
      status: 400,
      message: "The model refused to answer".to_string(),
    };
    assert!(error.is_refusal());
    assert!(!LlmError::Decode("bad json".into()).is_refusal());
  }

  #[test]
  fn truncate_chars_limits_by_characters() {
    assert_eq!(truncate_chars("abcdef", 3), "abc");
    assert_eq!(truncate_chars("abc", 10), "abc");
    assert_eq!(truncate_chars("áéíóú", 2), "áé");
  }
}
