//! Self-hosted webhook delivery, ported from
//! `apps/api/src/services/webhook/{config,index,delivery,types,schema}.ts`
//! and the default `directWebhooks` module in `apps/api/src/service/defaults.ts`.
//!
//! Payload key order, header names (`X-Firecrawl-Signature`) and the HMAC
//! construction are byte-identical to the original. The self-host delivery
//! path is a single POST attempt (the original's `directWebhooks.deliver`
//! calls the transport exactly once; there is no retry/backoff loop to port).

use std::collections::BTreeMap;
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

use firecrawl_types::Config;
use firecrawl_types::net::GuardedClient;

/// `WebhookEvent` from `services/webhook/types.ts`. The extract/monitor
/// events belong to cloud features that this port does not ship.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookEvent {
  CrawlStarted,
  CrawlPage,
  CrawlCompleted,
  BatchScrapeStarted,
  BatchScrapePage,
  BatchScrapeCompleted,
}

impl WebhookEvent {
  /// The wire name, matching the original enum values exactly.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::CrawlStarted => "crawl.started",
      Self::CrawlPage => "crawl.page",
      Self::CrawlCompleted => "crawl.completed",
      Self::BatchScrapeStarted => "batch_scrape.started",
      Self::BatchScrapePage => "batch_scrape.page",
      Self::BatchScrapeCompleted => "batch_scrape.completed",
    }
  }
}

/// The events a self-host webhook subscribes to by default, from
/// `services/webhook/config.ts`.
pub const DEFAULT_WEBHOOK_EVENTS: [&str; 4] = ["completed", "failed", "page", "started"];

/// `webhookEventMatchesFilter` from `services/webhook/delivery.ts`: an event
/// passes when the configured list is empty, or it names the full event, its
/// legacy subtype (`page`), or its namespace suffix (`monitor.check.completed`).
pub fn webhook_event_matches_filter(
  configured_events: Option<&[String]>,
  event: WebhookEvent,
) -> bool {
  let Some(events) = configured_events else {
    return true;
  };
  if events.is_empty() {
    return true;
  }
  let name = event.as_str();
  let parts: Vec<&str> = name.split('.').collect();
  let legacy_sub_type = parts.get(1).copied().unwrap_or_default();
  let namespace_suffix = parts
    .get(1..)
    .map(|rest| rest.join("."))
    .unwrap_or_default();
  events.iter().any(|configured| {
    configured == name || configured == legacy_sub_type || configured == namespace_suffix.as_str()
  })
}

/// `WebhookConfig` from `services/webhook/schema.ts`: either a bare URL string
/// or the strict object form, with `x-firecrawl-signature` blacklisted as a
/// custom header.
#[derive(Debug, Clone, PartialEq)]
pub struct WebhookConfig {
  pub url: String,
  pub headers: BTreeMap<String, String>,
  pub metadata: BTreeMap<String, String>,
  pub events: Vec<String>,
}

/// The header the original refuses to let a caller set on their own.
const BLACKLISTED_WEBHOOK_HEADER: &str = "x-firecrawl-signature";

impl WebhookConfig {
  /// Parses the wire form: a string is shorthand for `{ url }`; an object
  /// fills `headers`/`metadata` with `{}` and `events` with the default list
  /// when absent. Returns `None` when the payload is not a webhook config.
  pub fn from_value(value: &Value) -> Option<Self> {
    match value {
      Value::String(url) => Some(Self {
        url: url.clone(),
        headers: BTreeMap::new(),
        metadata: BTreeMap::new(),
        events: DEFAULT_WEBHOOK_EVENTS
          .iter()
          .map(|event| event.to_string())
          .collect(),
      }),
      Value::Object(fields) => {
        let url = fields.get("url")?.as_str()?.to_string();
        let headers = string_map(fields.get("headers"));
        let headers = headers
          .into_iter()
          .filter(|(key, _)| key.to_ascii_lowercase() != BLACKLISTED_WEBHOOK_HEADER)
          .collect();
        Some(Self {
          url,
          headers,
          metadata: string_map(fields.get("metadata")),
          events: fields
            .get("events")
            .and_then(Value::as_array)
            .map(|events| {
              events
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
            })
            .unwrap_or_else(|| {
              DEFAULT_WEBHOOK_EVENTS
                .iter()
                .map(|event| event.to_string())
                .collect()
            }),
        })
      }
      _ => None,
    }
  }
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
  let mut out = BTreeMap::new();
  if let Some(Value::Object(fields)) = value {
    for (key, entry) in fields {
      if let Value::String(text) = entry {
        out.insert(key.clone(), text.clone());
      }
    }
  }
  out
}

