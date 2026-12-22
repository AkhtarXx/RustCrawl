//! NuQ FoundationDB sweeper primitives: lease expiry, backlog timeouts,
//! delayed promotion, group tasks, limit raises and retention GC.
//! Ported from `services/worker/nuq-fdb/sweeper.ts` (pinned 2d4c814).

use crate::ops::{
  FAILED_STANDALONE_RETENTION_MS, Held, MAX_STALLS, OpsCtx, admit_through_gates,
  admit_through_team_gate, append_team_pending, bump_group_status_count, bump_team_active,
  clear_pending_placement, delete_job_records, encode, entry_from_meta, fail_corrupt_pending_entry,
  pop_key_pending, pop_team_pending, promote_entry_to_ready, push_ready, release_slots_and_promote,
  set_status_queued, terminal_accounting, try_complete_group,
};
use crate::queue::{QueueConfig, stored_zdr};
use crate::tx::{Error, Tx, TxContext, now_ms};
use firecrawl_queue::nuq_wire::{
  COUNTABLE, CRAWL_GATED, GROUP_ACCOUNTED, GroupMeta, GroupStatus, JobMeta, JobStatus, KEY_GATED,
  Keyspace, Location, Status, ZDR, decode_i64, time_bucket,
};
use serde::{Deserialize, Serialize};

pub const SWEEP_LOCK_TTL_MS: i64 = 15_000;
pub const SWEEP_BATCH: usize = 50;
pub const STALL_FAILED_REASON: &str = "Job stalled too many times";

/// Counts of work performed by one sweeper pass over a queue.
#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SweepStats {
  pub leases_scanned: usize,
  pub leases_requeued: usize,
  pub leases_failed: usize,
  pub backlog_timeouts: usize,
  pub delayed_promoted: usize,
  pub group_finish_tasks: usize,
  pub group_cancel_tasks: usize,
  pub team_raise_tasks: usize,
  pub key_raise_tasks: usize,
  pub job_expiry_records: usize,
  pub group_expiry_records: usize,
  pub slots_expired: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseAction {
  Skipped,
  Requeued,
  Failed,
}

#[derive(Debug, Deserialize, Serialize)]
struct SweeperLockRecord {
  w: String,
  x: i64,
}

#[derive(Debug, Deserialize)]
struct LeaseRecord {
  l: String,
}

/// Try to acquire the singleton sweeper lock stored on the first queue's
/// keyspace. The lock is valid for 15 seconds.
pub async fn try_acquire_lock_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  sweeper_id: &str,
  now: i64,
) -> Result<bool, Error<T::Error>> {
  let key = ks.sweeper_lock();
  let rec = tx
    .get(&key, false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<SweeperLockRecord>(&buf).ok());
  if let Some(rec) = rec
    && rec.x > now
    && rec.w != sweeper_id
  {
    return Ok(false);
  }
  let record = SweeperLockRecord {
    w: sweeper_id.to_owned(),
    x: now.saturating_add(SWEEP_LOCK_TTL_MS),
  };
  tx.set(&key, &encode(&record)?);
  Ok(true)
}

