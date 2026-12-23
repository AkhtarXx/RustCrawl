//! Portable tests for the transactional NuQ core using the in-memory
//! transaction. Live FoundationDB behavior (conflicts, retries, cross-language
//! interop) is exercised separately by scripts/audit/probe_nuq_fdb.py.

use crate::groups::{GroupOptions, cancel_group_core, create_group_core, ongoing_by_owner_core};
use crate::ops::{
  Held, MAX_STALLS, OpsCtx, pop_team_pending, release_slots_and_promote, set_status_queued,
  terminal_accounting, try_complete_group,
};
use crate::queue::{
  AtomicEnqueueError, AtomicEnqueueRunner, EnqueuedJob, Gate, JobOptions, KeyGate, NewJob,
  OutcomeKind, PreparedJob, QueueConfig, RollbackOutcome, TakeOutcome, add_jobs_atomic_core,
  add_jobs_batch_core, finish_or_fail_core, group_any_job_core, group_jobs_core,
  group_numeric_stats_core, preflight_enqueue_core, prepare_jobs, read_job_core, remove_job_core,
  rollback_enqueued_core, split_batches, take_from_shard_core,
};
use crate::sweeper::{
  SWEEP_LOCK_TTL_MS, finish_group_cancel_task_core, process_backlog_timeout_core,
  process_delayed_core, process_expired_lease_core, process_group_cancel_round_core,
  process_group_finish_task_core, process_job_expiry_batch_core, process_key_raise_task_core,
  process_team_raise_task_core, try_acquire_lock_core,
};
use crate::tx::{Error, MockTx, Tx, TxContext};
use firecrawl_queue::nuq_wire::{
  COUNTABLE, CRAWL_GATED, Entry, GATED, GROUP_ACCOUNTED, GroupMeta, GroupStatus, JobMeta,
  JobStatus, KEY_GATED, Keyspace, Location, Status, decode_i64, normalize_owner_id, time_bucket,
};
use serde_json::{Value, json};
use std::num::NonZeroU32;

fn cfg(name: &str) -> QueueConfig {
  let mut config = QueueConfig::new(name, NonZeroU32::MIN, NonZeroU32::MIN);
  config.team_pending_shards = NonZeroU32::MIN;
  config
}

fn job(id: &str, owner: Option<&str>, group: Option<&str>, data: Value) -> NewJob {
  NewJob {
    id: id.to_owned(),
    data,
    options: JobOptions {
      owner_id: owner.map(str::to_owned),
      group_id: group.map(str::to_owned),
      ..JobOptions::default()
    },
  }
}

fn gate(team_limit: Option<i64>, queue_cap: i64, key: Option<(&str, i64)>) -> Gate {
  Gate {
    team_limit,
    queue_cap,
    key: key.map(|(id, limit)| KeyGate {
      id: id.to_owned(),
      limit,
    }),
  }
}

async fn enqueue(
  tx: &MockTx,
  config: &QueueConfig,
  jobs: &[NewJob],
  gate: &Gate,
  now: i64,
) -> Result<Vec<crate::queue::EnqueuedJob>, Error<std::convert::Infallible>> {
  let key_id = if gate.team_limit.is_some() {
    gate.key.as_ref().map(|k| k.id.as_str())
  } else {
    None
  };
  let (owner, prepared) = prepare_jobs(config, jobs, key_id, now)?;
  let batches = split_batches(prepared)?;
  let mut out = Vec::new();
  for batch in batches {
    let mut results = add_jobs_batch_core(tx, config, &batch, owner.as_deref(), gate, now).await?;
    out.append(&mut results);
  }
  Ok(out)
}

fn status(tx: &MockTx, queue: &str, id: &str) -> Option<JobStatus> {
  let raw = tx.get_raw(&Keyspace(queue).job_status(id))?;
  serde_json::from_slice(&raw).ok()
}

fn meta(tx: &MockTx, queue: &str, id: &str) -> Option<JobMeta> {
  let raw = tx.get_raw(&Keyspace(queue).job_meta(id))?;
  serde_json::from_slice(&raw).ok()
}

fn counter(tx: &MockTx, key: &[u8]) -> i64 {
  decode_i64(tx.get_raw(key).unwrap_or_default().as_slice())
}

fn ready_count(tx: &MockTx, queue: &str) -> i64 {
  let ks = Keyspace(queue);
  let r = ks.ready_shard_count_range();
  tx.range(&r.start, &r.end)
    .iter()
    .map(|(_, v)| decode_i64(v))
    .sum()
}

fn team_active(tx: &MockTx, queue: &str, owner: &str) -> i64 {
  let owner = normalize_owner_id(owner);
  counter(tx, &Keyspace(queue).team_active(&owner))
}

fn team_pending(tx: &MockTx, queue: &str, owner: &str) -> i64 {
  let owner = normalize_owner_id(owner);
  counter(tx, &Keyspace(queue).team_pending_count(&owner))
}

fn key_active(tx: &MockTx, queue: &str, key: &str) -> i64 {
  counter(tx, &Keyspace(queue).key_active(key))
}

fn group_counter(tx: &MockTx, queue: &str, gid: &str, suffix: &str) -> i64 {
  let ks = Keyspace(queue);
  let key = match suffix {
    "rem" => ks.group_remaining(gid),
    "cact" => ks.group_crawl_active(gid),
    "qn" => ks.group_pending_count(gid),
    "pending" => ks.group_status_count(gid, "pending"),
    "queued" => ks.group_status_count(gid, "queued"),
    "active" => ks.group_status_count(gid, "active"),
    "completed" => ks.group_status_count(gid, "completed"),
    "failed" => ks.group_status_count(gid, "failed"),
    _ => panic!("unknown suffix"),
  };
  counter(tx, &key)
}

async fn claim(
  tx: &MockTx,
  config: &QueueConfig,
  id: &str,
  lock: &str,
  now: i64,
) -> Result<Option<crate::queue::ClaimedJobView>, Box<dyn std::error::Error>> {
  let shard = i64::from(time_bucket(id, config.ready_shards));
  match take_from_shard_core(tx, config, shard, lock, now).await? {
    TakeOutcome::Job(job) => Ok(Some(job)),
    TakeOutcome::Empty | TakeOutcome::Dropped => Ok(None),
  }
}

#[derive(Debug, thiserror::Error)]
#[error("injected FoundationDB transaction failure")]
struct InjectedError;

fn never(error: std::convert::Infallible) -> InjectedError {
  match error {}
}

/// Transaction view over a `MockTx` whose error type can carry an injected
/// transaction failure (unlike `Infallible`).
struct FaultyTx<'a> {
  inner: &'a MockTx,
}

impl Tx for FaultyTx<'_> {
  type Error = InjectedError;
  async fn get(&self, key: &[u8], snapshot: bool) -> Result<Option<Vec<u8>>, Self::Error> {
    self.inner.get(key, snapshot).await.map_err(never)
  }
  async fn get_range(
    &self,
    begin: &[u8],
    end: &[u8],
    limit: Option<usize>,
    snapshot: bool,
  ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Self::Error> {
    self
      .inner
      .get_range(begin, end, limit, snapshot)
      .await
      .map_err(never)
  }
  async fn get_read_version(&self) -> Result<i64, Self::Error> {
    self.inner.get_read_version().await.map_err(never)
  }
  fn set(&self, key: &[u8], value: &[u8]) {
    self.inner.set(key, value);
  }
  fn clear(&self, key: &[u8]) {
    self.inner.clear(key);
  }
  fn clear_range(&self, begin: &[u8], end: &[u8]) {
    self.inner.clear_range(begin, end);
  }
  fn add(&self, key: &[u8], delta: i64) {
    self.inner.add(key, delta);
  }
  fn set_versionstamped_key(&self, prefix: &[u8], value: &[u8], suffix: &[u8]) {
    self.inner.set_versionstamped_key(prefix, value, suffix);
  }
}

/// Portable in-memory atomic enqueue runner. Each chunk runs against the
/// shared `MockTx`; failures restore the pre-chunk snapshot to emulate an
/// aborted FoundationDB transaction, and rollback failures can be injected.
struct MockAtomicRunner<'a> {
  tx: &'a MockTx,
  fail_chunk: Option<usize>,
  fail_rollbacks: usize,
  complete_after_chunk: Option<usize>,
  preflight_calls: usize,
  enqueue_calls: usize,
  rollback_calls: usize,
}

impl<'a> MockAtomicRunner<'a> {
  fn new(tx: &'a MockTx) -> Self {
    Self {
      tx,
      fail_chunk: None,
      fail_rollbacks: 0,
      complete_after_chunk: None,
      preflight_calls: 0,
      enqueue_calls: 0,
      rollback_calls: 0,
    }
  }
  fn failing_on_chunk(tx: &'a MockTx, chunk: usize) -> Self {
    Self {
      fail_chunk: Some(chunk),
      ..Self::new(tx)
    }
  }
}