/// Reads `DISABLE_WEBHOOK_DELIVERY` like the original's live `config` read.
fn webhook_delivery_disabled() -> bool {
  std::env::var("DISABLE_WEBHOOK_DELIVERY")
    .map(|value| {
      matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes"
      )
    })
    .unwrap_or(false)
}

/// `getWebhookConfig` from `services/webhook/config.ts`. Priority: the
/// request's own webhook, then `SELF_HOSTED_WEBHOOK_URL` with `{{JOB_ID}}`
/// replaced. The signing secret is always the self-host HMAC secret (the
/// original's `directWebhooks.signingSecret` reads it lazily from config).
pub fn get_webhook_config(
  config: &Config,
  _team_id: &str,
  job_id: &str,
  webhook: Option<&Value>,
) -> Option<(WebhookConfig, Option<String>)> {
  if let Some(webhook) = webhook.filter(|value| !value.is_null()) {
    let parsed = WebhookConfig::from_value(webhook)?;
    return Some((parsed, config.self_hosted_webhook_hmac_secret.clone()));
  }
  let self_hosted = config
    .self_hosted_webhook_url
    .as_deref()
    .map(|url| url.replace("{{JOB_ID}}", job_id))?;
  Some((
    WebhookConfig {
      url: self_hosted,
      headers: BTreeMap::new(),
      metadata: BTreeMap::new(),
      events: DEFAULT_WEBHOOK_EVENTS
        .iter()
        .map(|event| event.to_string())
        .collect(),
    },
    config.self_hosted_webhook_hmac_secret.clone(),
  ))
}

/// The webhook sender's fixed context, from `WebhookSenderContext`.
#[derive(Debug, Clone)]
pub struct WebhookSenderContext {
  pub team_id: String,
  pub job_id: String,
  pub v0: bool,
  pub zero_data_retention: bool,
}

/// `WebhookSendResult` from `services/webhook/delivery.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookSendResult {
  pub attempted: bool,
  pub delivered: Option<bool>,
  pub skipped: Option<bool>,
  pub status_code: Option<u16>,
}

/// `WebhookSender` from `services/webhook/delivery.ts`: signs the payload and
/// POSTs it exactly once, like the self-host `directWebhooks` transport.
#[derive(Debug, Clone)]
pub struct WebhookSender {
  config: WebhookConfig,
  secret: Option<String>,
  context: WebhookSenderContext,
  http: GuardedClient,
}

impl WebhookSender {
  /// Builds a sender for one delivery context; `http` is shared per process.
  pub fn new(
    config: WebhookConfig,
    secret: Option<String>,
    context: WebhookSenderContext,
    http: GuardedClient,
  ) -> Self {
    Self {
      config,
      secret,
      context,
      http,
    }
  }

  /// The v0/v1 payload, mirroring `WebhookPayload` field order.
  fn build_payload(
    &self,
    event: WebhookEvent,
    success: bool,
    data: &Value,
    error: Option<&str>,
  ) -> Value {
    let webhook_id = uuid::Uuid::new_v4().to_string();
    let mut payload = serde_json::Map::new();
    payload.insert("success".to_string(), Value::Bool(success));
    payload.insert(
      "type".to_string(),
      Value::String(event.as_str().to_string()),
    );
    if self.context.v0 {
      payload.insert(
        "jobId".to_string(),
        Value::String(self.context.job_id.clone()),
      );
    } else {
      payload.insert("id".to_string(), Value::String(self.context.job_id.clone()));
    }
    payload.insert("webhookId".to_string(), Value::String(webhook_id));
    payload.insert("data".to_string(), data.clone());
    if let Some(error) = error {
      payload.insert("error".to_string(), Value::String(error.to_string()));
    }
    payload.insert(
      "metadata".to_string(),
      serde_json::to_value(&self.config.metadata)
        .unwrap_or_else(|_| Value::Object(serde_json::Map::new())),
    );
    Value::Object(payload)
  }

