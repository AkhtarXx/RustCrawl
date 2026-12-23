//! Per-request context types and task-local propagation, re-exported from
//! `firecrawl_types::request_context` so the server service layer and the
//! worker share one definition of the stored job/crawl context readers.

pub use firecrawl_types::request_context::{
  BaseCaller, Caller, DataPolicy, Region, RequestContext, RequestContextError, RequestFacts,
  RequestState, ServiceSnapshot, context_allowed_vendors, context_threat_protection,
  context_us_only, crawl_context, current, is_current, job_context, request_context,
  require_current, scope, spawn, stored_zero_data_retention,
};

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::Value;
  use std::time::Duration;

  fn facts(team: &str, trace: &str) -> RequestFacts {
    RequestFacts {
      team_id: team.to_string(),
      trace_id: Some(trace.to_string()),
      ..RequestFacts::default()
    }
  }

  #[test]
  fn request_context_is_not_zdr_unless_told_so() {
    let ctx = request_context(RequestFacts {
      team_id: "t1".into(),
      ..RequestFacts::default()
    });
    assert!(!ctx.zero_data_retention);
    assert_eq!(ctx.owner, "t1");
    assert_eq!(ctx.flags, None);
  }

  #[test]
  fn stored_context_round_trips_with_unknown_keys() {
    let mut ctx = request_context(RequestFacts {
      team_id: "t1".into(),
      zero_data_retention: Some(true),
      flags: Some(Value::Null),
      ..RequestFacts::default()
    });
    ctx.extra.insert("custom".into(), Value::from(42));
    let json = serde_json::to_value(&ctx).unwrap_or_default();
    assert_eq!(json["flags"], Value::Null);
    let restored: RequestContext = serde_json::from_value(json).unwrap_or_default();
    assert!(restored.zero_data_retention);
    assert_eq!(restored.flags, Some(Value::Null));
    assert_eq!(restored.extra.get("custom"), Some(&Value::from(42)));
  }

  #[tokio::test]
  async fn concurrent_scopes_stay_isolated() {
    let a = scope(request_context(facts("team-a", "trace-a")), async {
      tokio::time::sleep(Duration::from_millis(20)).await;
      current()
    });
    let b = scope(request_context(facts("team-b", "trace-b")), async {
      tokio::time::sleep(Duration::from_millis(5)).await;
      current()
    });
    let (a, b) = tokio::join!(a, b);
    assert_eq!(a.as_ref().map(|ctx| ctx.owner.as_str()), Some("team-a"));
    assert_eq!(b.as_ref().map(|ctx| ctx.owner.as_str()), Some("team-b"));
    assert_eq!(a.as_ref().map(|ctx| ctx.trace_id.as_str()), Some("trace-a"));
    assert_eq!(b.as_ref().map(|ctx| ctx.trace_id.as_str()), Some("trace-b"));
  }

  #[tokio::test]
  async fn nested_scope_restores_outer_context() {
    let outer = request_context(facts("outer", "trace-outer"));
    scope(outer, async {
      let before = current().map(|ctx| ctx.owner);
      let inner = request_context(facts("inner", "trace-inner"));
      let during = scope(inner, async { current().map(|ctx| ctx.owner) }).await;
      let after = current().map(|ctx| ctx.owner);
      assert_eq!(before, Some("outer".into()));
      assert_eq!(during, Some("inner".into()));
      assert_eq!(after, Some("outer".into()));
    })
    .await;
    assert!(current().is_none());
  }

  #[tokio::test]
  async fn spawned_background_work_keeps_context_after_request_scope_ends() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = {
      let ctx = request_context(facts("owner-bg", "trace-bg"));
      scope(ctx, async move {
        let inner = current().unwrap_or_default();
        inner.state.add_warning("started");
        let background = spawn(inner, async move {
          tokio::time::sleep(Duration::from_millis(10)).await;
          let ctx = current();
          let _ = tx.send(ctx.map(|ctx| (ctx.owner, ctx.trace_id, ctx.state.warnings())));
        });
        (background,)
      })
      .await
    };
    let received = rx.await.unwrap_or(None);
    assert_eq!(
      received,
      Some((
        "owner-bg".to_string(),
        "trace-bg".to_string(),
        vec!["started".to_string()]
      ))
    );
    handle.0.await.unwrap_or_default();
    assert!(current().is_none());
  }
}
