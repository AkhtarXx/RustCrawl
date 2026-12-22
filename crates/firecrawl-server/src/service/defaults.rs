//! Default open-source module implementations, ported from
//! `apps/api/src/service/defaults.ts`.
//!
//! Constructing the defaults never reads configuration, queues or storage
//! clients: the upload store is in-memory, the idempotency Redis client is
//! created on the first claim, and the webhook secret is resolved at call
//! time.

use std::sync::Arc;

use crate::service::modules::{
  DirectWebhooks, IdempotencyModule, LogsMessages, MemoryUploads, Modules, NoBlocklist, NoLimits,
  OpenAuth, QueueJobStore, RedisIdempotency, UnmeteredBilling, UnrestrictedPolicy,
};

/// Default authentication module admitting every request under `team_id`
/// (`"bypass"` when omitted).
pub fn open_auth(team_id: impl Into<String>) -> OpenAuth {
  OpenAuth::new(team_id)
}

/// Empty blocklist that allows every URL.
pub fn no_blocklist() -> NoBlocklist {
  NoBlocklist
}

/// Default limits module: unlimited concurrency, base priority and no queue
/// backend override.
pub fn no_limits() -> NoLimits {
  NoLimits
}

/// Default billing module: authorizes every request and records no charges.
pub fn unmetered_billing() -> UnmeteredBilling {
  UnmeteredBilling
}

/// Default user-facing messages pointing operators at local logs and config.
pub fn logs_messages() -> LogsMessages {
  LogsMessages
}

/// In-memory upload storage for single-instance deployments.
pub fn memory_uploads() -> MemoryUploads {
  MemoryUploads::new()
}

/// Default job store backed by the job queue's inline results.
pub fn queue_job_store() -> QueueJobStore {
  QueueJobStore
}

/// Redis-backed idempotency module using the default 24 hour TTL.
pub fn redis_idempotency() -> Result<RedisIdempotency, String> {
  RedisIdempotency::new()
}

/// Redis-backed idempotency module with a custom TTL in seconds.
pub fn redis_idempotency_with_ttl(ttl_seconds: u64) -> Result<RedisIdempotency, String> {
  RedisIdempotency::with_ttl(ttl_seconds)
}

/// In-process webhook module reading `SELF_HOSTED_WEBHOOK_HMAC_SECRET` at call
/// time.
pub fn direct_webhooks() -> DirectWebhooks {
  DirectWebhooks::from_config()
}

/// Default policy module admitting every request with no restrictions.
pub fn unrestricted_policy() -> UnrestrictedPolicy {
  UnrestrictedPolicy
}

/// Returns fresh instances of every default module slot.
pub fn default_modules() -> Modules {
  let idempotency: Arc<dyn IdempotencyModule> = match RedisIdempotency::new() {
    Ok(module) => Arc::new(module),
    // The default TTL is valid, so this branch is unreachable; fall back to a
    // module that refuses claims rather than panicking.
    Err(message) => Arc::new(UnavailableIdempotency { message }),
  };
  Modules {
    auth: Arc::new(open_auth("bypass")),
    billing: Arc::new(unmetered_billing()),
    blocklist: Arc::new(no_blocklist()),
    limits: Arc::new(no_limits()),
    messages: Arc::new(logs_messages()),
    policy: Arc::new(unrestricted_policy()),
    uploads: Arc::new(memory_uploads()),
    job_store: Arc::new(queue_job_store()),
    idempotency,
    webhooks: Arc::new(direct_webhooks()),
  }
}

#[derive(Debug)]
struct UnavailableIdempotency {
  message: String,
}

impl IdempotencyModule for UnavailableIdempotency {
  fn claim<'a>(
    &'a self,
    _key: &'a str,
    _ctx: &'a crate::request_context::RequestContext,
  ) -> crate::service::modules::ModuleFuture<'a, Result<bool, String>> {
    let message = self.message.clone();
    Box::pin(async move { Err(message) })
  }
}

/// Default modules typed as their concrete default types, mirroring the
/// upstream `DefaultModules` type.
#[derive(Debug)]
pub struct DefaultModules {
  pub auth: OpenAuth,
  pub billing: UnmeteredBilling,
  pub blocklist: NoBlocklist,
  pub limits: NoLimits,
  pub messages: LogsMessages,
  pub policy: UnrestrictedPolicy,
  pub uploads: MemoryUploads,
  pub job_store: QueueJobStore,
  pub idempotency: RedisIdempotency,
  pub webhooks: DirectWebhooks,
}