  /// `send`: skips when delivery is disabled or the event is filtered out;
  /// otherwise performs one signed POST.
  pub async fn send(
    &self,
    event: WebhookEvent,
    success: bool,
    data: Value,
    error: Option<String>,
  ) -> WebhookSendResult {
    if webhook_delivery_disabled() {
      return WebhookSendResult {
        attempted: false,
        delivered: None,
        skipped: Some(true),
        status_code: None,
      };
    }
    if !webhook_event_matches_filter(Some(&self.config.events), event) {
      return WebhookSendResult {
        attempted: false,
        delivered: None,
        skipped: Some(true),
        status_code: None,
      };
    }
    self.deliver(event, success, &data, error.as_deref()).await
  }

  /// `deliver`: private-IP guard, then a single POST with the v0/v1 timeout.
  async fn deliver(
    &self,
    event: WebhookEvent,
    success: bool,
    data: &Value,
    error: Option<&str>,
  ) -> WebhookSendResult {
    let request = match self
      .http
      .request(reqwest::Method::POST, &self.config.url)
      .await
    {
      Ok(request) => request,
      Err(reason) => {
        tracing::warn!(reason, "Aborting webhook call to an insecure target");
        return WebhookSendResult {
          attempted: true,
          delivered: None,
          skipped: Some(true),
          status_code: None,
        };
      }
    };

    let payload = self.build_payload(event, success, data, error);
    // The signature covers the exact bytes that are POSTed.
    let body = serde_json::to_string(&payload).unwrap_or_else(|_| "null".to_string());
    let timeout_ms = if self.context.v0 { 30_000 } else { 10_000 };

    let mut request = request
      .header("Content-Type", "application/json")
      .timeout(Duration::from_millis(timeout_ms));
    for (key, value) in &self.config.headers {
      request = request.header(key, value);
    }
    if let Some(secret) = &self.secret {
      request = request.header("X-Firecrawl-Signature", signature_header(secret, &body));
    }

    match request.body(body).send().await {
      Ok(response) => {
        let status = response.status().as_u16();
        if response.status().is_success() {
          WebhookSendResult {
            attempted: true,
            delivered: Some(true),
            skipped: None,
            status_code: Some(status),
          }
        } else {
          // The original throws `Unexpected response status: ${status}`; the
          // fire-and-forget callers swallow it, so it is logged here.
          tracing::error!("Unexpected response status: {status}");
          WebhookSendResult {
            attempted: true,
            delivered: Some(false),
            skipped: None,
            status_code: Some(status),
          }
        }
      }
      Err(err) => {
        tracing::error!(?err, "Failed to send webhook");
        WebhookSendResult {
          attempted: true,
          delivered: None,
          skipped: None,
          status_code: None,
        }
      }
    }
  }
}

/// The shared process-wide webhook client (`getSecureDispatcherNoCookies`).
pub fn webhook_http_client(config: &Config) -> GuardedClient {
  static SHARED_HTTP: std::sync::OnceLock<GuardedClient> = std::sync::OnceLock::new();
  SHARED_HTTP
    .get_or_init(|| GuardedClient::new(config, MAX_WEBHOOK_REDIRECTS, false, |builder| builder))
    .clone()
}

const MAX_WEBHOOK_REDIRECTS: usize = 20;

/// One worker-side webhook delivery: the payload of the original's
/// `void sender.send(event, success, data, error)` calls.
#[derive(Debug)]
pub struct WebhookPayload {
  pub event: WebhookEvent,
  pub success: bool,
  pub data: Value,
  pub error: Option<String>,
}

/// Dispatches an event through the deployment that started this worker.
pub type WebhookDispatch =
  dyn Fn(&Config, Option<&Value>, &str, &str, WebhookPayload) + Send + Sync;

impl crate::WorkerState {
  pub(crate) fn dispatch_webhook(
    &self,
    webhook: Option<&Value>,
    team_id: &str,
    job_id: &str,
    payload: WebhookPayload,
  ) {
    match &self.modules.webhooks {
      Some(dispatch) => dispatch(&self.config, webhook, team_id, job_id, payload),
      None => spawn_webhook_event(&self.config, webhook, team_id, job_id, payload),
    }
  }
}