impl AtomicEnqueueRunner for MockAtomicRunner<'_> {
  type Error = Error<InjectedError>;

  async fn preflight(
    &mut self,
    config: &QueueConfig,
    batches: &[Vec<PreparedJob>],
    owner: Option<&str>,
    gate: &Gate,
  ) -> Result<(), Self::Error> {
    self.preflight_calls += 1;
    preflight_enqueue_core(&FaultyTx { inner: self.tx }, config, batches, owner, gate).await
  }

  async fn enqueue_chunk(
    &mut self,
    config: &QueueConfig,
    batch: &[PreparedJob],
    owner: Option<&str>,
    gate: &Gate,
    now: i64,
  ) -> Result<Vec<EnqueuedJob>, Self::Error> {
    let index = self.enqueue_calls;
    self.enqueue_calls += 1;
    let snapshot = self.tx.snapshot();
    let result = add_jobs_batch_core(
      &FaultyTx { inner: self.tx },
      config,
      batch,
      owner,
      gate,
      now,
    )
    .await;
    if self.fail_chunk == Some(index) {
      // Simulate a commit-time transaction failure: discard every write.
      self.tx.restore(snapshot);
      return Err(Error::Tx(InjectedError));
    }
    let results = match result {
      Ok(results) => results,
      Err(error) => {
        self.tx.restore(snapshot);
        return Err(error);
      }
    };
    if self.complete_after_chunk == Some(index)
      && let Some(first) = results.first()
    {
      // Simulate a worker claiming and finalizing a job in the gap before the
      // next chunk fails.
      let id = first.id.clone();
      let claimed = claim(self.tx, config, &id, "worker", now + 1)
        .await
        .expect("claim enqueued job");
      assert_eq!(claimed.map(|job| job.id), Some(id.clone()));
      let finished = finish_or_fail_core(
        self.tx,
        config,
        &id,
        "worker",
        OutcomeKind::Completed,
        Some(&json!({"ok": true})),
        None,
        now + 2,
      )
      .await
      .expect("finish enqueued job");
      assert!(finished);
    }
    Ok(results)
  }

  async fn rollback_chunk(
    &mut self,
    config: &QueueConfig,
    ids: &[String],
    now: i64,
  ) -> Result<RollbackOutcome, Self::Error> {
    self.rollback_calls += 1;
    if self.fail_rollbacks > 0 {
      self.fail_rollbacks -= 1;
      return Err(Error::Tx(InjectedError));
    }
    let snapshot = self.tx.snapshot();
    let result = rollback_enqueued_core(&FaultyTx { inner: self.tx }, config, ids, now).await;
    if result.is_err() {
      self.tx.restore(snapshot);
    }
    result
  }
}

#[tokio::test]
async fn team_gate_admission_lowering_and_promotion() -> Result<(), Box<dyn std::error::Error>> {
  let config = cfg("q-team");
  let tx = MockTx::new();
  let g = gate(Some(1), 10, None);
  let added = enqueue(
    &tx,
    &config,
    &[
      job("a", Some("team"), None, json!({})),
      job("b", Some("team"), None, json!({})),
    ],
    &g,
    1000,
  )
  .await?;
  assert_eq!(added[0].status, "queued");
  assert_eq!(added[1].status, "backlog");
  assert_eq!(added[1].backlog_limit, Some(1.0));
  assert_eq!(team_active(&tx, "q-team", "team"), 1);
  assert_eq!(team_pending(&tx, "q-team", "team"), 1);
  assert_eq!(ready_count(&tx, "q-team"), 1);

  // Queue cap uses the snapshot pending count.
  let full = enqueue(
    &tx,
    &config,
    &[job("cap", Some("team"), None, json!({}))],
    &gate(Some(1), 1, None),
    1000,
  )
  .await;
  assert!(matches!(full, Err(Error::QueueFull { pending: 1, cap: 1 })));

  // Claim the head; the slot count is unchanged.
  let claimed = claim(&tx, &config, "a", "w1", 1000)
    .await?
    .ok_or("claim a")?;
  assert_eq!(claimed.id, "a");
  assert_eq!(team_active(&tx, "q-team", "team"), 1);
  assert_eq!(
    status(&tx, "q-team", "a").map(|s| s.s),
    Some(Status::Active)
  );

  // Lowering the limit converges: the freed slot is swallowed, not handed off.
  let lowered = enqueue(
    &tx,
    &config,
    &[job("c", Some("team"), None, json!({}))],
    &gate(Some(0), 10, None),
    1500,
  )
  .await?;
  assert_eq!(lowered[0].status, "backlog");
  assert_eq!(team_pending(&tx, "q-team", "team"), 2);
  let ks = Keyspace("q-team");
  let owner = normalize_owner_id("team");
  assert_eq!(counter(&tx, &ks.team_limit(&owner)), 0);
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "a",
      "w1",
      OutcomeKind::Completed,
      Some(&json!({"ok": true})),
      None,
      2000
    )
    .await?
  );
  assert_eq!(team_active(&tx, "q-team", "team"), 0);
  assert_eq!(team_pending(&tx, "q-team", "team"), 2);
  assert_eq!(ready_count(&tx, "q-team"), 0);

  // Raising the limit marks the raise task and admits new work immediately.
  let raised = enqueue(
    &tx,
    &config,
    &[job("d", Some("team"), None, json!({}))],
    &gate(Some(1), 10, None),
    2500,
  )
  .await?;
  assert_eq!(raised[0].status, "queued");
  assert!(tx.get_raw(&ks.task_team_raise(&owner)).is_some());
  assert_eq!(team_active(&tx, "q-team", "team"), 1);

  // Finishing d hands its team slot to the oldest pending job (b, then c).
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "d",
      "unused",
      OutcomeKind::Completed,
      None,
      None,
      3000
    )
    .await
    .is_ok_and(|ok| !ok)
  );
  let claimed_d = claim(&tx, &config, "d", "w2", 3000)
    .await?
    .ok_or("claim d")?;
  assert_eq!(claimed_d.id, "d");
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "d",
      "w2",
      OutcomeKind::Completed,
      None,
      None,
      3100
    )
    .await?
  );
  assert_eq!(
    status(&tx, "q-team", "b").map(|s| s.s),
    Some(Status::Queued)
  );
  assert_eq!(
    status(&tx, "q-team", "c").map(|s| s.s),
    Some(Status::Pending)
  );
  assert_eq!(team_active(&tx, "q-team", "team"), 1);
  assert_eq!(team_pending(&tx, "q-team", "team"), 1);

  assert!(claim(&tx, &config, "b", "w3", 3200).await?.is_some());
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "b",
      "w3",
      OutcomeKind::Completed,
      None,
      None,
      3300
    )
    .await?
  );
  assert_eq!(
    status(&tx, "q-team", "c").map(|s| s.s),
    Some(Status::Queued)
  );

  assert!(claim(&tx, &config, "c", "w4", 3400).await?.is_some());
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "c",
      "w4",
      OutcomeKind::Failed,
      None,
      Some("boom"),
      3500
    )
    .await?
  );
  assert_eq!(team_active(&tx, "q-team", "team"), 0);
  assert_eq!(team_pending(&tx, "q-team", "team"), 0);
  let c_status = status(&tx, "q-team", "c").ok_or("c status")?;
  assert_eq!(c_status.s, Status::Failed);
  assert_eq!(c_status.st, 0);
  let view = read_job_core(&tx, &config, "c").await?.ok_or("c view")?;
  assert_eq!(view.failed_reason.as_deref(), Some("boom"));
  Ok(())
}