/// Process one expired lease index entry in its own transaction.
pub async fn process_expired_lease_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  id: &str,
  lease_key: &[u8],
  lease_lock: Option<&str>,
  now: i64,
) -> Result<LeaseAction, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let st = tx
    .get(&ks.job_status(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
  // stale entries: job moved on (renewal, finish) or was reaped already
  let Some(st) = st else {
    tx.clear(lease_key);
    return Ok(LeaseAction::Skipped);
  };
  if st.s != Status::Active || st.l.as_deref() != lease_lock {
    tx.clear(lease_key);
    return Ok(LeaseAction::Skipped);
  }
  if let Some(exp) = st.e
    && exp > now
  {
    // renewed after our snapshot; the old index entry is what expired
    tx.clear(lease_key);
    return Ok(LeaseAction::Skipped);
  }
  let meta = tx
    .get(&ks.job_meta(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
  tx.clear(lease_key);
  let Some(meta) = meta else {
    return Ok(LeaseAction::Skipped);
  };
  let entry = entry_from_meta(id, &meta);
  if st.st < MAX_STALLS {
    let shard = i64::from(time_bucket(id, config.ready_shards));
    push_ready(tx, ks, shard, &entry, &mut txc)?;
    set_status_queued(tx, ks, id, st.st + 1)?;
    if let Some(gid) = meta.g.as_deref()
      && meta.f & COUNTABLE != 0
    {
      bump_group_status_count(tx, ks, gid, "active", -1);
      bump_group_status_count(tx, ks, gid, "queued", 1);
    }
    Ok(LeaseAction::Requeued)
  } else {
    let failed = JobStatus {
      s: Status::Failed,
      l: None,
      e: None,
      st: st.st,
      fa: Some(now),
      loc: None,
    };
    tx.set(&ks.job_status(id), &encode(&failed)?);
    tx.set(&ks.job_failed_reason(id), STALL_FAILED_REASON.as_bytes());
    if let Some(gid) = meta.g.as_deref()
      && meta.f & GROUP_ACCOUNTED != 0
      && config.has_groups
    {
      terminal_accounting(
        tx,
        ctx,
        config.finished_queue.as_deref(),
        gid,
        id,
        "active",
        "failed",
        meta.f & COUNTABLE != 0,
        now,
        &mut txc,
      )
      .await?;
    }
    release_slots_and_promote(
      tx,
      ctx,
      &entry,
      Held {
        team: true,
        key: true,
        crawl: true,
      },
      now,
      &mut txc,
    )
    .await?;
    if meta.g.is_none() {
      let bucket = i64::from(time_bucket(id, config.buckets));
      tx.set(
        &ks.job_expiry(bucket, now + FAILED_STANDALONE_RETENTION_MS, id),
        b"",
      );
    }
    Ok(LeaseAction::Failed)
  }
}

/// Silently drop a pending job whose backlog timeout fired.
pub async fn process_backlog_timeout_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  id: &str,
  timeout_key: &[u8],
  now: i64,
) -> Result<bool, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  tx.clear(timeout_key);
  let st = tx
    .get(&ks.job_status(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
  let Some(st) = st else {
    return Ok(false);
  };
  if st.s != Status::Pending {
    return Ok(false);
  }
  let Some(loc) = st.loc.as_ref() else {
    return Ok(false);
  };
  let meta = tx
    .get(&ks.job_meta(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
  let Some(meta) = meta else {
    return Ok(false);
  };
  clear_pending_placement(tx, ctx, id, &meta, loc)?;
  if !matches!(loc, Location::Group { .. }) {
    let entry = entry_from_meta(id, &meta);
    release_slots_and_promote(
      tx,
      ctx,
      &entry,
      Held {
        team: false,
        key: matches!(loc, Location::Team { .. }),
        crawl: true,
      },
      now,
      &mut txc,
    )
    .await?;
  }
  if let Some(gid) = meta.g.as_deref()
    && meta.f & GROUP_ACCOUNTED != 0
    && config.has_groups
  {
    tx.clear(&ks.group_job(gid, id));
    tx.add(&ks.group_remaining(gid), -1);
    if meta.f & COUNTABLE != 0 {
      bump_group_status_count(tx, ks, gid, "pending", -1);
    }
    tx.set(&ks.task_group_finish(gid), b"");
  }
  delete_job_records(tx, ks, id);
  Ok(true)
}

/// Wake one delayed (crawl delay) entry: admit it through the key and team
/// gates. Corrupt delayed entries fail their job through the shared helper.
pub async fn process_delayed_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  key: &[u8],
  value: Option<&[u8]>,
  now: i64,
) -> Result<bool, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let entry =
    value.and_then(|buf| serde_json::from_slice::<firecrawl_queue::nuq_wire::Entry>(buf).ok());
  let Some(entry) = entry else {
    tx.clear(key);
    fail_corrupt_pending_entry(tx, ctx, "dl", key, &mut txc, None).await?;
    return Ok(true);
  };
  let st = tx
    .get(&ks.job_status(&entry.i), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
  tx.clear(key);
  let Some(st) = st else {
    return Ok(false);
  };
  if st.s != Status::Pending || !matches!(st.loc, Some(Location::Delay { .. })) {
    return Ok(false);
  }
  // the job already holds its crawl slot; admit through the key gate and then
  // the team gate
  admit_through_gates(tx, ctx, &entry, &mut txc).await?;
  let _ = now;
  Ok(true)
}

/// Backstop for inline group completion: complete drained groups and clear
/// stale finish tasks.
pub async fn process_group_finish_task_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  gid: &str,
  now: i64,
) -> Result<bool, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  // normal read so a concurrent finisher's decrement forces a retry
  let rem = tx
    .get(&ks.group_remaining(gid), false)
    .await
    .map_err(Error::Tx)?;
  let rem = decode_i64(rem.as_deref().unwrap_or_default());
  if rem > 0 {
    tx.clear(&ks.task_group_finish(gid));
    return Ok(false);
  }
  try_complete_group(
    tx,
    ctx,
    config.finished_queue.as_deref(),
    gid,
    now,
    &mut txc,
  )
  .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRound {
  pub exhausted: bool,
  pub next_begin: Vec<u8>,
}

/// Clean one batch of pending members of a cancelled group.
pub async fn process_group_cancel_round_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  gid: &str,
  begin: Option<&[u8]>,
  now: i64,
) -> Result<CancelRound, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let jr = ks.group_job_range(gid);
  let range_begin = begin
    .map(<[u8]>::to_vec)
    .unwrap_or_else(|| jr.start.clone());
  let members = tx
    .get_range(&range_begin, &jr.end, Some(500), true)
    .await
    .map_err(Error::Tx)?;
  let mut cleaned = 0usize;
  for (m_key, m_value) in &members {
    let gj = serde_json::from_slice::<firecrawl_queue::nuq_wire::GroupJobIndexValue>(m_value).ok();
    let Some(gj) = gj else {
      continue;
    };
    if gj.s != "pending" {
      continue;
    }
    if cleaned >= SWEEP_BATCH {
      return Ok(CancelRound {
        exhausted: false,
        next_begin: range_begin,
      });
    }
    let id = match ks.unpack_id(m_key, 0) {
      Some(id) => id,
      None => continue,
    };
    let st = tx
      .get(&ks.job_status(&id), false)
      .await
      .map_err(Error::Tx)?
      .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
    let Some(st) = st else {
      continue;
    };
    if st.s != Status::Pending {
      continue;
    }
    let Some(loc) = st.loc.as_ref() else {
      continue;
    };
    let meta = tx
      .get(&ks.job_meta(&id), false)
      .await
      .map_err(Error::Tx)?
      .and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
    let Some(meta) = meta else {
      continue;
    };
    clear_pending_placement(tx, ctx, &id, &meta, loc)?;
    // team-/key-pending/delayed members hold a crawl slot; the group is
    // cancelled so there is nothing to promote -- just release it
    if !matches!(loc, Location::Group { .. }) && meta.f & CRAWL_GATED != 0 {
      tx.add(&ks.group_crawl_active(gid), -1);
    }
    // team-pending members also hold a key slot; release it and let the raise
    // task hand it to key-pending jobs outside this group
    if matches!(loc, Location::Team { .. })
      && let Some(key_id) = meta.k.as_deref()
      && meta.f & KEY_GATED != 0
    {
      tx.add(&ks.key_active(key_id), -1);
      tx.set(&ks.task_key_raise(key_id), b"");
    }
    tx.clear(m_key);
    tx.add(&ks.group_remaining(gid), -1);
    if meta.f & COUNTABLE != 0 {
      bump_group_status_count(tx, ks, gid, "pending", -1);
    }
    delete_job_records(tx, ks, &id);
    cleaned += 1;
    let _ = now;
  }
  let last_key = members.last().map(|(key, _)| key.as_slice());
  Ok(CancelRound {
    exhausted: members.len() < 500,
    next_begin: last_key
      .map(|key| {
        let mut next = key.to_vec();
        next.push(0);
        next
      })
      .unwrap_or_else(|| jr.end.clone()),
  })
}

/// Mark a fully drained cancelled-group cleanup task as done.
pub fn finish_group_cancel_task_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  gid: &str,
) -> Result<(), Error<T::Error>> {
  tx.clear(&ks.task_group_cancel(gid));
  tx.set(&ks.task_group_finish(gid), b"");
  Ok(())
}

