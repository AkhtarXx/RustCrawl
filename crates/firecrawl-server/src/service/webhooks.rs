//! Service-layer webhook dispatch: builds the upstream v1 webhook payload,
//! asks the `webhooks` module for the signing secret, and hands the delivery
//! to `WebhooksModule::deliver` with the signed HTTP POST as its `send`
//! callback. Core controllers (for example the batch scrape `started` event)
//! use this so a replaced webhooks module controls delivery and queueing.

use std::sync::Arc;
use std::time::Duration;

use firecrawl_types::Config;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::request_context::{RequestContext, current, spawn};
use crate::service::Service;
use crate::service::modules::{
  WebhookContext, WebhookDelivery, WebhookDeliveryResult, WebhookResponse,
};
use firecrawl_worker::{
  WebhookConfig, WebhookEvent, get_webhook_config, signature_header, webhook_event_matches_filter,
  webhook_http_client,
};

/// `DISABLE_WEBHOOK_DELIVERY` checked at call time, like the worker sender.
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

/// Builds the v1 `WebhookPayload` object with the same key order as the
/// worker's `WebhookSender` (`success, type, id, webhookId, data, error,
/// metadata`).
fn build_payload(
  config: &WebhookConfig,
  job_id: &str,
  event: WebhookEvent,
  success: bool,
  data: &Value,
  error: Option<&str>,
) -> Value {
  let mut payload = Map::new();
  payload.insert("success".to_string(), Value::Bool(success));
  payload.insert(
    "type".to_string(),
    Value::String(event.as_str().to_string()),
  );
  payload.insert("id".to_string(), Value::String(job_id.to_string()));
  payload.insert(
    "webhookId".to_string(),
    Value::String(Uuid::new_v4().to_string()),
  );
  payload.insert("data".to_string(), data.clone());
  if let Some(error) = error {
    payload.insert("error".to_string(), Value::String(error.to_string()));
  }
  payload.insert(
    "metadata".to_string(),
    serde_json::to_value(&config.metadata).unwrap_or_else(|_| Value::Object(Map::new())),
  );
  Value::Object(payload)
}

/// Delivers one webhook event through `service.modules.webhooks`.
///
/// Returns `None` when delivery is disabled, the event is filtered out, or no
/// webhook target is configured. The `send` callback performs the signed
/// in-process HTTP POST with the worker's SSRF-guarded client and v1 timeout;
/// a custom module may queue the delivery or skip calling `send` entirely.
#[allow(clippy::too_many_arguments)]
pub async fn deliver_webhook_event(
  service: &Service,
  config: &Config,
  webhook: Option<&Value>,
  team_id: &str,
  job_id: &str,
  event: WebhookEvent,
  success: bool,
  data: Value,
  error: Option<String>,
  request_ctx: Option<RequestContext>,
) -> Option<Result<WebhookDeliveryResult, String>> {
  if webhook_delivery_disabled() {
    return None;
  }
  let (webhook_config, _) = get_webhook_config(config, team_id, job_id, webhook)?;
  if !webhook_event_matches_filter(Some(&webhook_config.events), event) {
    return None;
  }

  let secret = service.modules.webhooks.signing_secret().await;
  let payload = build_payload(
    &webhook_config,
    job_id,
    event,
    success,
    &data,
    error.as_deref(),
  );
  let context = WebhookContext {
    team_id: Some(team_id.to_string()),
    job_id: Some(job_id.to_string()),
    event: Some(event.as_str().to_string()),
    request_id: request_ctx.as_ref().and_then(|ctx| ctx.request_id.clone()),
    ctx: request_ctx,
  };
  let delivery = WebhookDelivery {
    url: webhook_config.url.clone(),
    payload: payload.clone(),
    headers: webhook_config.headers.clone(),
  };

  let url = webhook_config.url.clone();
  let headers = webhook_config.headers.clone();
  let http = webhook_http_client(config);
  let body = serde_json::to_string(&payload).unwrap_or_else(|_| "null".to_string());
  let send = Box::pin(async move {
    let request = http
      .request(reqwest::Method::POST, &url)
      .await
      .map_err(|reason| reason.to_string())?;
    let mut request = request
      .header("Content-Type", "application/json")
      .timeout(Duration::from_millis(10_000));
    for (name, value) in &headers {
      request = request.header(name, value);
    }
    if let Some(secret) = &secret {
      request = request.header("X-Firecrawl-Signature", signature_header(secret, &body));
    }
    let response = request
      .body(body)
      .send()
      .await
      .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    if response.status().is_success() {
      Ok(WebhookResponse { ok: true, status })
    } else {
      Err(format!("Unexpected response status: {status}"))
    }
  });

  Some(
    service
      .modules
      .webhooks
      .deliver(&context, &delivery, send)
      .await,
  )
}

/// Fire-and-forget webhook delivery through the service's webhooks module,
/// preserving the originating request context for background work. Mirrors
/// the upstream `void sender.send(...)` call sites.
#[allow(clippy::too_many_arguments)]
pub fn spawn_webhook_event(
  service: Arc<Service>,
  config: Config,
  webhook: Option<Value>,
  team_id: String,
  job_id: String,
  event: WebhookEvent,
  success: bool,
  data: Value,
  error: Option<String>,
) {
  let ctx = current().unwrap_or_default();
  let delivery_job_id = job_id.clone();
  spawn(ctx, async move {
    let request_ctx = current();
    let result = deliver_webhook_event(
      &service,
      &config,
      webhook.as_ref(),
      &team_id,
      &job_id,
      event,
      success,
      data,
      error,
      request_ctx,
    )
    .await;
    match result {
      Some(Ok(result)) => {
        tracing::debug!(job_id = %delivery_job_id, ?result, "Webhook delivery finished");
      }
      Some(Err(error)) => {
        tracing::warn!(job_id = %delivery_job_id, %error, "Webhook delivery failed");
      }
      None => {}
    }
  });
}