#[tokio::test]
async fn key_crawl_gates_group_accounting_and_completion() -> Result<(), Box<dyn std::error::Error>>
{
  let mut config = cfg("q-gates");
  config.has_groups = true;
  config.finished_queue = Some("finished".to_owned());
  let tx = MockTx::new();
  let ks = Keyspace("q-gates");
  let group = create_group_core(
    &tx,
    ks,
    "g",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: Some(1.0),
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  assert_eq!(group.s, GroupStatus::Active);
  let groups = ongoing_by_owner_core(&tx, ks, "team").await?;
  assert_eq!(groups.len(), 1);
  assert_eq!(groups[0].id, "g");

  let g = gate(Some(10), 100, Some(("k1", 1)));
  let data = json!({"mode": "single_urls", "url": "https://example.invalid"});
  let added = enqueue(
    &tx,
    &config,
    &[
      job("g1", Some("team"), Some("g"), data.clone()),
      job("g2", Some("team"), Some("g"), data.clone()),
      job(
        "k2",
        Some("team"),
        None,
        json!({"url": "https://k2.invalid"}),
      ),
      job(
        "k3",
        Some("team"),
        None,
        json!({"url": "https://k3.invalid"}),
      ),
    ],
    &g,
    1000,
  )
  .await?;
  assert_eq!(added[0].status, "queued");
  assert_eq!(added[1].status, "backlog");
  assert_eq!(added[1].backlog_limit, Some(1.0));
  assert_eq!(added[2].status, "backlog");
  assert_eq!(added[2].backlog_limit, Some(1.0));
  assert_eq!(added[3].status, "backlog");
  assert_eq!(status(&tx, "q-gates", "g1").and_then(|s| s.loc), None);
  assert!(matches!(
    status(&tx, "q-gates", "g2").and_then(|s| s.loc),
    Some(Location::Group { .. })
  ));
  assert!(matches!(
    status(&tx, "q-gates", "k2").and_then(|s| s.loc),
    Some(Location::Key { .. })
  ));
  assert_eq!(team_active(&tx, "q-gates", "team"), 1);
  assert_eq!(key_active(&tx, "q-gates", "k1"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "cact"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "rem"), 2);
  assert_eq!(group_counter(&tx, "q-gates", "g", "pending"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "queued"), 1);
  assert_eq!(team_pending(&tx, "q-gates", "team"), 3);
  let g1_meta = meta(&tx, "q-gates", "g1").ok_or("g1 meta")?;
  assert_eq!(g1_meta.f & COUNTABLE, COUNTABLE);
  assert_eq!(g1_meta.f & GROUP_ACCOUNTED, GROUP_ACCOUNTED);
  assert_eq!(g1_meta.f & GATED, GATED);
  let stats = group_numeric_stats_core(&tx, ks, "g").await?;
  assert_eq!((stats.queued, stats.backlog), (1, 1));

  // Claim g1 and finish it: key slot goes to k2, crawl slot releases g2 into
  // the key gate (still holding its crawl slot).
  let claimed = claim(&tx, &config, "g1", "w1", 1000).await?.ok_or("g1")?;
  assert_eq!(claimed.id, "g1");
  assert_eq!(group_counter(&tx, "q-gates", "g", "active"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "queued"), 0);
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "g1",
      "w1",
      OutcomeKind::Completed,
      Some(&json!({"ok": true})),
      None,
      2000
    )
    .await?
  );
  assert_eq!(
    status(&tx, "q-gates", "k2").map(|s| s.s),
    Some(Status::Queued)
  );
  assert!(matches!(
    status(&tx, "q-gates", "g2").and_then(|s| s.loc),
    Some(Location::Key { .. })
  ));
  assert!(matches!(
    status(&tx, "q-gates", "k3").and_then(|s| s.loc),
    Some(Location::Key { .. })
  ));
  assert_eq!(team_active(&tx, "q-gates", "team"), 1);
  assert_eq!(key_active(&tx, "q-gates", "k1"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "cact"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "rem"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "active"), 0);
  assert_eq!(group_counter(&tx, "q-gates", "g", "completed"), 1);
  assert_eq!(group_counter(&tx, "q-gates", "g", "pending"), 1);
  assert_eq!(team_pending(&tx, "q-gates", "team"), 2);
  let done_range = ks.group_done_range("g");
  assert_eq!(tx.range(&done_range.start, &done_range.end).len(), 1);

  // k2 finishes and hands the key+team slot to the lexicographic head of the
  // key queue: g2 ("g2" < "k3"). k3 stays pending.
  assert!(claim(&tx, &config, "k2", "w2", 2000).await?.is_some());
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "k2",
      "w2",
      OutcomeKind::Completed,
      None,
      None,
      2100
    )
    .await?
  );
  assert_eq!(
    status(&tx, "q-gates", "g2").map(|s| s.s),
    Some(Status::Queued)
  );
  assert_eq!(
    status(&tx, "q-gates", "k3").map(|s| s.s),
    Some(Status::Pending)
  );
  assert_eq!(group_counter(&tx, "q-gates", "g", "pending"), 0);
  assert_eq!(group_counter(&tx, "q-gates", "g", "queued"), 1);
  assert_eq!(team_active(&tx, "q-gates", "team"), 1);

  // Finishing the last member completes the group, emits the finished job and
  // hands the freed key+team slots to k3.
  assert!(claim(&tx, &config, "g2", "w4", 2400).await?.is_some());
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "g2",
      "w4",
      OutcomeKind::Completed,
      Some(&json!({"ok": 2})),
      None,
      3000
    )
    .await?
  );
  assert_eq!(
    status(&tx, "q-gates", "k3").map(|s| s.s),
    Some(Status::Queued)
  );
  assert!(claim(&tx, &config, "k3", "w3", 3100).await?.is_some());
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "k3",
      "w3",
      OutcomeKind::Completed,
      None,
      None,
      3200
    )
    .await?
  );
  let group_meta = crate::groups::read_group_core(&tx, ks, "g")
    .await?
    .ok_or("group meta")?;
  assert_eq!(group_meta.s, GroupStatus::Completed);
  assert_eq!(group_meta.x, Some(13_000));
  assert!(tx.get_raw(&ks.group_expiry(13_000, "g")).is_some());
  assert!(
    tx.get_raw(&ks.ongoing_group(&normalize_owner_id("team"), "g"))
      .is_none()
  );
  assert!(tx.get_raw(&ks.task_group_finish("g")).is_none());
  let fjob = tx
    .get_raw(&ks.group_finished_job("g"))
    .ok_or("finished job id")?;
  let fid = String::from_utf8(fjob)?;
  assert!(tx.get_raw(&Keyspace("finished").job_meta(&fid)).is_some());
  assert_eq!(
    tx.get_raw(&Keyspace("finished").job_data(&fid, 0))
      .as_deref(),
    Some(&b"{}"[..])
  );
  assert_eq!(ready_count(&tx, "finished"), 1);
  assert_eq!(team_active(&tx, "q-gates", "team"), 0);
  assert_eq!(key_active(&tx, "q-gates", "k1"), 0);
  assert_eq!(group_counter(&tx, "q-gates", "g", "cact"), 0);
  assert_eq!(group_counter(&tx, "q-gates", "g", "rem"), 0);
  let stats = group_numeric_stats_core(&tx, ks, "g").await?;
  assert_eq!(stats.completed, 2);
  assert_eq!((stats.queued, stats.active, stats.backlog), (0, 0, 0));

  let completed = group_jobs_core(&tx, &config, "g", "completed", None, 0).await?;
  let ids: Vec<&str> = completed.iter().map(|j| j.id.as_str()).collect();
  assert_eq!(ids, vec!["g1", "g2"]);
  let limited = group_jobs_core(&tx, &config, "g", "completed", Some(1), 1).await?;
  assert_eq!(limited.len(), 1);
  assert_eq!(limited[0].id, "g2");
  let any = group_any_job_core(&tx, &config, "g", Some("team"))
    .await?
    .ok_or("group any job")?;
  assert_eq!(
    any.owner_id.as_deref(),
    Some(normalize_owner_id("team").as_str())
  );
  assert!(
    group_any_job_core(&tx, &config, "g", Some("other"))
      .await?
      .is_none()
  );
  assert!(ongoing_by_owner_core(&tx, ks, "team").await?.is_empty());
  Ok(())
}

#[tokio::test]
async fn external_result_and_zdr_retention_paths() -> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-ext");
  config.stores_results_externally = true;
  let tx = MockTx::new();
  let ks = Keyspace("q-ext");
  let g = gate(Some(5), 10, None);
  enqueue(
    &tx,
    &config,
    &[job(
      "ext",
      Some("team"),
      None,
      json!({"url": "https://x.invalid"}),
    )],
    &g,
    1000,
  )
  .await?;
  assert!(claim(&tx, &config, "ext", "w1", 1000).await?.is_some());
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "ext",
      "w1",
      OutcomeKind::Completed,
      Some(&json!({"result": 1})),
      None,
      2000
    )
    .await?
  );
  // External result storage skips the inline return value and sheds input data.
  let rv = ks.job_returnvalue_range("ext");
  assert!(tx.range(&rv.start, &rv.end).is_empty());
  let data = ks.job_data_range("ext");
  assert!(tx.range(&data.start, &data.end).is_empty());
  let view = read_job_core(&tx, &config, "ext")
    .await?
    .ok_or("ext view")?;
  assert_eq!(view.status, "completed");
  assert!(view.returnvalue.is_none());
  assert!(view.data.is_none());

  // ZDR standalone jobs drop payload and suppress inline results even when
  // results are normally stored inline.
  let inline = cfg("q-inline");
  enqueue(
    &tx,
    &inline,
    &[job(
      "zdr",
      Some("team"),
      None,
      json!({"ctx": {"zeroDataRetention": true}, "url": "https://z.invalid"}),
    )],
    &g,
    3000,
  )
  .await?;
  let zmeta = meta(&tx, "q-inline", "zdr").ok_or("zdr meta")?;
  assert_ne!(zmeta.f & firecrawl_queue::nuq_wire::ZDR, 0);
  assert!(claim(&tx, &inline, "zdr", "w2", 3000).await?.is_some());
  assert!(
    finish_or_fail_core(
      &tx,
      &inline,
      "zdr",
      "w2",
      OutcomeKind::Completed,
      Some(&json!({"secret": true})),
      None,
      4000
    )
    .await?
  );
  let zks = Keyspace("q-inline");
  let zrv = zks.job_returnvalue_range("zdr");
  assert!(tx.range(&zrv.start, &zrv.end).is_empty());
  let zdata = zks.job_data_range("zdr");
  assert!(tx.range(&zdata.start, &zdata.end).is_empty());
  let expiry = zks.job_expiry_scan_range(0, 4000 + 3_600_001);
  assert_eq!(tx.range(&expiry.start, &expiry.end).len(), 1);
  Ok(())
}