/// Promote pending team jobs up to the team limit (capped at 32 per pass).
pub async fn process_team_raise_task_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  tid: &str,
  _now: i64,
) -> Result<bool, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let limit = tx
    .get(&ks.team_limit(tid), false)
    .await
    .map_err(Error::Tx)?
    .map(|buf| decode_i64(&buf))
    .unwrap_or(i64::MAX);
  let active = tx
    .get(&ks.team_active(tid), false)
    .await
    .map_err(Error::Tx)?;
  let active = decode_i64(active.as_deref().unwrap_or_default());
  let mut free = limit.saturating_sub(active).max(0).min(32);
  let mut promoted: i64 = 0;
  while free > 0 {
    let Some(entry) = pop_team_pending(tx, ctx, tid, &mut txc).await? else {
      break;
    };
    promote_entry_to_ready(tx, ctx, &entry, &mut txc)?;
    promoted += 1;
    free -= 1;
  }
  if promoted > 0 {
    bump_team_active(tx, ks, tid, promoted)?;
  }
  Ok(free > 0 || limit.saturating_sub(active) <= 0)
}

/// Promote key-pending jobs through the key and team gates (capped at 32).
pub async fn process_key_raise_task_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  kid: &str,
  _now: i64,
) -> Result<bool, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let limit = tx
    .get(&ks.key_limit(kid), false)
    .await
    .map_err(Error::Tx)?
    .map(|buf| decode_i64(&buf))
    .unwrap_or(i64::MAX);
  let active = tx
    .get(&ks.key_active(kid), false)
    .await
    .map_err(Error::Tx)?
    .map(|buf| decode_i64(&buf))
    .unwrap_or_default();
  let mut free = limit.saturating_sub(active).max(0).min(32);
  let mut promoted: i64 = 0;
  while free > 0 {
    let Some(entry) = pop_key_pending(tx, ctx, kid, &mut txc).await? else {
      break;
    };
    admit_through_team_gate(tx, ctx, &entry, &mut txc).await?;
    promoted += 1;
    free -= 1;
  }
  if promoted > 0 {
    tx.add(&ks.key_active(kid), promoted);
  }
  Ok(free > 0 || limit.saturating_sub(active) <= 0)
}