/// Fire-and-forget webhook delivery, the `void sender.send(...)` pattern the
/// original uses for every worker-side event. Builds a sender from the
/// request/stored webhook (falling back to `SELF_HOSTED_WEBHOOK_URL`) and
/// spawns the POST so job processing never waits on the receiver.
pub fn spawn_webhook_event(
  config: &Config,
  webhook: Option<&Value>,
  team_id: &str,
  job_id: &str,
  payload: WebhookPayload,
) {
  let Some((webhook_config, secret)) = get_webhook_config(config, team_id, job_id, webhook) else {
    return;
  };
  let sender = WebhookSender::new(
    webhook_config,
    secret,
    WebhookSenderContext {
      team_id: team_id.to_string(),
      job_id: job_id.to_string(),
      v0: false,
      zero_data_retention: false,
    },
    webhook_http_client(config),
  );
  let job_id = job_id.to_string();
  tokio::spawn(async move {
    let result = sender
      .send(payload.event, payload.success, payload.data, payload.error)
      .await;
    tracing::debug!(job_id, ?result, "Webhook delivery finished");
  });
}

/// `sha256=<hex hmac>` for the `X-Firecrawl-Signature` header, ported from
/// `WebhookSender.deliver`.
pub fn signature_header(secret: &str, body: &str) -> String {
  let mut mac = match Hmac::<Sha256>::new_from_slice(secret.as_bytes()) {
    Ok(mac) => mac,
    // HMAC-SHA256 accepts keys of any length, so this arm is unreachable.
    Err(_) => return "sha256=".to_string(),
  };
  mac.update(body.as_bytes());
  format!("sha256={}", hex_encode(&mac.finalize().into_bytes()))
}