#[tokio::test]
async fn sweeper_leases_stalls_delayed_and_backlog() -> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-sweep");
  config.lease_ms = 100;
  let tx = MockTx::new();
  let ks = Keyspace("q-sweep");
  let g = gate(Some(1), 10, None);
  enqueue(
    &tx,
    &config,
    &[job(
      "a",
      Some("team"),
      None,
      json!({"url": "https://a.invalid"}),
    )],
    &g,
    1000,
  )
  .await?;
  assert!(claim(&tx, &config, "a", "w1", 1000).await?.is_some());
  let exp1 = 1100;
  let lease_key = ks.lease(0, exp1, "a");
  assert!(tx.get_raw(&lease_key).is_some());
  // Renewal after the sweep snapshot is respected (status expiry > now).
  assert_eq!(
    process_expired_lease_core(&tx, &config, "a", &lease_key, Some("w1"), 1050).await?,
    crate::sweeper::LeaseAction::Skipped
  );
  assert!(tx.get_raw(&lease_key).is_none());
  assert_eq!(
    status(&tx, "q-sweep", "a").map(|s| s.s),
    Some(Status::Active)
  );

  // Rebuild the expired lease and requeue it: the job keeps its team slot.
  tx.put_raw(lease_key.clone(), br#"{"l":"w1"}"#.to_vec());
  let mut st = status(&tx, "q-sweep", "a").ok_or("status")?;
  st.e = Some(exp1);
  tx.put_raw(ks.job_status("a"), serde_json::to_vec(&st)?);
  assert_eq!(
    process_expired_lease_core(&tx, &config, "a", &lease_key, Some("w1"), 1200).await?,
    crate::sweeper::LeaseAction::Requeued
  );
  let requeued = status(&tx, "q-sweep", "a").ok_or("status")?;
  assert_eq!((requeued.s, requeued.st), (Status::Queued, 1));
  assert_eq!(team_active(&tx, "q-sweep", "team"), 1);
  assert_eq!(ready_count(&tx, "q-sweep"), 1);

  // At MAX_STALLS the job fails, releases its slot and schedules expiry GC.
  assert!(claim(&tx, &config, "a", "w2", 1300).await?.is_some());
  let mut st = status(&tx, "q-sweep", "a").ok_or("status")?;
  st.st = MAX_STALLS;
  tx.put_raw(ks.job_status("a"), serde_json::to_vec(&st)?);
  let lease_key2 = ks.lease(0, 1400, "a");
  assert!(tx.get_raw(&lease_key2).is_some());
  assert_eq!(
    process_expired_lease_core(&tx, &config, "a", &lease_key2, Some("w2"), 1500).await?,
    crate::sweeper::LeaseAction::Failed
  );
  let failed = status(&tx, "q-sweep", "a").ok_or("status")?;
  assert_eq!(failed.s, Status::Failed);
  assert_eq!(failed.fa, Some(1500));
  assert_eq!(
    tx.get_raw(&ks.job_failed_reason("a")).as_deref(),
    Some(&b"Job stalled too many times"[..])
  );
  assert_eq!(team_active(&tx, "q-sweep", "team"), 0);
  let expiry = ks.job_expiry_scan_range(0, 1500 + 21_600_001);
  assert_eq!(tx.range(&expiry.start, &expiry.end).len(), 1);
  let keys: Vec<Vec<u8>> = tx
    .range(&expiry.start, &expiry.end)
    .into_iter()
    .map(|(k, _)| k)
    .collect();
  assert_eq!(process_job_expiry_batch_core(&tx, &config, &keys).await?, 1);
  assert!(read_job_core(&tx, &config, "a").await?.is_none());

  // Crawl delay parks the promoted job in the delay index; the sweeper wakes it.
  let mut gconfig = cfg("q-delay");
  gconfig.has_groups = true;
  let gtx = MockTx::new();
  let gks = Keyspace("q-delay");
  create_group_core(
    &gtx,
    gks,
    "dg",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: Some(1.0),
      delay_seconds: Some(1.0),
    },
    2000,
  )
  .await?;
  let ggate = gate(Some(10), 100, None);
  let data = json!({"mode": "single_urls"});
  enqueue(
    &gtx,
    &gconfig,
    &[
      job("d1", Some("team"), Some("dg"), data.clone()),
      job("d2", Some("team"), Some("dg"), data.clone()),
    ],
    &ggate,
    2000,
  )
  .await?;
  assert!(claim(&gtx, &gconfig, "d1", "w1", 2000).await?.is_some());
  assert!(
    finish_or_fail_core(
      &gtx,
      &gconfig,
      "d1",
      "w1",
      OutcomeKind::Completed,
      None,
      None,
      2000
    )
    .await?
  );
  let delayed_status = status(&gtx, "q-delay", "d2").ok_or("d2 status")?;
  assert_eq!(delayed_status.s, Status::Pending);
  assert_eq!(delayed_status.loc, Some(Location::Delay { at: 3000 }));
  assert_eq!(team_active(&gtx, "q-delay", "team"), 0);
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "cact"), 1);
  let dkey = gks.delayed(0, 3000, "d2");
  let dvalue = gtx.get_raw(&dkey).ok_or("delayed value")?;
  assert_eq!(
    process_delayed_core(&gtx, &gconfig, &dkey, Some(&dvalue), 3000).await?,
    true
  );
  assert!(gtx.get_raw(&dkey).is_none());
  assert_eq!(
    status(&gtx, "q-delay", "d2").map(|s| s.s),
    Some(Status::Queued)
  );
  assert_eq!(team_active(&gtx, "q-delay", "team"), 1);
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "pending"), 0);
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "queued"), 1);

  // Backlog timeout silently drops a pending job and updates group counters.
  let bjob = NewJob {
    id: "bt".to_owned(),
    data: json!({"mode": "single_urls"}),
    options: JobOptions {
      owner_id: Some("team".to_owned()),
      group_id: Some("dg".to_owned()),
      times_out_at_ms: Some(2500),
      ..JobOptions::default()
    },
  };
  let added = enqueue(&gtx, &gconfig, &[bjob], &ggate, 2100).await?;
  assert_eq!(added[0].status, "backlog");
  let bt_status = status(&gtx, "q-delay", "bt").ok_or("bt status")?;
  assert!(matches!(bt_status.loc, Some(Location::Group { .. })));
  let timeout_key = gks.backlog_timeout(0, 2500, "bt");
  assert!(gtx.get_raw(&timeout_key).is_some());
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "rem"), 2);
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "pending"), 1);
  assert!(process_backlog_timeout_core(&gtx, &gconfig, "bt", &timeout_key, 2600).await?);
  assert!(gtx.get_raw(&timeout_key).is_none());
  assert!(read_job_core(&gtx, &gconfig, "bt").await?.is_none());
  assert!(gtx.get_raw(&gks.job_meta("bt")).is_none());
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "rem"), 1);
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "pending"), 0);
  assert!(gtx.get_raw(&gks.group_pending_count("dg")).is_some());
  assert_eq!(group_counter(&gtx, "q-delay", "dg", "qn"), 0);
  Ok(())
}

