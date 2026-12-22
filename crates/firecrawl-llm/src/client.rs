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
//! model name a feature asks for. The provider's `enabled()` check is
//! enforced like `getModel` does: OpenAI needs a trimmed `OPENAI_API_KEY` or
//! `OPENAI_BASE_URL`, Ollama needs a trimmed `OLLAMA_BASE_URL`.
//!
//! Wire translation mirrors what `@ai-sdk/openai` sent:
//! - request: `model`, `messages`, optional `temperature`,
//!   `reasoning_effort`, and `response_format` (`json_object` for
//!   `output: "no-schema"`, strict `json_schema` named `response_format` for
//!   `generateObject` with a schema);
//! - response: `choices[0].message.content` / `message.refusal`, token usage
//!   (`prompt_tokens` / `completion_tokens`, optional) and `finish_reason`;
//! - retries: the AI SDK's two transient retries (429 / 5xx / network
//!   errors) with exponential backoff, a configurable request timeout, and
//!   abort-signal cancellation;
//! - metering: every provider attempt is reported to [`CostTracking`] as a
//!   [`MeteringEvent`] (success, retry, cancellation, missing usage,
//!   failure) so usage survives retries and partial jobs.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use firecrawl_types::Config;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::cost::{
  CostLimitExceededError, CostTracking, MeteringEvent, MeteringOutcome, TokenUsage, calculate_cost,
};

/// The default OpenAI base URL, as `@ai-sdk/openai` falls back to.
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// The name `@ai-sdk/openai` sends as the strict-mode json schema name.
const JSON_SCHEMA_NAME: &str = "response_format";

/// Which provider family a request goes to (`coreLlmProviders`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmProvider {
  OpenAi,
  Ollama,
  /// A provider contributed through the service registry, reached through its
  /// resolved OpenAI-compatible endpoint.
  Custom,
}

impl LlmProvider {
  /// The provider name, as `service.llmProviders` keys it.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::OpenAi => "openai",
      Self::Ollama => "ollama",
      Self::Custom => "custom",
    }
  }
}

/// A concrete OpenAI-compatible endpoint resolved by an embedding service's
/// LLM provider registry (`getModel` in `lib/generic-ai.ts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLlmEndpoint {
  /// Provider name (`openai`, `ollama`, or a contributed provider name).
  pub provider: String,
  /// Model id after the `MODEL_NAME` override and provider mapping.
  pub model_id: String,
  /// Chat-completions base URL (`{base_url}/chat/completions`).
  pub base_url: String,
  pub api_key: Option<String>,
  /// Extra request headers the provider requires.
  pub headers: BTreeMap<String, String>,
}

/// Resolves a requested model name through a service's LLM provider registry.
pub type LlmModelResolver =
  Arc<dyn Fn(&Config, &str) -> Result<ResolvedLlmEndpoint, LlmError> + Send + Sync>;

tokio::task_local! {
  static MODEL_RESOLVER: LlmModelResolver;
}