/// Delete terminal job records for a batch of due expiry keys.
pub async fn process_job_expiry_batch_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  keys: &[Vec<u8>],
) -> Result<usize, Error<T::Error>> {
  let ks = Keyspace(&config.name);
  let mut cleaned = 0usize;
  for key in keys {
    let Some(id) = ks.unpack_id(key, 0) else {
      continue;
    };
    tx.clear(key);
    let st = tx
      .get(&ks.job_status(&id), false)
      .await
      .map_err(Error::Tx)?
      .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
    if let Some(st) = st
      && matches!(st.s, Status::Completed | Status::Failed | Status::Cancelled)
    {
      delete_job_records(tx, ks, &id);
      cleaned += 1;
    }
  }
  Ok(cleaned)
}

/// Drain up to 200 member jobs of an expired group. Returns true when drained.
pub async fn process_group_expiry_drain_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  gid: &str,
) -> Result<bool, Error<T::Error>> {
  let ks = Keyspace(&config.name);
  let jr = ks.group_job_range(gid);
  let members = tx
    .get_range(&jr.start, &jr.end, Some(200), true)
    .await
    .map_err(Error::Tx)?;
  for (m_key, _) in &members {
    if let Some(id) = ks.unpack_id(m_key, 0) {
      delete_job_records(tx, ks, &id);
    }
    tx.clear(m_key);
  }
  Ok(members.len() < 200)
}

/// Delete an expired group's own keyspace and the finished job it emitted.
pub async fn process_group_expiry_finalize_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  gid: &str,
  expiry_key: &[u8],
) -> Result<(), Error<T::Error>> {
  let ks = Keyspace(&config.name);
  let g = tx
    .get(&ks.group_meta(gid), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<GroupMeta>(&buf).ok());
  let fjob = tx
    .get(&ks.group_finished_job(gid), false)
    .await
    .map_err(Error::Tx)?;
  if let Some(fjob) = fjob
    && let Some(finished_queue) = config.finished_queue.as_deref()
  {
    let fid = String::from_utf8_lossy(&fjob).into_owned();
    delete_job_records(tx, Keyspace(finished_queue), &fid);
  }
  let gr = ks.group_range(gid);
  tx.clear_range(&gr.start, &gr.end);
  if let Some(g) = g {
    tx.clear(&ks.ongoing_group(&g.o, gid));
  }
  tx.clear(&ks.task_group_finish(gid));
  tx.clear(&ks.task_group_cancel(gid));
  tx.clear(expiry_key);
  Ok(())
}