#[tokio::test]
async fn group_cancel_cleanup_remove_and_finish_backstop() -> Result<(), Box<dyn std::error::Error>>
{
  let mut config = cfg("q-cancel");
  config.has_groups = true;
  let tx = MockTx::new();
  let ks = Keyspace("q-cancel");
  create_group_core(
    &tx,
    ks,
    "cg",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: Some(1.0),
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  let g = gate(Some(1), 100, None);
  let data = json!({"mode": "single_urls"});
  enqueue(
    &tx,
    &config,
    &[
      job("c1", Some("team"), Some("cg"), data.clone()),
      job("c2", Some("team"), Some("cg"), data.clone()),
      job("c3", Some("team"), Some("cg"), data.clone()),
    ],
    &g,
    1000,
  )
  .await?;
  assert!(cancel_group_core(&tx, ks, "cg").await?);
  assert!(tx.get_raw(&ks.task_group_cancel("cg")).is_some());
  assert!(ongoing_by_owner_core(&tx, ks, "team").await?.is_empty());
  let round = process_group_cancel_round_core(&tx, &config, "cg", None, 2000).await?;
  assert!(round.exhausted);
  assert!(read_job_core(&tx, &config, "c2").await?.is_none());
  assert!(read_job_core(&tx, &config, "c3").await?.is_none());
  assert!(read_job_core(&tx, &config, "c1").await?.is_some());
  assert_eq!(group_counter(&tx, "q-cancel", "cg", "rem"), 1);
  assert_eq!(group_counter(&tx, "q-cancel", "cg", "pending"), 0);
  assert_eq!(group_counter(&tx, "q-cancel", "cg", "queued"), 1);
  assert_eq!(team_pending(&tx, "q-cancel", "team"), 0);
  finish_group_cancel_task_core(&tx, ks, "cg")?;
  assert!(tx.get_raw(&ks.task_group_cancel("cg")).is_none());
  assert!(tx.get_raw(&ks.task_group_finish("cg")).is_some());

  // Removing the queued member releases its slots and group accounting.
  assert!(remove_job_core(&tx, &config, "c1", 2500).await?);
  assert!(read_job_core(&tx, &config, "c1").await?.is_none());
  assert_eq!(team_active(&tx, "q-cancel", "team"), 0);
  assert_eq!(group_counter(&tx, "q-cancel", "cg", "cact"), 0);
  assert_eq!(group_counter(&tx, "q-cancel", "cg", "rem"), 0);
  assert_eq!(group_counter(&tx, "q-cancel", "cg", "queued"), 0);
  let expired = ks.job_expiry_scan_range(0, 2500 + 3_600_001);
  assert_eq!(tx.range(&expired.start, &expired.end).len(), 1);

  // The finish backstop completes a drained group when a task remains.
  let mut g2 = cfg("q-finish");
  g2.has_groups = true;
  g2.finished_queue = Some("finished2".to_owned());
  let ftx = MockTx::new();
  let fks = Keyspace("q-finish");
  create_group_core(
    &ftx,
    fks,
    "fg",
    "team",
    GroupOptions {
      ttl_ms: Some(5000),
      max_concurrency: None,
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  enqueue(
    &ftx,
    &g2,
    &[job(
      "f1",
      Some("team"),
      Some("fg"),
      json!({"mode": "single_urls"}),
    )],
    &gate(Some(5), 10, None),
    1000,
  )
  .await?;
  // Simulate a drained group whose inline completion was skipped.
  let rem = fks.group_remaining("fg");
  ftx.put_raw(rem, 0i64.to_le_bytes().to_vec());
  ftx.put_raw(fks.task_group_finish("fg"), Vec::new());
  assert!(process_group_finish_task_core(&ftx, &g2, "fg", 3000).await?);
  let meta = crate::groups::read_group_core(&ftx, fks, "fg")
    .await?
    .ok_or("fg meta")?;
  assert_eq!(meta.s, GroupStatus::Completed);
  assert!(ftx.get_raw(&fks.task_group_finish("fg")).is_none());
  assert_eq!(ready_count(&ftx, "finished2"), 1);

  // A limit raise task promotes pending team jobs up to the new limit.
  let mut r = cfg("q-raise");
  r.team_pending_shards = NonZeroU32::MIN;
  let rtx = MockTx::new();
  let rks = Keyspace("q-raise");
  enqueue(
    &rtx,
    &r,
    &[
      job("r1", Some("team"), None, json!({})),
      job("r2", Some("team"), None, json!({})),
      job("r3", Some("team"), None, json!({})),
    ],
    &gate(Some(1), 10, None),
    1000,
  )
  .await?;
  rtx.put_raw(rks.task_team_raise(&normalize_owner_id("team")), Vec::new());
  // Simulate limit being raised in storage without enqueueing through the gate.
  rtx.put_raw(
    rks.team_limit(&normalize_owner_id("team")),
    2i64.to_le_bytes().to_vec(),
  );
  // First pass promotes one job up to the new limit and reports not-done
  // because the pre-promotion snapshot still shows spare capacity.
  assert!(!process_team_raise_task_core(&rtx, &r, &normalize_owner_id("team"), 2000).await?);
  assert_eq!(team_active(&rtx, "q-raise", "team"), 2);
  assert_eq!(team_pending(&rtx, "q-raise", "team"), 1);
  assert_eq!(ready_count(&rtx, "q-raise"), 2);
  // Second pass sees active == limit and drains the task.
  assert!(process_team_raise_task_core(&rtx, &r, &normalize_owner_id("team"), 2001).await?);
  assert_eq!(team_active(&rtx, "q-raise", "team"), 2);
  assert_eq!(team_pending(&rtx, "q-raise", "team"), 1);
  Ok(())
}

#[tokio::test]
async fn batch_splitting_and_corrupt_pending_entries() -> Result<(), Box<dyn std::error::Error>> {
  let config = cfg("q-batch");
  let tx = MockTx::new();
  let ks = Keyspace("q-batch");
  let big = json!({"blob": "x".repeat(800_000)});
  let jobs = vec![
    job("big1", Some("team"), None, big.clone()),
    job("big2", Some("team"), None, big),
  ];
  let (owner, prepared) = prepare_jobs(&config, &jobs, None, 1000).map_err(|e| e.to_string())?;
  assert_eq!(owner.as_deref(), Some(normalize_owner_id("team").as_str()));
  assert!(prepared[0].data_chunks.len() > 1);
  let batches = split_batches(prepared).map_err(|e| e.to_string())?;
  assert_eq!(batches.len(), 2);
  assert_eq!(batches[0].len(), 1);
  assert_eq!(batches[1].len(), 1);

  // Mixed owners are rejected.
  let mixed = vec![
    job("m1", Some("team-a"), None, json!({})),
    job("m2", Some("team-b"), None, json!({})),
  ];
  assert!(matches!(
    prepare_jobs(&config, &mixed, None, 1000),
    Err(Error::MixedOwners)
  ));

  // One transaction with multiple ready inserts uses distinct versionstamp
  // suffixes and counts both entries.
  let small = vec![
    job("s1", Some("team"), None, json!({"n": 1})),
    job("s2", Some("team"), None, json!({"n": 2})),
  ];
  let (owner, prepared) = prepare_jobs(&config, &small, None, 1000).map_err(|e| e.to_string())?;
  let added = add_jobs_batch_core(
    &tx,
    &config,
    &prepared,
    owner.as_deref(),
    &Gate::unlimited(),
    1000,
  )
  .await?;
  assert_eq!(added.len(), 2);
  assert_eq!(ready_count(&tx, "q-batch"), 2);
  let range = ks.ready_shard_range(0);
  assert_eq!(tx.range(&range.start, &range.end).len(), 2);

  // A corrupt team-pending entry is failed with the upstream reason and the
  // pending counters are cleaned up.
  let cconfig = cfg("q-corrupt");
  let ctx = OpsCtx {
    ks: Keyspace("q-corrupt"),
    ready_shards: NonZeroU32::MIN,
    buckets: NonZeroU32::MIN,
    team_pending_shards: NonZeroU32::MIN,
  };
  enqueue(
    &tx,
    &cconfig,
    &[
      job("p1", Some("team"), None, json!({})),
      job("p2", Some("team"), None, json!({})),
    ],
    &gate(Some(1), 10, None),
    1000,
  )
  .await?;
  let cks = Keyspace("q-corrupt");
  let owner = normalize_owner_id("team");
  let shard = i64::from(firecrawl_queue::nuq_wire::team_pending_shard(
    "p2",
    NonZeroU32::MIN,
  ));
  let pending_key = cks.team_pending_key(&owner, shard, 0, 1000, "p2");
  assert!(tx.get_raw(&pending_key).is_some());
  tx.put_raw(pending_key.clone(), b"not-json".to_vec());
  let mut txc = TxContext::new();
  let popped = pop_team_pending(&tx, ctx, &owner, &mut txc).await?;
  assert!(popped.is_none());
  let st = status(&tx, "q-corrupt", "p2").ok_or("p2 status")?;
  assert_eq!(st.s, Status::Failed);
  assert!(st.fa.is_some());
  assert_eq!(
    tx.get_raw(&cks.job_failed_reason("p2")).as_deref(),
    Some(&b"Corrupt pending queue entry"[..])
  );
  assert_eq!(team_pending(&tx, "q-corrupt", "team"), 0);
  assert!(tx.get_raw(&pending_key).is_none());
  Ok(())
}

#[tokio::test]
async fn key_raise_task_and_sweeper_lock() -> Result<(), Box<dyn std::error::Error>> {
  let config = cfg("q-kraise");
  let tx = MockTx::new();
  let ks = Keyspace("q-kraise");
  let g = gate(Some(5), 100, Some(("key-R", 1)));
  enqueue(
    &tx,
    &config,
    &[job("a", Some("team"), None, json!({}))],
    &g,
    1000,
  )
  .await?;
  assert_eq!(key_active(&tx, "q-kraise", "key-R"), 1);
  let added = enqueue(
    &tx,
    &config,
    &[job("b", Some("team"), None, json!({}))],
    &g,
    1001,
  )
  .await?;
  assert_eq!(added[0].status, "backlog");
  assert_eq!(
    status(&tx, "q-kraise", "b").and_then(|s| s.loc),
    Some(Location::Key { p: 0, c: 1001 })
  );
  assert!(claim(&tx, &config, "a", "wa", 1002).await?.is_some());
  // Lower the key limit to zero; the freed slot is swallowed on finish.
  enqueue(
    &tx,
    &config,
    &[job("lower", Some("team"), None, json!({}))],
    &gate(Some(5), 100, Some(("key-R", 0))),
    1003,
  )
  .await?;
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "a",
      "wa",
      OutcomeKind::Completed,
      None,
      None,
      2000
    )
    .await?
  );
  assert_eq!(key_active(&tx, "q-kraise", "key-R"), 0);
  assert_eq!(
    status(&tx, "q-kraise", "b").map(|s| s.s),
    Some(Status::Pending)
  );
  // Raise the limit again; a bypass-gated job marks the raise task without
  // taking the key slot, so the sweeper can promote the pending head.
  let raised = enqueue(
    &tx,
    &config,
    &[NewJob {
      id: "bypass".to_owned(),
      data: json!({}),
      options: JobOptions {
        owner_id: Some("team".to_owned()),
        bypass_gate: Some(true),
        ..JobOptions::default()
      },
    }],
    &gate(Some(5), 100, Some(("key-R", 1))),
    2001,
  )
  .await?;
  assert_eq!(raised[0].status, "queued");
  assert_eq!(key_active(&tx, "q-kraise", "key-R"), 0);
  assert!(tx.get_raw(&ks.task_key_raise("key-R")).is_some());
  assert!(!process_key_raise_task_core(&tx, &config, "key-R", 2002).await?);
  assert_eq!(
    status(&tx, "q-kraise", "b").map(|s| s.s),
    Some(Status::Queued)
  );
  assert_eq!(key_active(&tx, "q-kraise", "key-R"), 1);
  assert_eq!(team_active(&tx, "q-kraise", "team"), 1);
  assert!(process_key_raise_task_core(&tx, &config, "key-R", 2003).await?);

  // Sweeper lock: exclusive until TTL expiry, renewable by the same owner.
  let lks = Keyspace("lock-q");
  assert!(try_acquire_lock_core(&tx, lks, "sweeper-a", 10_000).await?);
  assert!(!try_acquire_lock_core(&tx, lks, "sweeper-b", 10_001).await?);
  assert!(try_acquire_lock_core(&tx, lks, "sweeper-a", 10_002).await?);
  assert!(try_acquire_lock_core(&tx, lks, "sweeper-b", 10_002 + SWEEP_LOCK_TTL_MS + 1).await?);
  Ok(())
}

#[tokio::test]
async fn promotion_helpers_direct() -> Result<(), Box<dyn std::error::Error>> {
  let tx = MockTx::new();
  let ks = Keyspace("q-ops");
  let ctx = OpsCtx {
    ks,
    ready_shards: NonZeroU32::MIN,
    buckets: NonZeroU32::MIN,
    team_pending_shards: NonZeroU32::MIN,
  };
  // A gated job with no limit stored is admitted when a slot is released.
  let entry = Entry {
    i: "j".to_owned(),
    o: normalize_owner_id("team"),
    g: None,
    k: None,
    p: 0,
    f: GATED,
    c: 1000,
    to: None,
  };
  let mut txc = TxContext::new();
  let mut meta = JobMeta {
    c: 1000,
    p: 0,
    o: entry.o.clone(),
    g: None,
    k: None,
    f: GATED,
    to: None,
    dc: 1,
  };
  tx.put_raw(ks.job_meta("j"), serde_json::to_vec(&meta)?);
  tx.put_raw(ks.job_data("j", 0), b"{}".to_vec());
  tx.put_raw(ks.job_status("j"), br#"{"s":"queued","st":0}"#.to_vec());
  // Put the job into team pending with one active slot held by another job.
  let loc = crate::ops::append_team_pending(
    &tx,
    ctx,
    &Entry {
      i: "j".to_owned(),
      o: entry.o.clone(),
      g: None,
      k: None,
      p: 0,
      f: GATED,
      c: 1000,
      to: None,
    },
  )?;
  crate::ops::set_status_pending(&tx, ks, "j", loc)?;
  crate::ops::bump_team_active(&tx, ks, &entry.o, 1)?;
  assert_eq!(counter(&tx, &ks.team_active(&entry.o)), 1);
  release_slots_and_promote(
    &tx,
    ctx,
    &entry,
    Held {
      team: true,
      key: false,
      crawl: false,
    },
    2000,
    &mut txc,
  )
  .await?;
  assert_eq!(status(&tx, "q-ops", "j").map(|s| s.s), Some(Status::Queued));
  assert_eq!(counter(&tx, &ks.team_active(&entry.o)), 1);
  assert_eq!(counter(&tx, &ks.team_pending_count(&entry.o)), 0);
  assert_eq!(ready_count(&tx, "q-ops"), 1);

  // Setting a queued status resets stall counters.
  set_status_queued(&tx, ks, "j", 0)?;
  meta.dc = 1;
  tx.put_raw(ks.job_meta("j"), serde_json::to_vec(&meta)?);
  // Terminal accounting with a non-countable group decrements remaining.
  create_group_core(&tx, ks, "ng", "team", GroupOptions::default(), 1000).await?;
  tx.put_raw(ks.group_remaining("ng"), 1i64.to_le_bytes().to_vec());
  tx.put_raw(ks.group_crawl_active("ng"), 1i64.to_le_bytes().to_vec());
  terminal_accounting(
    &tx,
    ctx,
    Some("finished3"),
    "ng",
    "j",
    "active",
    "failed",
    false,
    3000,
    &mut txc,
  )
  .await?;
  let gmeta: GroupMeta = crate::groups::read_group_core(&tx, ks, "ng")
    .await?
    .ok_or("ng meta")?;
  assert_eq!(gmeta.s, GroupStatus::Completed);
  assert_eq!(counter(&tx, &ks.group_remaining("ng")), 0);
  assert_eq!(ready_count(&tx, "finished3"), 1);
  let mut txc2 = TxContext::new();
  assert!(!try_complete_group(&tx, ctx, None, "ng", 4000, &mut txc2).await?);
  Ok(())
}

#[tokio::test]
async fn duplicate_job_ids_reject_the_batch_before_mutation()
-> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-dup");
  config.has_groups = true;
  config.finished_queue = Some("finished-dup".to_owned());
  let tx = MockTx::new();
  let ks = Keyspace("q-dup");
  create_group_core(&tx, ks, "dg", "team", GroupOptions::default(), 1000).await?;
  let data = json!({"mode": "single_urls", "url": "https://example.invalid"});
  let added = enqueue(
    &tx,
    &config,
    &[job("dup-1", Some("team"), Some("dg"), data.clone())],
    &Gate::unlimited(),
    1000,
  )
  .await?;
  assert_eq!(added.len(), 1);
  assert_eq!(group_counter(&tx, "q-dup", "dg", "rem"), 1);
  assert_eq!(group_counter(&tx, "q-dup", "dg", "queued"), 1);
  assert_eq!(ready_count(&tx, "q-dup"), 1);
  let original_status = tx
    .get_raw(&ks.job_status("dup-1"))
    .ok_or("original status")?;
  let original_meta = tx.get_raw(&ks.job_meta("dup-1")).ok_or("original meta")?;

  // Existing id plus a fresh id: the whole batch is rejected and the fresh
  // id is never written (no partial enqueue on the non-transactional double).
  let duplicate = enqueue(
    &tx,
    &config,
    &[
      job("fresh", Some("team"), Some("dg"), data.clone()),
      job(
        "dup-1",
        Some("team"),
        Some("dg"),
        json!({"mode": "single_urls", "url": "https://overwrite.invalid"}),
      ),
    ],
    &Gate::unlimited(),
    2000,
  )
  .await;
  assert!(matches!(duplicate, Err(Error::DuplicateJob(id)) if id == "dup-1"));
  assert!(tx.get_raw(&ks.job_meta("fresh")).is_none());
  assert!(tx.get_raw(&ks.job_status("fresh")).is_none());
  assert_eq!(tx.get_raw(&ks.job_status("dup-1")), Some(original_status));
  assert_eq!(tx.get_raw(&ks.job_meta("dup-1")), Some(original_meta));
  assert_eq!(group_counter(&tx, "q-dup", "dg", "rem"), 1);
  assert_eq!(group_counter(&tx, "q-dup", "dg", "queued"), 1);
  assert_eq!(ready_count(&tx, "q-dup"), 1);

  // Duplicate ids inside one batch are rejected before any write too.
  let intra = enqueue(
    &tx,
    &config,
    &[
      job("same", Some("team"), Some("dg"), data.clone()),
      job("same", Some("team"), Some("dg"), data),
    ],
    &Gate::unlimited(),
    3000,
  )
  .await;
  assert!(matches!(intra, Err(Error::DuplicateJob(id)) if id == "same"));
  assert!(tx.get_raw(&ks.job_meta("same")).is_none());
  assert!(tx.get_raw(&ks.job_status("same")).is_none());
  assert_eq!(group_counter(&tx, "q-dup", "dg", "rem"), 1);
  assert_eq!(ready_count(&tx, "q-dup"), 1);
  Ok(())
}

#[tokio::test]
async fn unlimited_gate_keeps_group_accounting_and_completion()
-> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-unlimited");
  config.has_groups = true;
  config.finished_queue = Some("finished-unlimited".to_owned());
  let tx = MockTx::new();
  let ks = Keyspace("q-unlimited");
  create_group_core(
    &tx,
    ks,
    "ug",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: Some(1.0),
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  let data = json!({"mode": "single_urls"});
  let added = enqueue(
    &tx,
    &config,
    &[
      job("u1", Some("team"), Some("ug"), data.clone()),
      job("u2", Some("team"), Some("ug"), data.clone()),
    ],
    &Gate::unlimited(),
    1000,
  )
  .await?;
  assert_eq!(
    added
      .iter()
      .map(|job| job.status.as_str())
      .collect::<Vec<_>>(),
    vec!["queued", "queued"]
  );
  // Unlimited admission bypasses team/key/crawl gates but still counts the
  // jobs against the group and marks them countable.
  let u1_meta = meta(&tx, "q-unlimited", "u1").ok_or("u1 meta")?;
  assert_eq!(u1_meta.f & GATED, 0);
  assert_eq!(u1_meta.f & CRAWL_GATED, 0);
  assert_eq!(u1_meta.f & KEY_GATED, 0);
  assert_eq!(u1_meta.f & GROUP_ACCOUNTED, GROUP_ACCOUNTED);
  assert_eq!(u1_meta.f & COUNTABLE, COUNTABLE);
  assert_eq!(group_counter(&tx, "q-unlimited", "ug", "rem"), 2);
  assert_eq!(group_counter(&tx, "q-unlimited", "ug", "queued"), 2);
  assert_eq!(group_counter(&tx, "q-unlimited", "ug", "cact"), 0);

  let claimed = claim(&tx, &config, "u1", "w1", 1000).await?.ok_or("u1")?;
  assert_eq!(claimed.id, "u1");
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "u1",
      "w1",
      OutcomeKind::Completed,
      Some(&json!({"ok": true})),
      None,
      2000
    )
    .await?
  );
  let claimed = claim(&tx, &config, "u2", "w2", 2000).await?.ok_or("u2")?;
  assert_eq!(claimed.id, "u2");
  assert!(
    finish_or_fail_core(
      &tx,
      &config,
      "u2",
      "w2",
      OutcomeKind::Failed,
      None,
      Some("boom"),
      3000
    )
    .await?
  );
  let group_meta = crate::groups::read_group_core(&tx, ks, "ug")
    .await?
    .ok_or("ug meta")?;
  assert_eq!(group_meta.s, GroupStatus::Completed);
  assert_eq!(group_counter(&tx, "q-unlimited", "ug", "rem"), 0);
  assert_eq!(group_counter(&tx, "q-unlimited", "ug", "completed"), 1);
  assert_eq!(group_counter(&tx, "q-unlimited", "ug", "failed"), 1);
  assert_eq!(team_active(&tx, "q-unlimited", "team"), 0);
  assert_eq!(ready_count(&tx, "finished-unlimited"), 1);
  Ok(())
}

