//! Per-request context builders and readers, ported from
//! `apps/api/src/lib/request-context.ts`.
//!
//! Upstream keeps one `RequestContext` value per unit of work: it is built
//! once by `requestContext()` when a request is accepted (or by the service
//! for work it starts itself), stored on the request and on every job payload
//! and crawl record, and copied whole from there. The readers in this module
//! recover a context from the two stored shapes (a scrape job payload and a
//! crawl record), including payloads written before the `ctx` field existed,
//! and answer the data-policy questions (`contextUsOnly`,
//! `contextAllowedVendors`, `storedZeroDataRetention`,
//! `contextThreatProtection`) that routing and vendor selection ask.
//!
//! The core types and the async task-local propagation live in
//! [`crate::service::request_context`]; this module re-exports them and adds
//! the storage/fallback readers of the upstream `lib` file.

use serde_json::Value;

pub use crate::service::request_context::{
  BaseCaller, Caller, DataPolicy, Region, RequestContext, RequestContextError, RequestFacts,
  RequestState, ServiceSnapshot, current, is_current, request_context, require_current, scope,
  spawn,
};

fn string_field(value: &Value, key: &str) -> Option<String> {
  value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn bool_field(value: &Value, key: &str) -> Option<bool> {
  value.get(key).and_then(Value::as_bool)
}

fn nested<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
  value.get(key).filter(|value| value.is_object())
}

/// The context a scrape job runs under. A payload written before the context
/// existed has none, so the same facts are taken from the fields that have
/// always carried them (`team_id`, `zeroDataRetention`, `internalOptions`,
/// `apiKeyId`, `billing`).
pub fn job_context(data: &Value) -> RequestContext {
  if let Some(ctx) = nested(data, "ctx")
    && let Ok(mut context) = serde_json::from_value::<RequestContext>(ctx.clone())
  {
    context.fill_tracking_defaults();
    return context;
  }
  let options = if data.get("mode").and_then(Value::as_str) == Some("kickoff_sitemap") {
    None
  } else {
    nested(data, "internalOptions")
  };
  let mut facts = RequestFacts::default();
  facts.team_id = string_field(data, "team_id").unwrap_or_else(|| "bypass".to_string());
  facts.zero_data_retention = bool_field(data, "zeroDataRetention");
  facts.flags = options
    .and_then(|options| options.get("teamFlags"))
    .cloned();
  facts.org_id = options.and_then(|options| options.get("orgId")).cloned();
  facts.api_key_id = data.get("apiKeyId").cloned();
  facts.billing = data.get("billing").cloned();
  request_context(facts)
}

/// The context a crawl runs under, with the same fallback as [`job_context`].
pub fn crawl_context(crawl: &Value) -> RequestContext {
  if let Some(ctx) = nested(crawl, "ctx")
    && let Ok(mut context) = serde_json::from_value::<RequestContext>(ctx.clone())
  {
    context.fill_tracking_defaults();
    return context;
  }
  let options = nested(crawl, "internalOptions");
  let mut facts = RequestFacts::default();
  facts.team_id = string_field(crawl, "team_id").unwrap_or_else(|| "bypass".to_string());
  facts.zero_data_retention = bool_field(crawl, "zeroDataRetention");
  facts.flags = options
    .and_then(|options| options.get("teamFlags"))
    .cloned();
  facts.org_id = options.and_then(|options| options.get("orgId")).cloned();
  request_context(facts)
}

/// Whether a stored payload or crawl record is under zero data retention,
/// `None` when it does not say. The nested `ctx.zeroDataRetention` wins over
/// the older top-level field.
pub fn stored_zero_data_retention(stored: &Value) -> Option<bool> {
  if let Some(nested_ctx) = nested(stored, "ctx")
    && let Some(value) = bool_field(nested_ctx, "zeroDataRetention")
  {
    return Some(value);
  }
  bool_field(stored, "zeroDataRetention")
}

/// Whether the work must stay in US regions, by the context or the live team.
/// The live team's data policy is the newer source; a legacy `usOnly` flag on
/// the context, its stored team flags, or the live team still counts.
pub fn context_us_only(ctx: Option<&RequestContext>, team: Option<&Value>) -> bool {
  let ctx_policy_us = ctx
    .and_then(|ctx| ctx.data_policy.as_ref())
    .is_some_and(|policy| policy.region == Some(Region::Us));
  let ctx_us_only = ctx.is_some_and(|ctx| ctx.us_only == Some(true));
  let ctx_flag = ctx
    .and_then(|ctx| ctx.flags.as_ref())
    .and_then(|flags| flags.get("usOnly"))
    .and_then(Value::as_bool)
    .unwrap_or(false);
  let team_policy_us = team
    .and_then(|team| team.get("dataPolicy"))
    .and_then(|policy| policy.get("region"))
    .and_then(Value::as_str)
    == Some("us");
  let team_flag = team
    .and_then(|team| team.get("flags"))
    .and_then(|flags| flags.get("usOnly"))
    .and_then(Value::as_bool)
    .unwrap_or(false);
  ctx_policy_us || ctx_us_only || ctx_flag || team_policy_us || team_flag
}

