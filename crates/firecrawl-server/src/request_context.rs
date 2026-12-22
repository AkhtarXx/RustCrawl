//! Per-request context builders and readers, re-exported from
//! `firecrawl_types::request_context` (upstream `apps/api/src/lib/request-context.ts`
//! plus `apps/api/src/service/request-context.ts`).

pub use firecrawl_types::request_context::*;

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{Value, json};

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