impl Default for DefaultModules {
  fn default() -> Self {
    Self {
      auth: open_auth("bypass"),
      billing: unmetered_billing(),
      blocklist: no_blocklist(),
      limits: no_limits(),
      messages: logs_messages(),
      policy: unrestricted_policy(),
      uploads: memory_uploads(),
      job_store: queue_job_store(),
      idempotency: RedisIdempotency::new().unwrap_or_else(|_| {
        RedisIdempotency::from_valid_parts(1, Arc::new(|_, _| Box::pin(async { Ok(false) })))
      }),
      webhooks: direct_webhooks(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::request_context::{RequestContext, RequestFacts, request_context};
  use crate::service::modules::{
    AuthRequest, BillingOperation, BlocklistCheckOptions, JobPriorityInput, MessagesModule,
    ModulesConfig,
  };
  use serde_json::json;

  struct CustomMessages;

  impl MessagesModule for CustomMessages {
    fn error_contact(&self, _error_id: Option<&str>) -> String {
      "custom error contact".to_string()
    }
    fn restricted_country_contact(&self) -> String {
      "custom country".to_string()
    }
    fn all_engines_failed_contact(&self) -> String {
      "custom engines".to_string()
    }
    fn file_fetch_proxy_error(&self, _kind: crate::service::modules::FetchProxyFileKind) -> String {
      "custom proxy".to_string()
    }
    fn file_prefetch_failed_contact(&self) -> String {
      "custom prefetch".to_string()
    }
  }

  #[tokio::test]
  async fn fills_omitted_module_slots_with_builtin_defaults() {
    let modules = Modules::from_config(ModulesConfig::default());
    assert_eq!(modules.names().len(), 10);
    let mut sorted = modules.names();
    sorted.sort();
    assert_eq!(modules.names(), sorted);
    // Default queue/limits/request behavior.
    let ctx = request_context(RequestFacts {
      team_id: "bypass".into(),
      ..RequestFacts::default()
    });
    assert_eq!(modules.limits.concurrency(&ctx).await, None);
    assert_eq!(modules.limits.team_concurrency("bypass").await, None);
    assert_eq!(
      modules
        .limits
        .job_priority(&JobPriorityInput {
          ctx: ctx.clone(),
          base: 3
        })
        .await,
      3
    );
    assert_eq!(modules.limits.queue_backend(&ctx).await, None);
    assert!(!modules.job_store.stores_results_externally());
    assert!(matches!(
      modules
        .job_store
        .owner("missing", crate::service::modules::JobKind::Scrape)
        .await,
      Ok(None)
    ));
    assert_eq!(modules.job_store.usage("missing").await, Ok(None));
    assert_eq!(
      modules.auth.authenticate(&AuthRequest::default()).await,
      crate::service::modules::AuthResult::allow("bypass")
    );
    assert!(!modules.blocklist.is_blocked(
      "https://example.test",
      &ctx,
      &BlocklistCheckOptions::default()
    ));
    assert!(modules.blocklist.init().await.is_ok());
    assert_eq!(
      modules
        .billing
        .authorize(&crate::service::modules::AuthorizeInput {
          caller: crate::request_context::Caller {
            team_id: "bypass".into()
          },
          operation: BillingOperation::Scrape,
          stage: None,
          requested_units: None,
          ctx: Some(ctx.clone()),
          state: None,
        })
        .await,
      crate::service::modules::Authorization::Allowed {
        max_units: None,
        clamped_limit: None,
        handle: None,
        bypass_billing: false
      }
    );
    assert_eq!(
      modules
        .billing
        .charge(&crate::service::modules::ChargeEvent {
          kind: BillingOperation::Scrape,
          ctx: ctx.clone(),
          request_id: None,
          job_id: None,
          results: None,
          urls: None,
          cost_tracking: None,
        })
        .await,
      None
    );
    assert_eq!(
      modules.messages.error_contact(None),
      "An error occurred. Please check your logs for more details."
    );
    assert_eq!(modules.uploads.driver().name(), "local");
    assert_eq!(modules.webhooks.signing_secret().await, None);
    let policy = modules
      .policy
      .admit(&crate::service::modules::AdmitInput {
        kind: "scrape".into(),
        caller: crate::request_context::Caller {
          team_id: "bypass".into(),
        },
        body: json!({ "url": "https://example.test" }),
        path: None,
        method: None,
        headers: Default::default(),
      })
      .await;
    assert!(policy.is_ok());
  }

  #[tokio::test]
  async fn keeps_defaults_for_unspecified_slots_and_snapshots_provided_modules() {
    let defaults = default_modules();
    let configured = Modules::from_config(ModulesConfig::new().messages(CustomMessages));
    assert_eq!(
      configured.messages.error_contact(Some("x")),
      "custom error contact"
    );
    // Siblings keep the default behavior.
    assert_eq!(
      configured
        .limits
        .job_priority(&JobPriorityInput {
          ctx: RequestContext::default(),
          base: 9
        })
        .await,
      9
    );
    assert_eq!(
      configured
        .limits
        .concurrency(&RequestContext::default())
        .await,
      None
    );
    assert_eq!(defaults.names(), configured.names());
    // Upload driver default is still the memory driver.
    assert_eq!(configured.uploads.driver().name(), "local");
  }
}