/// The vendor ids the work may use, `None` when there is no limit. A live
/// team policy replaces the stored context policy, including its empty list
/// ("allow none").
pub fn context_allowed_vendors(
  ctx: Option<&RequestContext>,
  team: Option<&Value>,
) -> Option<Vec<String>> {
  if let Some(policy) = team
    .and_then(|team| team.get("dataPolicy"))
    .filter(|v| v.is_object())
  {
    return policy.get("allowedVendors").and_then(|vendors| {
      vendors.as_array().map(|list| {
        list
          .iter()
          .filter_map(Value::as_str)
          .map(str::to_string)
          .collect()
      })
    });
  }
  ctx
    .and_then(|ctx| ctx.data_policy.as_ref())
    .and_then(|policy| policy.allowed_vendors.clone())
}

/// Reads an optional threat protection policy attached to a request context
/// by a policy module, without coupling the core context type to a policy
/// shape: `ctx.policy.threatProtection`.
pub fn context_threat_protection(ctx: &RequestContext) -> Option<Value> {
  ctx
    .extra
    .get("policy")
    .and_then(|policy| policy.get("threatProtection"))
    .cloned()
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn job_context_prefers_stored_ctx_and_preserves_unknown_keys() {
    let payload = json!({
      "team_id": "legacy",
      "ctx": {
        "teamId": "stored",
        "zeroDataRetention": true,
        "customKey": "kept",
      }
    });
    let ctx = job_context(&payload);
    assert_eq!(ctx.team_id, "stored");
    assert!(ctx.zero_data_retention);
    assert_eq!(ctx.extra.get("customKey"), Some(&json!("kept")));
  }

  #[test]
  fn job_context_falls_back_to_legacy_fields() {
    let payload = json!({
      "team_id": "t1",
      "zeroDataRetention": true,
      "apiKeyId": 7,
      "billing": { "mode": "test" },
      "internalOptions": {
        "teamFlags": { "usOnly": true },
        "orgId": "org-1"
      }
    });
    let ctx = job_context(&payload);
    assert_eq!(ctx.team_id, "t1");
    assert!(ctx.zero_data_retention);
    assert_eq!(ctx.api_key_id, Some(json!(7)));
    assert_eq!(ctx.org_id, Some(json!("org-1")));
    assert_eq!(ctx.flags, Some(json!({ "usOnly": true })));
    assert!(context_us_only(Some(&ctx), None));
  }

  #[test]
  fn job_context_reads_sitemap_jobs_without_internal_options() {
    let payload = json!({ "mode": "kickoff_sitemap", "team_id": "t2" });
    let ctx = job_context(&payload);
    assert_eq!(ctx.team_id, "t2");
    assert!(!ctx.zero_data_retention);
    assert_eq!(ctx.flags, None);
  }

  #[test]
  fn crawl_context_reads_stored_and_legacy_shapes() {
    let stored = crawl_context(&json!({
      "ctx": { "teamId": "c1", "zeroDataRetention": true }
    }));
    assert_eq!(stored.team_id, "c1");
    assert!(stored.zero_data_retention);
    let legacy = crawl_context(&json!({
      "team_id": "c2",
      "internalOptions": { "teamFlags": { "usOnly": true }, "orgId": "org-2" }
    }));
    assert_eq!(legacy.team_id, "c2");
    assert!(!legacy.zero_data_retention);
    assert_eq!(legacy.org_id, Some(json!("org-2")));
  }

  #[test]
  fn stored_zero_data_retention_prefers_context_and_ignores_absent() {
    assert_eq!(
      stored_zero_data_retention(&json!({
        "ctx": { "zeroDataRetention": true }, "zeroDataRetention": false
      })),
      Some(true)
    );
    assert_eq!(
      stored_zero_data_retention(&json!({ "zeroDataRetention": false })),
      Some(false)
    );
    assert_eq!(stored_zero_data_retention(&json!({})), None);
    assert_eq!(stored_zero_data_retention(&Value::Null), None);
  }

  #[test]
  fn data_policy_reads_prefer_live_team_policy() {
    let ctx = RequestContext {
      data_policy: Some(DataPolicy {
        region: Some(Region::Us),
        allowed_vendors: Some(vec!["a".into()]),
      }),
      ..RequestContext::default()
    };
    assert!(context_us_only(Some(&ctx), None));
    assert_eq!(
      context_allowed_vendors(Some(&ctx), None),
      Some(vec!["a".to_string()])
    );
    let team = json!({
      "dataPolicy": { "region": "any", "allowedVendors": ["b", "c"] }
    });
    assert_eq!(
      context_allowed_vendors(Some(&ctx), Some(&team)),
      Some(vec!["b".to_string(), "c".to_string()])
    );
    let us_team = json!({ "flags": { "usOnly": true } });
    assert!(context_us_only(None, Some(&us_team)));
    // US-only is an OR across the context and the live team: a US context
    // stays US-only even when the live team says "any".
    assert!(context_us_only(
      Some(&ctx),
      Some(&json!({"dataPolicy": {"region": "any"}}))
    ));
    let non_us_ctx = RequestContext {
      data_policy: Some(DataPolicy {
        region: Some(Region::Any),
        allowed_vendors: None,
      }),
      ..RequestContext::default()
    };
    assert!(!context_us_only(
      Some(&non_us_ctx),
      Some(&json!({"dataPolicy": {"region": "any"}}))
    ));
  }

  #[test]
  fn threat_protection_is_read_from_policy_extension() {
    let mut ctx = RequestContext::default();
    ctx.extra.insert(
      "policy".into(),
      json!({ "threatProtection": { "mode": "strict" } }),
    );
    assert_eq!(
      context_threat_protection(&ctx),
      Some(json!({ "mode": "strict" }))
    );
    assert_eq!(context_threat_protection(&RequestContext::default()), None);
  }
}