/// Read helper used by the native sweeper and tests: decode a lease record's
/// lock token.
pub fn decode_lease_lock(value: &[u8]) -> Option<String> {
  serde_json::from_slice::<LeaseRecord>(value)
    .ok()
    .map(|r| r.l)
}

/// Scan a snapshot range in a single read-only transaction.
pub async fn scan_snapshot_core<T: Tx>(
  tx: &T,
  begin: &[u8],
  end: &[u8],
  limit: Option<usize>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error<T::Error>> {
  tx.get_range(begin, end, limit, true)
    .await
    .map_err(Error::Tx)
}

/// Current time helper for sweepers.
pub fn sweep_now() -> Result<i64, Error<std::convert::Infallible>> {
  now_ms()
}

/// Unused placeholder to keep imports referenced in core builds.
#[allow(dead_code)]
fn _keep_imports() {
  let _ = stored_zdr(&serde_json::Value::Null);
  let _ = GroupStatus::Active;
  let _ = ZDR;
  let _ = OpsCtx {
    ks: Keyspace("x"),
    ready_shards: std::num::NonZeroU32::MIN,
    buckets: std::num::NonZeroU32::MIN,
    team_pending_shards: std::num::NonZeroU32::MIN,
  };
  let _ = append_team_pending::<crate::tx::MockTx>;
}

#[cfg(feature = "native")]
mod native {
  use super::*;
  use crate::database::{Client, Error as DbError, map_core};
  use foundationdb::FdbBindingError;

  impl Client {
    async fn snapshot_range(
      &self,
      begin: Vec<u8>,
      end: Vec<u8>,
      limit: Option<usize>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, DbError> {
      let run = self.database.run(|tx, _| {
        let begin = begin.clone();
        let end = end.clone();
        async move {
          crate::tx::Tx::get_range(&*tx, &begin, &end, limit, true)
            .await
            .map_err(FdbBindingError::from)
        }
      });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    /// Try to acquire the singleton sweeper lock on `queue`'s keyspace.
    pub async fn try_acquire_sweeper_lock(
      &self,
      queue: &str,
      sweeper_id: &str,
      now: i64,
    ) -> Result<bool, DbError> {
      if queue.is_empty() || queue.len() > 255 || sweeper_id.is_empty() {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let sweeper_id = sweeper_id.to_owned();
      let run = self.database.run(|tx, _| {
        let sweeper_id = sweeper_id.clone();
        async move {
          try_acquire_lock_core(&*tx, ks, &sweeper_id, now)
            .await
            .map_err(map_core)
        }
      });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    /// Run one full sweeper pass over a queue: leases, backlog timeouts,
    /// delayed promotions, group tasks, limit raises and retention GC.
    pub async fn sweep_queue(&self, config: &QueueConfig, now: i64) -> Result<SweepStats, DbError> {
      if config.name.is_empty() || config.name.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let mut stats = SweepStats::default();
      let ks = Keyspace(&config.name);
      let buckets = config.buckets.get();

      // === Lease expiry: requeue stalled jobs, fail them after MAX_STALLS
      for b in 0..buckets {
        let range = ks.lease_scan_range(i64::from(b), now);
        let due = self
          .snapshot_range(range.start, range.end, Some(SWEEP_BATCH))
          .await?;
        for (key, value) in due {
          let Some(id) = ks.unpack_id(&key, 0) else {
            continue;
          };
          let lock = decode_lease_lock(&value);
          stats.leases_scanned += 1;
          let config = config.clone();
          let key = key.clone();
          let lock = lock.clone();
          let id = id.clone();
          let run = self.database.run(|tx, _| {
            let config = config.clone();
            let key = key.clone();
            let lock = lock.clone();
            let id = id.clone();
            async move {
              process_expired_lease_core(&*tx, &config, &id, &key, lock.as_deref(), now)
                .await
                .map_err(map_core)
            }
          });
          let action = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
          match action {
            LeaseAction::Requeued => stats.leases_requeued += 1,
            LeaseAction::Failed => stats.leases_failed += 1,
            LeaseAction::Skipped => {}
          }
        }
      }

      // === Backlog timeouts: silently drop pending jobs past their deadline
      for b in 0..buckets {
        let range = ks.backlog_timeout_scan_range(i64::from(b), now);
        let due = self
          .snapshot_range(range.start, range.end, Some(SWEEP_BATCH))
          .await?;
        for (key, _) in due {
          let Some(id) = ks.unpack_id(&key, 0) else {
            continue;
          };
          let config = config.clone();
          let key = key.clone();
          let id = id.clone();
          let run = self.database.run(|tx, _| {
            let config = config.clone();
            let key = key.clone();
            let id = id.clone();
            async move {
              process_backlog_timeout_core(&*tx, &config, &id, &key, now)
                .await
                .map_err(map_core)
            }
          });
          let dropped = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
          if dropped {
            stats.backlog_timeouts += 1;
          }
        }
      }

      // === Delayed (crawl delay) promotions
      for b in 0..buckets {
        let range = ks.delayed_scan_range(i64::from(b), now);
        let due = self
          .snapshot_range(range.start, range.end, Some(SWEEP_BATCH))
          .await?;
        for (key, value) in due {
          let config = config.clone();
          let key = key.clone();
          let value = value.clone();
          let run = self.database.run(|tx, _| {
            let config = config.clone();
            let key = key.clone();
            let value = value.clone();
            async move {
              process_delayed_core(&*tx, &config, &key, Some(&value), now)
                .await
                .map_err(map_core)
            }
          });
          let promoted = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
          if promoted {
            stats.delayed_promoted += 1;
          }
        }
      }

      if config.has_groups {
        // === Group finish detection (backstop for the inline path)
        let r = ks.task_group_finish_range();
        let tasks = self.snapshot_range(r.start, r.end, Some(200)).await?;
        for (key, _) in tasks {
          let Some(gid) = ks.unpack_id(&key, 0) else {
            continue;
          };
          let config = config.clone();
          let run = self.database.run(|tx, _| {
            let config = config.clone();
            let gid = gid.clone();
            async move {
              process_group_finish_task_core(&*tx, &config, &gid, now)
                .await
                .map_err(map_core)
            }
          });
          let _ = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
          stats.group_finish_tasks += 1;
        }

        // === Lazy group cancellation cleanup
        let r = ks.task_group_cancel_range();
        let tasks = self.snapshot_range(r.start, r.end, Some(20)).await?;
        for (key, _) in tasks {
          let Some(gid) = ks.unpack_id(&key, 0) else {
            continue;
          };
          let mut begin: Option<Vec<u8>> = None;
          for _round in 0..50 {
            let config = config.clone();
            let gid = gid.clone();
            let begin_for_round = begin.clone();
            let run = self.database.run(|tx, _| {
              let config = config.clone();
              let gid = gid.clone();
              let begin = begin_for_round.clone();
              async move {
                process_group_cancel_round_core(&*tx, &config, &gid, begin.as_deref(), now)
                  .await
                  .map_err(map_core)
              }
            });
            let result = tokio::time::timeout(self.deadline, run)
              .await
              .map_err(|_| DbError::Deadline)??;
            if result.exhausted {
              let config = config.clone();
              let gid = gid.clone();
              let run = self.database.run(|tx, _| {
                let gid = gid.clone();
                let config = config.clone();
                async move {
                  finish_group_cancel_task_core(&*tx, Keyspace(&config.name), &gid)
                    .map_err(map_core)
                }
              });
              let _ = tokio::time::timeout(self.deadline, run)
                .await
                .map_err(|_| DbError::Deadline)??;
              break;
            }
            begin = Some(result.next_begin);
          }
          stats.group_cancel_tasks += 1;
        }
      }

      // === Limit raises: drain newly-available slots
      let r = ks.task_team_raise_range();
      let tasks = self.snapshot_range(r.start, r.end, Some(50)).await?;
      for (key, _) in tasks {
        let Some(tid) = ks.unpack_id(&key, 0) else {
          continue;
        };
        let config = config.clone();
        let run = self.database.run(|tx, _| {
          let config = config.clone();
          let tid = tid.clone();
          async move {
            process_team_raise_task_core(&*tx, &config, &tid, now)
              .await
              .map_err(map_core)
          }
        });
        let done = tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??;
        if done {
          let key = key.clone();
          let run = self.database.run(|tx, _| {
            let key = key.clone();
            async move {
              crate::tx::Tx::clear(&*tx, &key);
              Ok::<_, FdbBindingError>(())
            }
          });
          let _ = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
        }
        stats.team_raise_tasks += 1;
      }

      let r = ks.task_key_raise_range();
      let tasks = self.snapshot_range(r.start, r.end, Some(50)).await?;
      for (key, _) in tasks {
        let Some(kid) = ks.unpack_id(&key, 0) else {
          continue;
        };
        let config = config.clone();
        let run = self.database.run(|tx, _| {
          let config = config.clone();
          let kid = kid.clone();
          async move {
            process_key_raise_task_core(&*tx, &config, &kid, now)
              .await
              .map_err(map_core)
          }
        });
        let done = tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??;
        if done {
          let key = key.clone();
          let run = self.database.run(|tx, _| {
            let key = key.clone();
            async move {
              crate::tx::Tx::clear(&*tx, &key);
              Ok::<_, FdbBindingError>(())
            }
          });
          let _ = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
        }
        stats.key_raise_tasks += 1;
      }

      // === Record GC
      for b in 0..buckets {
        let range = ks.job_expiry_scan_range(i64::from(b), now);
        let due = self
          .snapshot_range(range.start, range.end, Some(SWEEP_BATCH * 2))
          .await?;
        if due.is_empty() {
          continue;
        }
        let keys: Vec<Vec<u8>> = due.into_iter().map(|(key, _)| key).collect();
        let config = config.clone();
        let run = self.database.run(|tx, _| {
          let config = config.clone();
          let keys = keys.clone();
          async move {
            process_job_expiry_batch_core(&*tx, &config, &keys)
              .await
              .map_err(map_core)
          }
        });
        let cleaned = tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??;
        stats.job_expiry_records += cleaned;
      }

      if config.has_groups {
        let r = ks.group_expiry_scan_range(now);
        let due = self.snapshot_range(r.start, r.end, Some(20)).await?;
        for (key, _) in due {
          let Some(gid) = ks.unpack_id(&key, 0) else {
            continue;
          };
          for _round in 0..200 {
            let config = config.clone();
            let gid = gid.clone();
            let run = self.database.run(|tx, _| {
              let config = config.clone();
              let gid = gid.clone();
              async move {
                process_group_expiry_drain_core(&*tx, &config, &gid)
                  .await
                  .map_err(map_core)
              }
            });
            let drained = tokio::time::timeout(self.deadline, run)
              .await
              .map_err(|_| DbError::Deadline)??;
            if drained {
              break;
            }
          }
          let config = config.clone();
          let gid = gid.clone();
          let key = key.clone();
          let run = self.database.run(|tx, _| {
            let config = config.clone();
            let gid = gid.clone();
            let key = key.clone();
            async move {
              process_group_expiry_finalize_core(&*tx, &config, &gid, &key)
                .await
                .map_err(map_core)
            }
          });
          let _ = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
          stats.group_expiry_records += 1;
        }
      }
      Ok(stats)
    }

    /// Sweep expired external slots for one queue.
    pub async fn sweep_slots(&self, config: &QueueConfig, now: i64) -> Result<usize, DbError> {
      self.slot_sweep(config, now).await
    }

    /// Run a complete sweeper tick over the provided queues (plus optional
    /// external-slot sweep for the first queue), guarded by the singleton lock.
    pub async fn sweep_once(
      &self,
      configs: &[QueueConfig],
      sweep_external_slots: bool,
      sweeper_id: &str,
      now: i64,
    ) -> Result<Vec<SweepStats>, DbError> {
      let Some(first) = configs.first() else {
        return Ok(Vec::new());
      };
      if !self
        .try_acquire_sweeper_lock(&first.name, sweeper_id, now)
        .await?
      {
        return Ok(Vec::new());
      }
      let mut out = Vec::with_capacity(configs.len());
      for config in configs {
        out.push(self.sweep_queue(config, now).await?);
      }
      if sweep_external_slots {
        let released = self.slot_sweep(first, now).await?;
        if let Some(stats) = out.first_mut() {
          stats.slots_expired = released;
        }
      }
      Ok(out)
    }
  }
}