#[tokio::test]
async fn unlimited_gate_bypasses_caps_and_timeouts_while_counting_groups()
-> Result<(), Box<dyn std::error::Error>> {
  let unlimited = Gate::unlimited();
  assert_eq!(unlimited.team_limit, None);
  assert_eq!(unlimited.queue_cap, i64::MAX);
  assert!(unlimited.key.is_none());

  let mut config = cfg("q-unlimited-caps");
  config.has_groups = true;
  let tx = MockTx::new();
  let ks = Keyspace("q-unlimited-caps");
  create_group_core(
    &tx,
    ks,
    "ug",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: Some(1.0),
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  let data = json!({"mode": "single_urls"});
  let mut jobs = vec![
    job("u1", Some("team"), Some("ug"), data.clone()),
    job("u2", Some("team"), Some("ug"), data.clone()),
  ];
  for job in &mut jobs {
    job.options.times_out_at_ms = Some(1500);
    job.options.bypass_gate = Some(false);
  }
  let added = enqueue(&tx, &config, &jobs, &unlimited, 1000).await?;
  assert_eq!(
    added
      .iter()
      .map(|job| job.status.as_str())
      .collect::<Vec<_>>(),
    vec!["queued", "queued"]
  );
  // Self-host unlimited admission ignores the group's concurrency limit and
  // the per-job backlog timeout, and never writes team/key/crawl gate state.
  for id in ["u1", "u2"] {
    let meta = meta(&tx, "q-unlimited-caps", id).ok_or("job meta")?;
    assert_eq!(meta.f & GATED, 0);
    assert_eq!(meta.f & CRAWL_GATED, 0);
    assert_eq!(meta.f & KEY_GATED, 0);
    assert_eq!(meta.to, None);
    assert_eq!(meta.f & GROUP_ACCOUNTED, GROUP_ACCOUNTED);
    assert_eq!(meta.f & COUNTABLE, COUNTABLE);
  }
  let owner = normalize_owner_id("team");
  assert!(tx.get_raw(&ks.team_limit(&owner)).is_none());
  assert!(tx.get_raw(&ks.team_active(&owner)).is_none());
  assert!(tx.get_raw(&ks.team_pending_count(&owner)).is_none());
  assert_eq!(group_counter(&tx, "q-unlimited-caps", "ug", "rem"), 2);
  assert_eq!(group_counter(&tx, "q-unlimited-caps", "ug", "queued"), 2);
  assert_eq!(group_counter(&tx, "q-unlimited-caps", "ug", "pending"), 0);
  assert_eq!(group_counter(&tx, "q-unlimited-caps", "ug", "cact"), 0);
  let bto = ks.backlog_timeout_scan_range(0, 10_000);
  assert!(tx.range(&bto.start, &bto.end).is_empty());
  // Even a `Gate` with `team_limit: None` and restrictive fields bypasses all
  // gates because `team_limit == None` is the self-host unlimited signal.
  let bypass = Gate {
    team_limit: None,
    queue_cap: 0,
    key: Some(KeyGate {
      id: "ignored".to_owned(),
      limit: 0,
    }),
  };
  let added = enqueue(
    &tx,
    &config,
    &[job("u3", Some("team"), Some("ug"), data)],
    &bypass,
    2000,
  )
  .await?;
  assert_eq!(added[0].status, "queued");
  assert_eq!(group_counter(&tx, "q-unlimited-caps", "ug", "rem"), 3);
  assert_eq!(group_counter(&tx, "q-unlimited-caps", "ug", "queued"), 3);
  Ok(())
}

#[tokio::test]
async fn atomic_multi_chunk_preflight_rejects_duplicates_and_queue_cap_before_writes()
-> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-atomic-pre");
  config.has_groups = true;
  let tx = MockTx::new();
  let ks = Keyspace("q-atomic-pre");
  let big = json!({"blob": "x".repeat(800_000)});

  // Duplicate id split across two chunks is rejected by preflight before any
  // chunk transaction runs.
  let jobs = vec![
    job("dup", Some("team"), None, big.clone()),
    job("dup", Some("team"), None, big.clone()),
  ];
  let mut runner = MockAtomicRunner::new(&tx);
  let error = add_jobs_atomic_core(&mut runner, &config, &jobs, &Gate::unlimited(), 1000)
    .await
    .unwrap_err();
  assert!(matches!(
    error,
    AtomicEnqueueError::Enqueue(Error::DuplicateJob(id)) if id == "dup"
  ));
  assert_eq!(runner.preflight_calls, 1);
  assert_eq!(runner.enqueue_calls, 0);
  assert!(tx.is_empty());

  // An id already stored in the queue, appearing in a later chunk, is also
  // rejected before the first chunk writes.
  let existing = job("existing", Some("team"), None, json!({}));
  let added = enqueue(
    &tx,
    &config,
    std::slice::from_ref(&existing),
    &Gate::unlimited(),
    1000,
  )
  .await?;
  assert_eq!(added.len(), 1);
  let before = tx.entries();
  let jobs = vec![job("fresh-big", Some("team"), None, big.clone()), existing];
  let mut runner = MockAtomicRunner::new(&tx);
  let error = add_jobs_atomic_core(&mut runner, &config, &jobs, &Gate::unlimited(), 2000)
    .await
    .unwrap_err();
  assert!(matches!(
    error,
    AtomicEnqueueError::Enqueue(Error::DuplicateJob(id)) if id == "existing"
  ));
  assert_eq!(runner.preflight_calls, 1);
  assert_eq!(runner.enqueue_calls, 0);
  assert_eq!(tx.entries(), before);
  assert!(tx.get_raw(&ks.job_meta("fresh-big")).is_none());

  // The team queue cap is checked against the whole multi-chunk batch before
  // any write, so the cap rejection leaves no jobs or limit configuration.
  let cap_config = cfg("q-atomic-cap");
  let cap_tx = MockTx::new();
  let cap_jobs = vec![
    job("cap1", Some("team"), None, big.clone()),
    job("cap2", Some("team"), None, big),
  ];
  let mut runner = MockAtomicRunner::new(&cap_tx);
  let error = add_jobs_atomic_core(
    &mut runner,
    &cap_config,
    &cap_jobs,
    &gate(Some(5), 1, None),
    1000,
  )
  .await
  .unwrap_err();
  assert!(matches!(
    error,
    AtomicEnqueueError::Enqueue(Error::QueueFull { pending: 0, cap: 1 })
  ));
  assert_eq!(runner.preflight_calls, 1);
  assert_eq!(runner.enqueue_calls, 0);
  assert!(cap_tx.is_empty());
  Ok(())
}