/// Lowercase hex encoding (the original's `hmac.digest("hex")`).
fn hex_encode(bytes: &[u8]) -> String {
  let mut out = String::with_capacity(bytes.len().saturating_mul(2));
  for byte in bytes {
    out.push_str(&format!("{byte:02x}"));
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  fn config_with(url: Option<&str>) -> Config {
    let mut config = Config::from_env();
    config.self_hosted_webhook_url = url.map(str::to_string);
    config.self_hosted_webhook_hmac_secret = Some("secret".to_string());
    config
  }

  #[test]
  fn filter_matches_full_names_and_legacy_subtypes() {
    // Ported from delivery.test.ts "keeps legacy subtype filters".
    let page = vec!["page".to_string()];
    assert!(webhook_event_matches_filter(
      Some(&page),
      WebhookEvent::CrawlPage
    ));
    let completed = vec!["completed".to_string()];
    assert!(webhook_event_matches_filter(
      Some(&completed),
      WebhookEvent::CrawlCompleted
    ));
    // Full names match too, and empty/absent lists let everything through.
    let full = vec!["crawl.page".to_string()];
    assert!(webhook_event_matches_filter(
      Some(&full),
      WebhookEvent::CrawlPage
    ));
    assert!(!webhook_event_matches_filter(
      Some(&full),
      WebhookEvent::CrawlCompleted
    ));
    assert!(webhook_event_matches_filter(
      Some(&[]),
      WebhookEvent::CrawlPage
    ));
    assert!(webhook_event_matches_filter(
      None,
      WebhookEvent::BatchScrapePage
    ));
  }

  #[test]
  fn config_prefers_the_request_webhook() {
    let config = config_with(Some("https://self.example/{{JOB_ID}}"));
    let webhook =
      serde_json::json!({ "url": "https://hooks.example.com/events", "events": ["page"] });
    let (parsed, secret) =
      get_webhook_config(&config, "team", "crawl-1", Some(&webhook)).expect("webhook config");
    assert_eq!(parsed.url, "https://hooks.example.com/events");
    assert_eq!(parsed.events, vec!["page".to_string()]);
    assert_eq!(secret.as_deref(), Some("secret"));
  }

  #[test]
  fn self_hosted_url_replaces_job_id() {
    let config = config_with(Some("https://hooks.example.com/{{JOB_ID}}"));
    let (parsed, _) = get_webhook_config(&config, "team", "job-77", None).expect("webhook config");
    assert_eq!(parsed.url, "https://hooks.example.com/job-77");
    assert_eq!(
      parsed.events,
      vec!["completed", "failed", "page", "started"]
    );
  }

  #[test]
  fn webhook_shorthand_string_is_a_url() {
    let parsed = WebhookConfig::from_value(&serde_json::json!("https://hooks.example.com"))
      .expect("webhook config");
    assert_eq!(parsed.url, "https://hooks.example.com");
    assert!(parsed.headers.is_empty());
  }

  #[test]
  fn signature_blacklisted_headers_are_dropped() {
    let webhook = serde_json::json!({
      "url": "https://hooks.example.com",
      "headers": { "X-Firecrawl-Signature": "forged", "X-Custom": "value" }
    });
    let parsed = WebhookConfig::from_value(&webhook).expect("webhook config");
    assert!(!parsed.headers.contains_key("X-Firecrawl-Signature"));
    assert_eq!(
      parsed.headers.get("X-Custom").map(String::as_str),
      Some("value")
    );
  }

  #[test]
  fn payload_shape_is_v0_or_v1() {
    let http = webhook_http_client(&Config::from_env());
    let context_v1 = WebhookSenderContext {
      team_id: "team".to_string(),
      job_id: "crawl-1".to_string(),
      v0: false,
      zero_data_retention: false,
    };
    let sender = WebhookSender::new(
      WebhookConfig::from_value(&serde_json::json!("https://hooks.example.com")).expect("config"),
      None,
      context_v1,
      http,
    );
    let payload = sender.build_payload(
      WebhookEvent::CrawlPage,
      false,
      &serde_json::json!([{ "metadata": { "sourceURL": "https://example.com" } }]),
      Some("boom"),
    );
    let fields = payload.as_object().expect("payload object");
    // Key order and spelling, exactly like the original object literal.
    let keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    assert_eq!(
      keys,
      vec![
        "success",
        "type",
        "id",
        "webhookId",
        "data",
        "error",
        "metadata"
      ]
    );
    assert_eq!(fields.get("id"), Some(&serde_json::json!("crawl-1")));
    assert_eq!(fields.get("error"), Some(&serde_json::json!("boom")));

    let mut context_v0 = sender.context.clone();
    context_v0.v0 = true;
    let sender_v0 = WebhookSender::new(
      sender.config.clone(),
      None,
      context_v0,
      webhook_http_client(&Config::from_env()),
    );
    let payload = sender_v0.build_payload(
      WebhookEvent::CrawlCompleted,
      true,
      &serde_json::json!([]),
      None,
    );
    let fields = payload.as_object().expect("payload object");
    assert_eq!(fields.get("jobId"), Some(&serde_json::json!("crawl-1")));
    assert!(!fields.contains_key("id"));
    assert!(!fields.contains_key("error"));
  }

  #[test]
  fn signature_header_shape() {
    let body = r#"{"success":true}"#;
    let signature = signature_header("test-hmac-secret", body);
    assert!(signature.starts_with("sha256="));
    let hex = signature.strip_prefix("sha256=").unwrap_or_default();
    assert_eq!(hex.len(), 64);
    assert!(
      hex
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    // Deterministic and secret-dependent, like the original HMAC.
    assert_eq!(signature, signature_header("test-hmac-secret", body));
    assert_ne!(signature, signature_header("other-secret", body));
    assert_ne!(
      signature,
      signature_header("test-hmac-secret", "other body")
    );
  }

  #[test]
  fn signature_header_matches_an_independently_built_hmac() {
    // Cross-check the header against a second HMAC construction, proving the
    // digest bytes are hex-encoded (not base64/raw) and prefixed correctly.
    let body = r#"{"success":true,"type":"crawl.page"}"#;
    let signature = signature_header("test-hmac-secret", body);
    let hex = signature.strip_prefix("sha256=").unwrap_or_default();
    assert_eq!(hex.len(), 64);
    assert!(
      hex
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );

    let mut mac = match Hmac::<Sha256>::new_from_slice(b"test-hmac-secret") {
      Ok(mac) => mac,
      Err(_) => return,
    };
    mac.update(body.as_bytes());
    let digest = mac.finalize().into_bytes();
    let expected = format!(
      "sha256={}",
      digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
    );
    assert_eq!(signature, expected);
    // Deterministic, secret- and body-dependent.
    assert_eq!(signature, signature_header("test-hmac-secret", body));
    assert_ne!(signature, signature_header("other-secret", body));
  }
}
