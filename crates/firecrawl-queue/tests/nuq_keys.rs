//! Generated reference vectors from upstream NuqFdbKeyspace and fdb-tuple 1.0.0.
#![cfg(feature = "nuq-wire")]
use firecrawl_queue::nuq_wire::Keyspace;
fn hex(data: &[u8]) -> String {
  data.iter().map(|b| format!("{b:02x}")).collect()
}
#[test]
fn matches_node_keyspace() -> Result<(), Box<dyn std::error::Error>> {
  let vectors: serde_json::Value = serde_json::from_str(include_str!("nuq-key-vectors.json"))?;
  let ks = Keyspace("scrape");
  let actual = ks.job_meta("team-0\0🌍");
  assert_eq!(vectors["jobMeta"], hex(&actual));
  let actual = ks.job_status("team-0\0🌍");
  assert_eq!(vectors["jobStatus"], hex(&actual));
  let actual = ks.job_data("team-0\0🌍", 17);
  assert_eq!(vectors["jobData"], hex(&actual));
  let actual = ks.job_data_range("team-0\0🌍");
  assert_eq!(
    vectors["jobDataRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.job_returnvalue("team-0\0🌍", 17);
  assert_eq!(vectors["jobReturnvalue"], hex(&actual));
  let actual = ks.job_returnvalue_range("team-0\0🌍");
  assert_eq!(
    vectors["jobReturnvalueRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.job_failed_reason("team-0\0🌍");
  assert_eq!(vectors["jobFailedReason"], hex(&actual));
  let actual = ks.job_range("team-0\0🌍");
  assert_eq!(
    vectors["jobRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.team_limit("team-0\0🌍");
  assert_eq!(vectors["teamLimit"], hex(&actual));
  let actual = ks.team_range();
  assert_eq!(
    vectors["teamRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.team_active("team-0\0🌍");
  assert_eq!(vectors["teamActive"], hex(&actual));
  let actual = ks.team_active_index("team-0\0🌍");
  assert_eq!(vectors["teamActiveIndex"], hex(&actual));
  let actual = ks.team_active_index_range();
  assert_eq!(
    vectors["teamActiveIndexRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.team_pending_count("team-0\0🌍");
  assert_eq!(vectors["teamPendingCount"], hex(&actual));
  let actual = ks.team_shard_count("team-0\0🌍", 17);
  assert_eq!(vectors["teamShardCount"], hex(&actual));
  let actual = ks.team_shard_count_range("team-0\0🌍");
  assert_eq!(
    vectors["teamShardCountRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.team_pending_key("team-0\0🌍", 17, -9, 1712568000666, "team-4\0🌍");
  assert_eq!(vectors["teamPendingKey"], hex(&actual));
  let actual = ks.team_pending_shard_range("team-0\0🌍", 17);
  assert_eq!(
    vectors["teamPendingShardRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.key_limit("team-0\0🌍");
  assert_eq!(vectors["keyLimit"], hex(&actual));
  let actual = ks.key_active("team-0\0🌍");
  assert_eq!(vectors["keyActive"], hex(&actual));
  let actual = ks.key_pending_count("team-0\0🌍");
  assert_eq!(vectors["keyPendingCount"], hex(&actual));
  let actual = ks.key_pending_key("team-0\0🌍", -9, 1712568000666, "team-3\0🌍");
  assert_eq!(vectors["keyPendingKey"], hex(&actual));
  let actual = ks.key_pending_range("team-0\0🌍");
  assert_eq!(
    vectors["keyPendingRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.group_meta("team-0\0🌍");
  assert_eq!(vectors["groupMeta"], hex(&actual));
  let actual = ks.group_remaining("team-0\0🌍");
  assert_eq!(vectors["groupRemaining"], hex(&actual));
  let actual = ks.group_crawl_active("team-0\0🌍");
  assert_eq!(vectors["groupCrawlActive"], hex(&actual));
  let actual = ks.group_status_count("team-0\0🌍", "team-1\0🌍");
  assert_eq!(vectors["groupStatusCount"], hex(&actual));
  let actual = ks.group_status_count_range("team-0\0🌍");
  assert_eq!(
    vectors["groupStatusCountRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.group_pending_count("team-0\0🌍");
  assert_eq!(vectors["groupPendingCount"], hex(&actual));
  let actual = ks.group_pending_key("team-0\0🌍", -9, 1712568000666, "team-3\0🌍");
  assert_eq!(vectors["groupPendingKey"], hex(&actual));
  let actual = ks.group_pending_range("team-0\0🌍");
  assert_eq!(
    vectors["groupPendingRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.group_job("team-0\0🌍", "team-1\0🌍");
  assert_eq!(vectors["groupJob"], hex(&actual));
  let actual = ks.group_job_range("team-0\0🌍");
  assert_eq!(
    vectors["groupJobRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.group_done_prefix("team-0\0🌍");
  assert_eq!(vectors["groupDonePrefix"], hex(&actual));
  let actual = ks.group_done_range("team-0\0🌍");
  assert_eq!(
    vectors["groupDoneRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.group_finished_job("team-0\0🌍");
  assert_eq!(vectors["groupFinishedJob"], hex(&actual));
  let actual = ks.group_range("team-0\0🌍");
  assert_eq!(
    vectors["groupRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.ongoing_group("team-0\0🌍", "team-1\0🌍");
  assert_eq!(vectors["ongoingGroup"], hex(&actual));
  let actual = ks.ongoing_group_range("team-0\0🌍");
  assert_eq!(
    vectors["ongoingGroupRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.ready_prefix(17, -9);
  assert_eq!(vectors["readyPrefix"], hex(&actual));
  let actual = ks.ready_shard_range(17);
  assert_eq!(
    vectors["readyShardRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.ready_shard_count(17);
  assert_eq!(vectors["readyShardCount"], hex(&actual));
  let actual = ks.ready_shard_count_range();
  assert_eq!(
    vectors["readyShardCountRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.lease(17, 1712568000666, "team-2\0🌍");
  assert_eq!(vectors["lease"], hex(&actual));
  let actual = ks.lease_range();
  assert_eq!(
    vectors["leaseRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.lease_scan_range(17, 1712568000666);
  assert_eq!(
    vectors["leaseScanRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.backlog_timeout(17, 1712568000666, "team-2\0🌍");
  assert_eq!(vectors["backlogTimeout"], hex(&actual));
  let actual = ks.backlog_timeout_scan_range(17, 1712568000666);
  assert_eq!(
    vectors["backlogTimeoutScanRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.delayed(17, 1712568000666, "team-2\0🌍");
  assert_eq!(vectors["delayed"], hex(&actual));
  let actual = ks.delayed_scan_range(17, 1712568000666);
  assert_eq!(
    vectors["delayedScanRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.job_expiry(17, 1712568000666, "team-2\0🌍");
  assert_eq!(vectors["jobExpiry"], hex(&actual));
  let actual = ks.job_expiry_scan_range(17, 1712568000666);
  assert_eq!(
    vectors["jobExpiryScanRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.group_expiry(1712568000666, "team-1\0🌍");
  assert_eq!(vectors["groupExpiry"], hex(&actual));
  let actual = ks.group_expiry_scan_range(1712568000666);
  assert_eq!(
    vectors["groupExpiryScanRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.task_group_finish("team-0\0🌍");
  assert_eq!(vectors["taskGroupFinish"], hex(&actual));
  let actual = ks.task_group_finish_range();
  assert_eq!(
    vectors["taskGroupFinishRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.task_group_cancel("team-0\0🌍");
  assert_eq!(vectors["taskGroupCancel"], hex(&actual));
  let actual = ks.task_group_cancel_range();
  assert_eq!(
    vectors["taskGroupCancelRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.task_team_raise("team-0\0🌍");
  assert_eq!(vectors["taskTeamRaise"], hex(&actual));
  let actual = ks.task_team_raise_range();
  assert_eq!(
    vectors["taskTeamRaiseRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.task_key_raise("team-0\0🌍");
  assert_eq!(vectors["taskKeyRaise"], hex(&actual));
  let actual = ks.task_key_raise_range();
  assert_eq!(
    vectors["taskKeyRaiseRange"],
    serde_json::json!([hex(&actual.start), hex(&actual.end)])
  );
  let actual = ks.sweeper_lock();
  assert_eq!(vectors["sweeperLock"], hex(&actual));
  Ok(())
}