#[tokio::test]
async fn atomic_multi_chunk_failure_rolls_back_queued_group_jobs_with_retry()
-> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-atomic-rb");
  config.has_groups = true;
  config.finished_queue = Some("finished-rb".to_owned());
  let tx = MockTx::new();
  let ks = Keyspace("q-atomic-rb");
  create_group_core(
    &tx,
    ks,
    "rg",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: Some(1.0),
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  let jobs: Vec<NewJob> = (1..=2)
    .map(|n| {
      job(
        &format!("r{n}"),
        Some("team"),
        Some("rg"),
        json!({"mode": "single_urls", "blob": "x".repeat(800_000), "n": n}),
      )
    })
    .collect();
  let mut runner = MockAtomicRunner::failing_on_chunk(&tx, 1);
  // First rollback attempt fails transiently; the retry must converge to zero.
  runner.fail_rollbacks = 1;
  let error = add_jobs_atomic_core(&mut runner, &config, &jobs, &Gate::unlimited(), 1000)
    .await
    .unwrap_err();
  assert!(matches!(error, AtomicEnqueueError::Enqueue(Error::Tx(_))));
  assert_eq!(runner.preflight_calls, 1);
  assert_eq!(runner.enqueue_calls, 2);
  assert_eq!(runner.rollback_calls, 2);

  for id in ["r1", "r2"] {
    assert!(tx.get_raw(&ks.job_meta(id)).is_none(), "{id} meta");
    assert!(tx.get_raw(&ks.job_status(id)).is_none(), "{id} status");
    assert!(tx.get_raw(&ks.job_data(id, 0)).is_none(), "{id} data");
  }
  assert_eq!(ready_count(&tx, "q-atomic-rb"), 0);
  let ready_range = ks.ready_shard_range(0);
  assert!(tx.range(&ready_range.start, &ready_range.end).is_empty());
  for suffix in [
    "rem",
    "qn",
    "pending",
    "queued",
    "active",
    "completed",
    "failed",
    "cact",
  ] {
    assert_eq!(
      group_counter(&tx, "q-atomic-rb", "rg", suffix),
      0,
      "group counter {suffix}"
    );
  }
  let group_jobs = ks.group_job_range("rg");
  assert!(tx.range(&group_jobs.start, &group_jobs.end).is_empty());
  assert_eq!(team_active(&tx, "q-atomic-rb", "team"), 0);
  assert_eq!(team_pending(&tx, "q-atomic-rb", "team"), 0);
  assert_eq!(ready_count(&tx, "finished-rb"), 0);
  assert!(tx.get_raw(&ks.task_group_finish("rg")).is_none());
  let group_meta = crate::groups::read_group_core(&tx, ks, "rg")
    .await?
    .ok_or("rg meta")?;
  assert_eq!(group_meta.s, GroupStatus::Active);

  // The same ids can be retried immediately: rollback hard-deleted the job
  // records instead of leaving cancelled tombstones.
  let mut retry = MockAtomicRunner::new(&tx);
  let added = add_jobs_atomic_core(&mut retry, &config, &jobs, &Gate::unlimited(), 2000)
    .await
    .map_err(|error| error.to_string())?;
  assert_eq!(added.len(), 2);
  assert_eq!(ready_count(&tx, "q-atomic-rb"), 2);
  assert_eq!(group_counter(&tx, "q-atomic-rb", "rg", "rem"), 2);
  assert_eq!(group_counter(&tx, "q-atomic-rb", "rg", "queued"), 2);
  Ok(())
}

