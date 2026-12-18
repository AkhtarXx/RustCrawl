//! Reconcile the Rust worker's Redis concurrency leases. BullMQ owns pending
//! jobs, so repairing an expired lease leaves queued and live jobs intact.
use std::collections::HashSet;

use redis::aio::ConnectionManager;
use serde::Serialize;

const PREFIX: &str = "firecrawl-rs:team-scrape-leases:";
const CLEAN_EXPIRED: &str = r#"
local t = redis.call('TIME')
local now = t[1] * 1000 + math.floor(t[2] / 1000)
return redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now)
"#;

pub fn team_lease_key(team_id: &str) -> String {
  format!("{PREFIX}{team_id}")
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileSummary {
  pub teams_scanned: usize,
  pub teams_with_drift: usize,
  pub jobs_requeued: usize,
  pub jobs_started: usize,
  pub expired_leases_removed: u64,
}

pub async fn reconcile_team_leases(
  redis: &ConnectionManager,
  team_id: Option<&str>,
) -> Result<ReconcileSummary, redis::RedisError> {
  let mut connection = redis.clone();
  let mut summary = ReconcileSummary::default();
  if let Some(team_id) = team_id {
    reconcile_key(&mut connection, &team_lease_key(team_id), &mut summary).await?;
    return Ok(summary);
  }
  let mut visited = HashSet::new();
  let mut cursor = 0_u64;
  loop {
    let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
      .arg(cursor)
      .arg("MATCH")
      .arg(format!("{PREFIX}*"))
      .arg("COUNT")
      .arg(128)
      .query_async(&mut connection)
      .await?;
    for key in keys {
      if visited.insert(key.clone()) {
        reconcile_key(&mut connection, &key, &mut summary).await?;
      }
    }
    if next == 0 {
      break;
    }
    cursor = next;
  }
  Ok(summary)
}

async fn reconcile_key(
  connection: &mut ConnectionManager,
  key: &str,
  summary: &mut ReconcileSummary,
) -> Result<(), redis::RedisError> {
  let removed: u64 = redis::cmd("EVAL")
    .arg(CLEAN_EXPIRED)
    .arg(1)
    .arg(key)
    .query_async(connection)
    .await?;
  summary.teams_scanned = summary.teams_scanned.saturating_add(1);
  if removed > 0 {
    summary.teams_with_drift = summary.teams_with_drift.saturating_add(1);
    summary.expired_leases_removed = summary.expired_leases_removed.saturating_add(removed);
  }
  Ok(())
}

#[cfg(all(test, feature = "integration"))]
mod tests {
  use super::*;

  #[tokio::test]
  async fn integration_repair_removes_expired_leases_only() -> Result<(), Box<dyn std::error::Error>>
  {
    let redis = crate::connect_redis(&std::env::var("REDIS_URL")?).await?;
    let mut connection = redis.clone();
    let team = uuid::Uuid::new_v4().to_string();
    let key = team_lease_key(&team);
    let _: u64 = redis::cmd("ZADD")
      .arg(&key)
      .arg(0)
      .arg("expired")
      .arg(i64::MAX / 2)
      .arg("active")
      .query_async(&mut connection)
      .await?;
    let summary = reconcile_team_leases(&redis, Some(&team)).await?;
    assert_eq!(summary.teams_with_drift, 1);
    assert_eq!(summary.expired_leases_removed, 1);
    let members: Vec<String> = redis::cmd("ZRANGE")
      .arg(&key)
      .arg(0)
      .arg(-1)
      .query_async(&mut connection)
      .await?;
    assert_eq!(members, ["active"]);
    assert_eq!(
      reconcile_team_leases(&redis, Some(&team))
        .await?
        .expired_leases_removed,
      0
    );
    let _: u64 = redis::cmd("DEL")
      .arg(&key)
      .query_async(&mut connection)
      .await?;
    Ok(())
  }
}