/// Runs `future` with `resolver` installed as the task-local model resolver
/// consulted by [`LlmClient::for_model`]. Concurrent tasks stay isolated.
pub async fn scope_model_resolver<F, T>(resolver: LlmModelResolver, future: F) -> T
where
  F: std::future::Future<Output = T>,
{
  MODEL_RESOLVER.scope(resolver, future).await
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

/// A minimal abort signal equivalent to the `AbortSignal` the AI SDK calls
/// received. Created as a handle/signal pair with [`abort_channel`].
#[derive(Debug, Clone)]
pub struct AbortSignal {
  rx: tokio::sync::watch::Receiver<bool>,
}

/// The sender half of an [`AbortSignal`].
#[derive(Debug, Clone)]
pub struct AbortHandle {
  tx: tokio::sync::watch::Sender<bool>,
}

/// Creates a linked [`AbortHandle`] and [`AbortSignal`].
pub fn abort_channel() -> (AbortHandle, AbortSignal) {
  let (tx, rx) = tokio::sync::watch::channel(false);
  (AbortHandle { tx }, AbortSignal { rx })
}

impl AbortHandle {
  /// Aborts every clone of the linked signal.
  pub fn abort(&self) {
    let _ = self.tx.send(true);
  }
}

impl AbortSignal {
  /// Whether the signal has been aborted.
  pub fn is_aborted(&self) -> bool {
    *self.rx.borrow()
  }

  /// Resolves once the signal is aborted (immediately if already aborted).
  pub async fn cancelled(&mut self) {
    if self.is_aborted() {
      return;
    }
    let _ = self.rx.wait_for(|aborted| *aborted).await;
  }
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
  /// Per-call timeout. Defaults to the client's request timeout (300s).
  pub timeout: Option<Duration>,
  /// Optional abort signal, like the `abortSignal` passed to the AI SDK.
  pub abort_signal: Option<AbortSignal>,
}

impl GenerateOptions {
  fn base(model: String, response_format: Option<ResponseFormat>) -> Self {
    Self {
      model,
      temperature: None,
      reasoning_effort: None,
      response_format,
      timeout: None,
      abort_signal: None,
    }
  }

  /// A plain text completion (`generateText`).
  pub fn text(model: impl Into<String>) -> Self {
    Self::base(model.into(), None)
  }

  /// JSON mode (`generateObject` without a schema).
  pub fn json_object(model: impl Into<String>) -> Self {
    Self::base(model.into(), Some(ResponseFormat::JsonObject))
  }

  /// Strict structured outputs (`generateObject` with a schema).
  pub fn json_schema(model: impl Into<String>, schema: Value) -> Self {
    Self::base(model.into(), Some(ResponseFormat::JsonSchema { schema }))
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

  /// Sets the per-call timeout.
  pub fn timeout(mut self, timeout: Duration) -> Self {
    self.timeout = Some(timeout);
    self
  }

  /// Attaches an abort signal.
  pub fn abort_signal(mut self, signal: AbortSignal) -> Self {
    self.abort_signal = Some(signal);
    self
  }
}

/// A finished generation: the text, the token usage and the model used.
#[derive(Debug, Clone)]
pub struct Generation {
  pub text: String,
  /// Prompt tokens; 0 when the provider omitted usage.
  pub input_tokens: u64,
  /// Completion tokens; 0 when the provider omitted usage.
  pub output_tokens: u64,
  pub model: String,
  /// `None` when the provider omitted the `usage` object entirely.
  pub usage: Option<TokenUsage>,
  /// OpenAI `finish_reason` (`"stop"`, `"length"`, ...).
  pub finish_reason: Option<String>,
}

impl Generation {
  /// Whether the provider omitted usage for this completion.
  pub fn usage_missing(&self) -> bool {
    self.usage.is_none()
  }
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
  /// The request timed out.
  #[error("LLM request timed out: {0}")]
  Timeout(String),
  /// The request was cancelled through its abort signal.
  #[error("LLM request was cancelled: {0}")]
  Cancelled(String),
  /// The response was not a usable chat completion.
  #[error("LLM response could not be decoded: {0}")]
  Decode(String),
  /// Structured output was cut off at the model's output token limit
  /// (`OUTPUT_LIMIT_MESSAGE` in `llmExtract.ts`).
  #[error("{0}")]
  OutputLimit(String),
  /// The provider is not configured (`LlmNotConfiguredError` in
  /// `lib/generic-ai.ts`).
  #[error("LLM provider \"{0}\" is not configured.")]
  NotConfigured(String),
  /// A service provider registry could not resolve a model (not registered,
  /// disabled, or refused by policy).
  #[error("{0}")]
  Provider(String),
  /// `CostTracking::addCall` exceeded the configured limit.
  #[error("{0}")]
  CostLimit(#[from] CostLimitExceededError),
}

impl LlmError {
  /// The human-readable error text.
  pub fn message(&self) -> String {
    match self {
      Self::Api { message, .. } => message.clone(),
      Self::Refusal(message)
      | Self::Request(message)
      | Self::Timeout(message)
      | Self::Cancelled(message)
      | Self::Decode(message)
      | Self::OutputLimit(message) => message.clone(),
      Self::NotConfigured(provider) => {
        format!("LLM provider \"{provider}\" is not configured.")
      }
      Self::Provider(message) => message.clone(),
      Self::CostLimit(error) => error.to_string(),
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
/// Upper bound on a provider response body. Generous for a large structured
/// completion, but keeps a hostile or misconfigured `OPENAI_BASE_URL` /
/// Ollama endpoint from exhausting process memory.
const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound on provider error text kept in [`LlmError::Api`]. Provider
/// error bodies can contain request details and secrets, so the stored and
/// surfaced message is bounded and whitespace-normalized.
const MAX_PROVIDER_ERROR_CHARS: usize = 512;

/// Normalizes provider error text for error messages and logs: control
/// characters become spaces, whitespace is collapsed and the result is
/// truncated to [`MAX_PROVIDER_ERROR_CHARS`] characters.
pub(crate) fn sanitize_provider_error(text: &str) -> String {
  let cleaned: String = text
    .chars()
    .map(|character| {
      if character.is_control() {
        ' '
      } else {
        character
      }
    })
    .collect();
  let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
  truncate_chars(&collapsed, MAX_PROVIDER_ERROR_CHARS)
}

/// Failure while reading a provider response body.
enum BodyReadError {
  Http(reqwest::Error),
  TooLarge { limit: usize },
}

impl From<reqwest::Error> for BodyReadError {
  fn from(error: reqwest::Error) -> Self {
    Self::Http(error)
  }
}

/// Reads a provider response body while enforcing `limit` bytes, so a hostile
/// or misconfigured endpoint cannot force an unbounded allocation.
async fn read_response_body(
  mut response: reqwest::Response,
  limit: usize,
) -> Result<String, BodyReadError> {
  if let Some(length) = response.content_length()
    && length > limit as u64
  {
    return Err(BodyReadError::TooLarge { limit });
  }
  let mut buffer: Vec<u8> = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(BodyReadError::Http)? {
    if buffer.len().saturating_add(chunk.len()) > limit {
      return Err(BodyReadError::TooLarge { limit });
    }
    buffer.extend_from_slice(&chunk);
  }
  Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// The chat-completions client. One instance holds one provider; it is cheap
/// to construct, so the free functions in this crate build one per call from
/// the [`Config`] they are handed.
#[derive(Clone)]
pub struct LlmClient {
  http: reqwest::Client,
  base_url: String,
  api_key: Option<String>,
  model_name: Option<String>,
  provider: LlmProvider,
  provider_name: String,
  headers: BTreeMap<String, String>,
  resolver: Option<ResolverState>,
  request_timeout: Duration,
  retry_delays: Vec<Duration>,
  max_response_bytes: usize,
}

impl std::fmt::Debug for LlmClient {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("LlmClient")
      .field(
        "base_url",
        &firecrawl_types::net::redact_url(&self.base_url),
      )
      .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
      .field("model_name", &self.model_name)
      .field("provider", &self.provider)
      .field("request_timeout", &self.request_timeout)
      .field("retry_delays", &self.retry_delays)
      .field("max_response_bytes", &self.max_response_bytes)
      .finish()
  }
}

#[derive(Clone)]
struct ResolverState {
  resolver: LlmModelResolver,
  config: Config,
  initial_request: String,
}

impl std::fmt::Debug for ResolverState {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ResolverState")
      .field("initial_request", &self.initial_request)
      .finish()
  }
}

impl LlmClient {
  /// Selects the provider and endpoints from the config, mirroring
  /// `coreLlmProviders`'s `enabled()` checks and `getModel`'s
  /// `MODEL_NAME` override.
  pub fn new(config: &Config) -> Result<Self, LlmError> {
    let http = reqwest::Client::builder()
      .connect_timeout(CONNECT_TIMEOUT)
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
      let key = trimmed_or_none(config.openai_api_key.as_deref()).map(str::to_string);
      let configured_base = trimmed_or_none(config.openai_base_url.as_deref());
      // coreLlmProviders' openai `enabled()`: API key or base URL, trimmed.
      if key.is_none() && configured_base.is_none() {
        return Err(LlmError::NotConfigured("openai".to_string()));
      }
      let base = configured_base
        .map(|value| value.trim_end_matches('/').to_string())
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_string());
      (base, key, LlmProvider::OpenAi)
    };

    Ok(Self {
      http,
      base_url,
      api_key,
      model_name: trimmed_or_none(config.model_name.as_deref()).map(str::to_string),
      provider,
      provider_name: provider.as_str().to_string(),
      headers: BTreeMap::new(),
      resolver: None,
      request_timeout: REQUEST_TIMEOUT,
      retry_delays: RETRY_DELAYS.to_vec(),
      max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
    })
  }

  /// Builds a client for `requested` through the task-local service model
  /// resolver when one is installed ([`scope_model_resolver`]), otherwise
  /// falling back to the process config selection of [`LlmClient::new`].
  pub fn for_model(config: &Config, requested: &str) -> Result<Self, LlmError> {
    match MODEL_RESOLVER.try_with(Arc::clone) {
      Ok(resolver) => {
        let resolved = resolver(config, requested)?;
        Self::from_resolved(config, resolved, Some(resolver), requested)
      }
      Err(_) => Self::new(config),
    }
  }

  fn from_resolved(
    config: &Config,
    resolved: ResolvedLlmEndpoint,
    resolver: Option<LlmModelResolver>,
    requested: &str,
  ) -> Result<Self, LlmError> {
    let http = reqwest::Client::builder()
      .connect_timeout(CONNECT_TIMEOUT)
      .build()
      .map_err(|error| LlmError::Request(error.to_string()))?;
    let provider = match resolved.provider.as_str() {
      "ollama" => LlmProvider::Ollama,
      "openai" => LlmProvider::OpenAi,
      _ => LlmProvider::Custom,
    };
    let mut base_url = resolved.base_url.trim_end_matches('/').to_string();
    if provider == LlmProvider::Ollama && !base_url.ends_with("/v1") {
      base_url.push_str("/v1");
    }
    Ok(Self {
      http,
      base_url,
      api_key: resolved.api_key,
      model_name: Some(resolved.model_id),
      provider,
      provider_name: resolved.provider,
      headers: resolved.headers,
      resolver: resolver.map(|resolver| ResolverState {
        resolver,
        config: config.clone(),
        initial_request: requested.to_string(),
      }),
      request_timeout: REQUEST_TIMEOUT,
      retry_delays: RETRY_DELAYS.to_vec(),
      max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
    })
  }

  /// Overrides the request timeout (default 300s).
  pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
    self.request_timeout = timeout;
    self
  }

  /// Overrides the transient retry delays (default 2s, 4s).
  pub fn with_retry_delays(mut self, delays: impl IntoIterator<Item = Duration>) -> Self {
    self.retry_delays = delays.into_iter().collect();
    self
  }

  /// Overrides the provider response body size cap (default 16 MiB).
  pub fn with_max_response_bytes(mut self, max_bytes: usize) -> Self {
    self.max_response_bytes = max_bytes;
    self
  }

  /// The provider this client talks to.
  pub const fn provider(&self) -> LlmProvider {
    self.provider
  }

  /// The provider name as the service registry keys it (including
  /// contributed provider names).
  pub fn provider_name(&self) -> &str {
    &self.provider_name
  }

  /// The chat-completions base URL (`{base}/chat/completions` is the
  /// endpoint).
  pub fn base_url(&self) -> &str {
    &self.base_url
  }

  /// `getModel`: `config.MODEL_NAME?.trim() || name`. With a service model
  /// resolver, a different requested name (the quota fallback model) is
  /// resolved through the registry as well.
  pub fn resolve_model(&self, requested: &str) -> String {
    if let Some(state) = &self.resolver
      && state.initial_request != requested
      && let Ok(resolved) = (state.resolver)(&state.config, requested)
    {
      return resolved.model_id;
    }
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
    let (result, _events) = self
      .generate_attempts(messages, options, "generate", &Map::new())
      .await;
    result
  }

  /// One chat completion whose provider attempts are metered into
  /// `tracking`. `details` is recorded as the call's `gcDetails` (e.g.
  /// `generateObject`, `generateObject fallback`, `repairConfig`), and
  /// `metadata` is merged into each call's metadata.
  pub async fn generate_with_tracking(
    &self,
    messages: &[ChatMessage],
    options: &GenerateOptions,
    tracking: &mut CostTracking,
    details: &str,
    metadata: &Map<String, Value>,
  ) -> Result<Generation, LlmError> {
    let (result, events) = self
      .generate_attempts(messages, options, details, metadata)
      .await;
    let mut limit_error: Option<CostLimitExceededError> = None;
    for event in events {
      if let Err(error) = tracking.record_event(event)
        && limit_error.is_none()
      {
        limit_error = Some(error);
      }
    }
    if let Some(error) = limit_error {
      return Err(LlmError::CostLimit(error));
    }
    result
  }

  async fn generate_attempts(
    &self,
    messages: &[ChatMessage],
    options: &GenerateOptions,
    details: &str,
    metadata: &Map<String, Value>,
  ) -> (Result<Generation, LlmError>, Vec<MeteringEvent>) {
    let mut events = Vec::new();
    let mut payload = json!({
      "model": options.model,
      "messages": messages,
    });
    let Some(body) = payload.as_object_mut() else {
      return (
        Err(LlmError::Request("could not build the request body".into())),
        events,
      );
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
    let timeout = options.timeout.unwrap_or(self.request_timeout);
    let mut retries = self.retry_delays.iter().copied();

    loop {
      if options
        .abort_signal
        .as_ref()
        .is_some_and(AbortSignal::is_aborted)
      {
        events.push(
          MeteringEvent::new(&options.model, MeteringOutcome::Cancelled)
            .with_details("cancelled")
            .with_metadata(metadata.clone()),
        );
        return (
          Err(LlmError::Cancelled("request was aborted".into())),
          events,
        );
      }

      let max_response_bytes = self.max_response_bytes;
      let send_future = async {
        let mut request = self.http.post(&endpoint);
        if let Some(api_key) = &self.api_key {
          request = request.bearer_auth(api_key);
        }
        for (name, value) in &self.headers {
          request = request.header(name, value);
        }
        let response = request.json(&payload).send().await?;
        let status = response.status();
        let text = read_response_body(response, max_response_bytes).await?;
        Ok::<_, BodyReadError>((status, text))
      };

      enum Attempt {
        Response(reqwest::StatusCode, String),
        ResponseTooLarge(usize),
        RequestError(reqwest::Error),
        TimedOut,
        Cancelled,
      }

      let attempt = if let Some(signal) = options.abort_signal.clone() {
        let mut signal = signal;
        tokio::select! {
          biased;
          _ = signal.cancelled() => Attempt::Cancelled,
          result = tokio::time::timeout(timeout, send_future) => match result {
            Ok(Ok((status, text))) => Attempt::Response(status, text),
            Ok(Err(BodyReadError::Http(error))) => Attempt::RequestError(error),
            Ok(Err(BodyReadError::TooLarge { limit })) => Attempt::ResponseTooLarge(limit),
            Err(_) => Attempt::TimedOut,
          }
        }
      } else {
        match tokio::time::timeout(timeout, send_future).await {
          Ok(Ok((status, text))) => Attempt::Response(status, text),
          Ok(Err(BodyReadError::Http(error))) => Attempt::RequestError(error),
          Ok(Err(BodyReadError::TooLarge { limit })) => Attempt::ResponseTooLarge(limit),
          Err(_) => Attempt::TimedOut,
        }
      };

      match attempt {
        Attempt::Cancelled => {
          events.push(
            MeteringEvent::new(&options.model, MeteringOutcome::Cancelled)
              .with_details("cancelled")
              .with_metadata(metadata.clone()),
          );
          return (
            Err(LlmError::Cancelled("request was aborted".into())),
            events,
          );
        }
        Attempt::TimedOut => {
          events.push(
            MeteringEvent::new(&options.model, MeteringOutcome::Cancelled)
              .with_details("timeout")
              .with_metadata(metadata.clone()),
          );
          return (
            Err(LlmError::Timeout(format!(
              "no response within {} ms",
              timeout.as_millis()
            ))),
            events,
          );
        }
        Attempt::ResponseTooLarge(limit) => {
          events.push(
            MeteringEvent::new(&options.model, MeteringOutcome::Failed)
              .with_details("response too large")
              .with_metadata(metadata.clone()),
          );
          tracing::warn!(limit, "LLM provider response exceeded the size limit");
          return (
            Err(LlmError::Decode(format!(
              "LLM provider response exceeded the {limit} byte limit"
            ))),
            events,
          );
        }
        Attempt::RequestError(error) => {
          if error.is_timeout() {
            events.push(
              MeteringEvent::new(&options.model, MeteringOutcome::Cancelled)
                .with_details("timeout")
                .with_metadata(metadata.clone()),
            );
            let causes = firecrawl_types::net::error_causes(&error);
            let error = error.without_url();
            return (Err(LlmError::Timeout(format!("{error}: {causes}"))), events);
          }
          if let Some(delay) = retries.next() {
            events.push(
              MeteringEvent::new(&options.model, MeteringOutcome::Retry)
                .with_details("client retry")
                .with_metadata(metadata.clone()),
            );
            if !self
              .wait_retry(
                delay,
                options.abort_signal.as_ref(),
                &mut events,
                options,
                metadata,
              )
              .await
            {
              return (
                Err(LlmError::Cancelled("request was aborted".into())),
                events,
              );
            }
            continue;
          }
          events.push(
            MeteringEvent::new(&options.model, MeteringOutcome::Failed)
              .with_details("request failed")
              .with_metadata(metadata.clone()),
          );
          let causes = firecrawl_types::net::error_causes(&error);
          let error = error.without_url();
          return (Err(LlmError::Request(format!("{error}: {causes}"))), events);
        }
        Attempt::Response(status, text) => {
          if !status.is_success() {
            let transient =
              status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
            if transient && let Some(delay) = retries.next() {
              events.push(
                MeteringEvent::new(&options.model, MeteringOutcome::Retry)
                  .with_status(status.as_u16())
                  .with_details("client retry")
                  .with_metadata(metadata.clone()),
              );
              if !self
                .wait_retry(
                  delay,
                  options.abort_signal.as_ref(),
                  &mut events,
                  options,
                  metadata,
                )
                .await
              {
                return (
                  Err(LlmError::Cancelled("request was aborted".into())),
                  events,
                );
              }
              continue;
            }
            events.push(
              MeteringEvent::new(&options.model, MeteringOutcome::Failed)
                .with_status(status.as_u16())
                .with_details("api error")
                .with_metadata(metadata.clone()),
            );
            tracing::warn!(
              status = status.as_u16(),
              body_bytes = text.len(),
              "LLM provider returned a non-success response"
            );
            return (
              Err(LlmError::Api {
                status: status.as_u16(),
                message: sanitize_provider_error(&text),
              }),
              events,
            );
          }

          let completion: ChatCompletionResponse = match serde_json::from_str(&text) {
            Ok(completion) => completion,
            Err(error) => {
              events.push(
                MeteringEvent::new(&options.model, MeteringOutcome::Failed)
                  .with_status(status.as_u16())
                  .with_details("decode failed")
                  .with_metadata(metadata.clone()),
              );
              return (Err(LlmError::Decode(error.to_string())), events);
            }
          };
          let Some(choice) = completion.choices.first() else {
            events.push(
              MeteringEvent::new(&options.model, MeteringOutcome::Failed)
                .with_status(status.as_u16())
                .with_details("decode failed")
                .with_metadata(metadata.clone()),
            );
            return (
              Err(LlmError::Decode("the completion had no choices".into())),
              events,
            );
          };
          if let Some(refusal) = &choice.message.refusal {
            events.push(
              MeteringEvent::new(&options.model, MeteringOutcome::Failed)
                .with_status(status.as_u16())
                .with_details("refusal")
                .with_metadata(metadata.clone()),
            );
            return (
              Err(LlmError::Refusal(sanitize_provider_error(refusal))),
              events,
            );
          }
          let usage = completion.usage.and_then(|usage| {
            if usage.prompt_tokens.is_none() && usage.completion_tokens.is_none() {
              None
            } else {
              Some(TokenUsage::new(
                usage.prompt_tokens.unwrap_or_default(),
                usage.completion_tokens.unwrap_or_default(),
              ))
            }
          });
          let generation = Generation {
            text: choice.message.content.clone().unwrap_or_default(),
            input_tokens: usage.map(|u| u.input).unwrap_or_default(),
            output_tokens: usage.map(|u| u.output).unwrap_or_default(),
            model: options.model.clone(),
            usage,
            finish_reason: choice.finish_reason.clone(),
          };
          let mut event_metadata = metadata.clone();
          event_metadata.insert("gcDetails".into(), Value::String(details.to_string()));
          event_metadata.insert("gcModel".into(), Value::String(options.model.clone()));
          let (outcome, cost) = match usage {
            Some(tokens) => (
              MeteringOutcome::Success,
              calculate_cost(&options.model, tokens.input, tokens.output),
            ),
            None => (MeteringOutcome::MissingUsage, 0.0),
          };
          let mut event = MeteringEvent::new(&options.model, outcome)
            .with_cost(cost)
            .with_status(status.as_u16())
            .with_details(details)
            .with_metadata(event_metadata);
          if let Some(tokens) = usage {
            event = event.with_tokens(tokens);
          }
          events.push(event);
          return (Ok(generation), events);
        }
      }
    }
  }

  /// Sleeps through a retry delay, waking early (and recording a
  /// cancellation) when the abort signal fires. Returns `false` when
  /// cancelled.
  async fn wait_retry(
    &self,
    delay: Duration,
    abort_signal: Option<&AbortSignal>,
    events: &mut Vec<MeteringEvent>,
    options: &GenerateOptions,
    metadata: &Map<String, Value>,
  ) -> bool {
    tracing::warn!(?delay, "LLM request failed, retrying");
    if delay.is_zero() {
      return !abort_signal.is_some_and(AbortSignal::is_aborted);
    }
    if let Some(signal) = abort_signal {
      let mut signal = signal.clone();
      tokio::select! {
        biased;
        _ = signal.cancelled() => {
          events.push(
            MeteringEvent::new(&options.model, MeteringOutcome::Cancelled)
              .with_details("cancelled")
              .with_metadata(metadata.clone()),
          );
          false
        }
        _ = tokio::time::sleep(delay) => true,
      }
    } else {
      tokio::time::sleep(delay).await;
      true
    }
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
  #[serde(default)]
  finish_reason: Option<String>,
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
  use crate::test_support::{MockResponse, MockServer};
  use serde_json::json;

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

  fn completion_json(content: &str, usage: Value, finish_reason: &str) -> String {
    json!({
      "id": "chatcmpl-test",
      "object": "chat.completion",
      "choices": [{
        "index": 0,
        "message": { "role": "assistant", "content": content },
        "finish_reason": finish_reason,
      }],
      "usage": usage,
    })
    .to_string()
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
  fn unconfigured_provider_is_rejected_like_get_model() {
    for config in [
      test_config(None, None, None, None),
      test_config(Some("   "), Some("  "), None, None),
      test_config(Some(""), Some(""), None, Some("   ")),
    ] {
      match LlmClient::new(&config) {
        Err(LlmError::NotConfigured(provider)) => {
          assert_eq!(provider, "openai");
          assert_eq!(
            LlmError::NotConfigured(provider).message(),
            "LLM provider \"openai\" is not configured."
          );
        }
        other => panic!("expected NotConfigured, got {other:?}"),
      }
    }
    // OPENAI_BASE_URL alone enables openai (coreLlmProviders' enabled()).
    let config = test_config(None, Some("http://localhost:8080/v1"), None, None);
    let client = LlmClient::new(&config).expect("base URL enables openai");
    assert_eq!(client.provider(), LlmProvider::OpenAi);
    assert_eq!(client.base_url(), "http://localhost:8080/v1");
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

  #[tokio::test]
  async fn service_model_resolver_selects_custom_endpoint_headers_and_retry_model() {
    let server = MockServer::start(vec![MockResponse::json(
      200,
      completion_json(
        "ok",
        json!({"prompt_tokens": 1, "completion_tokens": 1}),
        "stop",
      ),
    )])
    .await;
    let config = test_config(None, None, None, None);
    let base = format!("{}/v1", server.base_url());
    let resolver: LlmModelResolver = Arc::new(move |_config, requested| {
      Ok(ResolvedLlmEndpoint {
        provider: "acme".into(),
        model_id: format!("acme:{requested}"),
        base_url: base.clone(),
        api_key: Some("acme-key".into()),
        headers: BTreeMap::from([("x-acme".to_string(), "1".to_string())]),
      })
    });
    let generation = scope_model_resolver(resolver, async {
      let client = LlmClient::for_model(&config, "gpt-4o-mini").expect("resolved client");
      assert_eq!(client.provider(), LlmProvider::Custom);
      assert_eq!(client.provider_name(), "acme");
      assert_eq!(client.resolve_model("gpt-4o-mini"), "acme:gpt-4o-mini");
      assert_eq!(client.resolve_model("gpt-4.1-mini"), "acme:gpt-4.1-mini");
      let model = client.resolve_model("gpt-4o-mini");
      client
        .generate(&[ChatMessage::user("hi")], &GenerateOptions::text(model))
        .await
    })
    .await
    .expect("generation");
    assert_eq!(generation.text, "ok");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/chat/completions");
    assert_eq!(
      requests[0].header("authorization").as_deref(),
      Some("Bearer acme-key")
    );
    assert_eq!(requests[0].header("x-acme").as_deref(), Some("1"));
    let body: Value = serde_json::from_str(&requests[0].body).expect("body");
    assert_eq!(body.get("model"), Some(&json!("acme:gpt-4o-mini")));
  }

  #[test]
  fn service_model_resolver_errors_propagate_and_scope_restores_config_selection() {
    let config = test_config(Some("sk-test"), None, None, None);
    let resolver: LlmModelResolver = Arc::new(|_config, _requested| {
      Err(LlmError::Provider(
        "LLM provider \"openai\" is not configured.".into(),
      ))
    });
    let error = scope_model_resolver(resolver, async {
      LlmClient::for_model(&config, "gpt-4o-mini")
        .err()
        .map(|error| error.to_string())
    });
    let error = futures::executor::block_on(error);
    assert_eq!(
      error.as_deref(),
      Some("LLM provider \"openai\" is not configured.")
    );
    // Outside the resolver scope, for_model falls back to config selection.
    let client = LlmClient::for_model(&config, "gpt-4o-mini").expect("config fallback");
    assert_eq!(client.provider(), LlmProvider::OpenAi);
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

  fn client_for(server: &MockServer, retries: usize) -> LlmClient {
    let config = test_config(
      Some("sk-test-key"),
      Some(&format!("{}/v1", server.base_url())),
      None,
      None,
    );
    LlmClient::new(&config)
      .expect("client construction failed")
      .with_retry_delays((0..retries).map(|_| Duration::ZERO))
      .with_request_timeout(Duration::from_secs(5))
  }

  #[tokio::test]
  async fn translates_request_and_response_over_http() {
    let server = MockServer::start(vec![MockResponse::json(
      200,
      completion_json(
        "{\"ok\":true}",
        json!({"prompt_tokens": 11, "completion_tokens": 7}),
        "stop",
      ),
    )])
    .await;
    let client = client_for(&server, 0);
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"}}});
    let options = GenerateOptions::json_schema("gpt-4o-mini", schema.clone())
      .temperature(0.25)
      .reasoning_effort("minimal");
    let messages = [ChatMessage::system("sys"), ChatMessage::user("hello")];
    let generation = client
      .generate(&messages, &options)
      .await
      .expect("stubbed success");
    assert_eq!(generation.text, "{\"ok\":true}");
    assert_eq!(generation.input_tokens, 11);
    assert_eq!(generation.output_tokens, 7);
    assert_eq!(generation.usage, Some(TokenUsage::new(11, 7)));
    assert!(!generation.usage_missing());
    assert_eq!(generation.finish_reason.as_deref(), Some("stop"));
    assert_eq!(generation.model, "gpt-4o-mini");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    assert_eq!(
      request.header("authorization").as_deref(),
      Some("Bearer sk-test-key")
    );
    let body: Value = serde_json::from_str(&request.body).expect("json request body");
    assert_eq!(body.get("model"), Some(&json!("gpt-4o-mini")));
    assert_eq!(body.get("temperature"), Some(&json!(0.25)));
    assert_eq!(body.get("reasoning_effort"), Some(&json!("minimal")));
    assert_eq!(
      body.pointer("/response_format/type"),
      Some(&json!("json_schema"))
    );
    assert_eq!(
      body.pointer("/response_format/json_schema/name"),
      Some(&json!("response_format"))
    );
    assert_eq!(
      body.pointer("/response_format/json_schema/strict"),
      Some(&json!(true))
    );
    assert_eq!(
      body.pointer("/response_format/json_schema/schema"),
      Some(&schema)
    );
    assert_eq!(
      body.get("messages"),
      Some(&json!([
        {"role": "system", "content": "sys"},
        {"role": "user", "content": "hello"}
      ]))
    );
  }

  #[tokio::test]
  async fn json_object_mode_sends_the_plain_json_response_format() {
    let server = MockServer::start(vec![MockResponse::json(
      200,
      completion_json(
        "{\"a\":1}",
        json!({"prompt_tokens": 1, "completion_tokens": 2}),
        "stop",
      ),
    )])
    .await;
    let client = client_for(&server, 0);
    client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::json_object("gpt-4o-mini"),
      )
      .await
      .expect("success");
    let body: Value = serde_json::from_str(&server.requests()[0].body).expect("body");
    assert_eq!(
      body.get("response_format"),
      Some(&json!({"type": "json_object"}))
    );
  }

  #[tokio::test]
  async fn malformed_completion_is_a_decode_error() {
    let server = MockServer::start(vec![
      MockResponse::json(200, "not json at all".to_string()),
      MockResponse::json(200, json!({"choices": []}).to_string()),
    ])
    .await;
    let client = client_for(&server, 0);
    let error = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
      )
      .await
      .expect_err("malformed body");
    assert!(matches!(error, LlmError::Decode(_)));
    let error = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
      )
      .await
      .expect_err("no choices");
    assert!(matches!(error, LlmError::Decode(_)));
  }

  #[tokio::test]
  async fn refusal_completion_becomes_a_refusal_error() {
    let server = MockServer::start(vec![MockResponse::json(
      200,
      json!({
        "choices": [{
          "message": {"role": "assistant", "content": null, "refusal": "I cannot help"},
          "finish_reason": "stop"
        }]
      })
      .to_string(),
    )])
    .await;
    let client = client_for(&server, 0);
    let error = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
      )
      .await
      .expect_err("refusal");
    assert!(error.is_refusal());
    assert!(matches!(error, LlmError::Refusal(_)));
  }

  #[tokio::test]
  async fn missing_usage_is_kept_distinct_from_zero_usage() {
    let server = MockServer::start(vec![
      MockResponse::json(
        200,
        json!({"choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]})
          .to_string(),
      ),
      MockResponse::json(
        200,
        completion_json(
          "ok",
          json!({"prompt_tokens": 0, "completion_tokens": 0}),
          "stop",
        ),
      ),
    ])
    .await;
    let client = client_for(&server, 0);
    let generation = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
      )
      .await
      .expect("first");
    assert!(generation.usage_missing());
    assert_eq!(generation.input_tokens, 0);
    let generation = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
      )
      .await
      .expect("second");
    assert!(!generation.usage_missing());
    assert_eq!(generation.usage, Some(TokenUsage::new(0, 0)));
  }

  #[tokio::test]
  async fn rate_limit_is_retried_then_succeeds_and_metered() {
    let server = MockServer::start(vec![
      MockResponse::json(
        429,
        "{\"error\":{\"message\":\"rate limit reached\"}}".to_string(),
      ),
      MockResponse::json(
        200,
        completion_json(
          "done",
          json!({"prompt_tokens": 3, "completion_tokens": 4}),
          "stop",
        ),
      ),
    ])
    .await;
    let client = client_for(&server, 2);
    let mut tracking = CostTracking::default();
    let metadata = Map::new();
    let generation = client
      .generate_with_tracking(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
        &mut tracking,
        "generateObject",
        &metadata,
      )
      .await
      .expect("retry succeeds");
    assert_eq!(generation.text, "done");
    assert_eq!(server.requests().len(), 2);
    let outcomes: Vec<MeteringOutcome> = tracking.events().iter().map(|e| e.outcome).collect();
    assert_eq!(
      outcomes,
      vec![MeteringOutcome::Retry, MeteringOutcome::Success]
    );
    assert_eq!(tracking.events()[0].status, Some(429));
    assert!(tracking.events()[0].usage_missing());
    assert_eq!(tracking.calls.len(), 1);
    assert_eq!(
      tracking.calls[0].metadata.get("gcDetails"),
      Some(&json!("generateObject"))
    );
    assert_eq!(
      tracking.calls[0].metadata.get("gcModel"),
      Some(&json!("gpt-4o-mini"))
    );
  }

  #[tokio::test]
  async fn persistent_rate_limit_returns_api_error_after_retries() {
    let server = MockServer::start(vec![
      MockResponse::json(429, "Quota exceeded".to_string()),
      MockResponse::json(429, "Quota exceeded".to_string()),
    ])
    .await;
    let client = client_for(&server, 1);
    let mut tracking = CostTracking::default();
    let error = client
      .generate_with_tracking(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
        &mut tracking,
        "generateObject",
        &Map::new(),
      )
      .await
      .expect_err("still rate limited");
    assert!(matches!(error, LlmError::Api { status: 429, .. }));
    assert!(error.is_quota_error());
    assert_eq!(server.requests().len(), 2);
    let outcomes: Vec<MeteringOutcome> = tracking.events().iter().map(|e| e.outcome).collect();
    assert_eq!(
      outcomes,
      vec![MeteringOutcome::Retry, MeteringOutcome::Failed]
    );
    assert!(tracking.calls.is_empty());
  }

  #[tokio::test]
  async fn timeout_cancels_the_request_and_records_a_cancelled_event() {
    let server = MockServer::start(vec![MockResponse::delayed(
      200,
      completion_json(
        "late",
        json!({"prompt_tokens": 1, "completion_tokens": 1}),
        "stop",
      ),
      Duration::from_millis(300),
    )])
    .await;
    let client = client_for(&server, 2);
    let mut tracking = CostTracking::default();
    let options = GenerateOptions::text("gpt-4o-mini").timeout(Duration::from_millis(40));
    let error = client
      .generate_with_tracking(
        &[ChatMessage::user("x")],
        &options,
        &mut tracking,
        "generateObject",
        &Map::new(),
      )
      .await
      .expect_err("times out");
    assert!(matches!(error, LlmError::Timeout(_)));
    // A timed-out call is not retried (matches the existing client policy).
    assert_eq!(server.requests().len(), 1);
    let outcomes: Vec<MeteringOutcome> = tracking.events().iter().map(|e| e.outcome).collect();
    assert_eq!(outcomes, vec![MeteringOutcome::Cancelled]);
    assert_eq!(tracking.events()[0].details.as_deref(), Some("timeout"));
    assert!(tracking.calls.is_empty());
  }

  #[tokio::test]
  async fn abort_signal_cancels_in_flight_request() {
    let server = MockServer::start(vec![MockResponse::delayed(
      200,
      completion_json(
        "late",
        json!({"prompt_tokens": 1, "completion_tokens": 1}),
        "stop",
      ),
      Duration::from_millis(300),
    )])
    .await;
    let client = client_for(&server, 0);
    let (handle, signal) = abort_channel();
    let options = GenerateOptions::text("gpt-4o-mini").abort_signal(signal);
    let mut tracking = CostTracking::default();
    let abort_task = tokio::spawn(async move {
      tokio::time::sleep(Duration::from_millis(30)).await;
      handle.abort();
    });
    let error = client
      .generate_with_tracking(
        &[ChatMessage::user("x")],
        &options,
        &mut tracking,
        "generateObject",
        &Map::new(),
      )
      .await
      .expect_err("aborted");
    abort_task.await.expect("abort task");
    assert!(matches!(error, LlmError::Cancelled(_)));
    let outcomes: Vec<MeteringOutcome> = tracking.events().iter().map(|e| e.outcome).collect();
    assert_eq!(outcomes, vec![MeteringOutcome::Cancelled]);
    assert_eq!(tracking.events()[0].details.as_deref(), Some("cancelled"));
  }

  #[tokio::test]
  async fn already_aborted_signal_does_not_send_a_request() {
    let server = MockServer::start(vec![]).await;
    let client = client_for(&server, 0);
    let (handle, signal) = abort_channel();
    handle.abort();
    let error = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini").abort_signal(signal),
      )
      .await
      .expect_err("aborted before send");
    assert!(matches!(error, LlmError::Cancelled(_)));
    assert_eq!(server.requests().len(), 0);
  }

  #[test]
  fn debug_redacts_api_key_and_redacts_base_url_credentials() {
    let config = test_config(
      Some("sk-super-secret-key"),
      Some("https://user:pass@proxy.example/v1?api_key=secret"),
      None,
      None,
    );
    let client = LlmClient::new(&config).expect("client construction failed");
    let debug = format!("{client:?}");
    assert!(!debug.contains("sk-super-secret-key"), "{debug}");
    assert!(!debug.contains("pass@"), "{debug}");
    assert!(!debug.contains("api_key=secret"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
  }

  #[test]
  fn provider_error_text_is_sanitized_and_bounded() {
    let raw = format!("bad\n\trequest: {}", "x".repeat(10_000));
    let sanitized = sanitize_provider_error(&raw);
    assert_eq!(sanitized.chars().count(), MAX_PROVIDER_ERROR_CHARS);
    assert!(!sanitized.contains('\n'));
    assert!(!sanitized.contains('\t'));
    assert!(sanitized.starts_with("bad request: xxx"));
    // Short quota phrases survive so retry/fallback classification still works.
    assert_eq!(
      sanitize_provider_error("  Quota\nexceeded  "),
      "Quota exceeded"
    );
  }

  #[tokio::test]
  async fn oversized_provider_response_is_rejected_without_retry() {
    let server = MockServer::start(vec![MockResponse::json(200, "x".repeat(4096))]).await;
    let client = client_for(&server, 2).with_max_response_bytes(64);
    let error = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
      )
      .await
      .expect_err("oversized body must fail");
    assert!(matches!(error, LlmError::Decode(ref message) if message.contains("byte limit")));
    assert_eq!(server.requests().len(), 1);
  }

  #[tokio::test]
  async fn provider_error_body_is_sanitized_for_callers() {
    let huge = format!(
      "{{\"error\":\"bad\nrequest {}\"}}",
      "secret-detail ".repeat(2_000)
    );
    let server = MockServer::start(vec![MockResponse::json(400, huge)]).await;
    let client = client_for(&server, 0);
    let error = client
      .generate(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
      )
      .await
      .expect_err("provider error");
    let LlmError::Api { status, message } = &error else {
      panic!("expected API error, got {error:?}");
    };
    assert_eq!(*status, 400);
    assert!(message.chars().count() <= MAX_PROVIDER_ERROR_CHARS);
    assert!(!message.contains('\n'));
    assert!(message.starts_with("{\"error\":\"bad request"));
    let failure = llm_error_to_failure(error);
    let firecrawl_types::ScrapeFailure::Unknown { inner } = failure else {
      panic!("expected Unknown failure");
    };
    assert_eq!(inner.chars().count(), MAX_PROVIDER_ERROR_CHARS);
    assert!(!inner.contains('\n'));
  }

  #[tokio::test]
  async fn metering_records_missing_usage_as_zero_cost_call() {
    let server = MockServer::start(vec![MockResponse::json(
      200,
      json!({"choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]})
        .to_string(),
    )])
    .await;
    let client = client_for(&server, 0);
    let mut tracking = CostTracking::default();
    client
      .generate_with_tracking(
        &[ChatMessage::user("x")],
        &GenerateOptions::text("gpt-4o-mini"),
        &mut tracking,
        "generateObject",
        &Map::new(),
      )
      .await
      .expect("success");
    assert_eq!(tracking.events.len(), 1);
    assert_eq!(tracking.events[0].outcome, MeteringOutcome::MissingUsage);
    assert!(tracking.events[0].usage_missing());
    assert_eq!(tracking.calls.len(), 1);
    assert_eq!(tracking.calls[0].tokens, None);
    assert_eq!(tracking.calls[0].cost, 0.0);
  }
}