#[tokio::test]
async fn atomic_multi_chunk_failure_rolls_back_gated_queued_and_pending_jobs()
-> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-atomic-gated");
  config.has_groups = true;
  config.finished_queue = Some("finished-gated".to_owned());
  let tx = MockTx::new();
  let ks = Keyspace("q-atomic-gated");
  create_group_core(
    &tx,
    ks,
    "gg",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: Some(1.0),
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  let jobs: Vec<NewJob> = (1..=3)
    .map(|n| {
      job(
        &format!("g{n}"),
        Some("team"),
        Some("gg"),
        json!({"mode": "single_urls", "blob": "x".repeat(800_000), "n": n}),
      )
    })
    .collect();
  let g = gate(Some(1), 10, Some(("key-g", 1)));
  let mut runner = MockAtomicRunner::failing_on_chunk(&tx, 2);
  let error = add_jobs_atomic_core(&mut runner, &config, &jobs, &g, 1000)
    .await
    .unwrap_err();
  assert!(matches!(error, AtomicEnqueueError::Enqueue(Error::Tx(_))));
  assert_eq!(runner.preflight_calls, 1);
  assert_eq!(runner.enqueue_calls, 3);
  // Chunk 1 queued one job and chunk 2 backlogged one; both are rolled back.
  assert_eq!(runner.rollback_calls, 2);

  for id in ["g1", "g2", "g3"] {
    assert!(tx.get_raw(&ks.job_meta(id)).is_none(), "{id} meta");
    assert!(tx.get_raw(&ks.job_status(id)).is_none(), "{id} status");
    assert!(tx.get_raw(&ks.job_data(id, 0)).is_none(), "{id} data");
  }
  assert_eq!(ready_count(&tx, "q-atomic-gated"), 0);
  let ready_range = ks.ready_shard_range(0);
  assert!(tx.range(&ready_range.start, &ready_range.end).is_empty());
  assert_eq!(team_active(&tx, "q-atomic-gated", "team"), 0);
  assert_eq!(team_pending(&tx, "q-atomic-gated", "team"), 0);
  assert_eq!(key_active(&tx, "q-atomic-gated", "key-g"), 0);
  assert_eq!(counter(&tx, &ks.key_pending_count("key-g")), 0);
  for suffix in [
    "rem",
    "qn",
    "pending",
    "queued",
    "active",
    "completed",
    "failed",
    "cact",
  ] {
    assert_eq!(
      group_counter(&tx, "q-atomic-gated", "gg", suffix),
      0,
      "group counter {suffix}"
    );
  }
  let group_jobs = ks.group_job_range("gg");
  assert!(tx.range(&group_jobs.start, &group_jobs.end).is_empty());
  let group_pending = ks.group_pending_range("gg");
  assert!(
    tx.range(&group_pending.start, &group_pending.end)
      .is_empty()
  );
  let team_shards = ks.team_shard_count_range(&normalize_owner_id("team"));
  assert!(tx.range(&team_shards.start, &team_shards.end).is_empty());
  assert_eq!(ready_count(&tx, "finished-gated"), 0);
  assert!(tx.get_raw(&ks.task_group_finish("gg")).is_none());
  Ok(())
}

#[tokio::test]
async fn atomic_multi_chunk_rollback_reports_jobs_finalized_by_worker()
-> Result<(), Box<dyn std::error::Error>> {
  let mut config = cfg("q-atomic-terminal");
  config.has_groups = true;
  config.finished_queue = Some("finished-terminal".to_owned());
  let tx = MockTx::new();
  let ks = Keyspace("q-atomic-terminal");
  create_group_core(
    &tx,
    ks,
    "tg",
    "team",
    GroupOptions {
      ttl_ms: Some(10_000),
      max_concurrency: None,
      delay_seconds: None,
    },
    1000,
  )
  .await?;
  let jobs: Vec<NewJob> = (1..=2)
    .map(|n| {
      job(
        &format!("t{n}"),
        Some("team"),
        Some("tg"),
        json!({"mode": "single_urls", "blob": "x".repeat(800_000), "n": n}),
      )
    })
    .collect();
  let mut runner = MockAtomicRunner::failing_on_chunk(&tx, 1);
  runner.complete_after_chunk = Some(0);
  let error = add_jobs_atomic_core(&mut runner, &config, &jobs, &Gate::unlimited(), 1000)
    .await
    .unwrap_err();
  match error {
    AtomicEnqueueError::RollbackIncomplete { remaining, .. } => {
      assert_eq!(remaining, vec!["t1".to_owned()]);
    }
    other => panic!("expected RollbackIncomplete, got {other:?}"),
  }
  assert_eq!(runner.rollback_calls, 1);
  // The finalized job and its group completion side effect remain; the failed
  // second chunk left nothing.
  assert!(read_job_core(&tx, &config, "t1").await?.is_some());
  assert!(read_job_core(&tx, &config, "t2").await?.is_none());
  assert_eq!(ready_count(&tx, "finished-terminal"), 1);
  Ok(())
}
