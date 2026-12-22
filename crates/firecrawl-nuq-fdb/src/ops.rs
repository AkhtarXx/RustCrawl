//! Transactional NuQ FoundationDB admission, promotion and slot accounting.
//! Ported from `services/worker/nuq-fdb/ops.ts` (pinned revision 2d4c814).

use crate::tx::{Error, Tx, TxContext};
use firecrawl_queue::nuq_wire::{
  CRAWL_GATED, Entry, GATED, GroupJobIndexValue, GroupMeta, GroupStatus, JobMeta, JobStatus,
  KEY_GATED, Keyspace, Location, Status, decode_i64, time_bucket,
};
use serde::Serialize;
use std::num::NonZeroU32;

pub const MAX_STALLS: u32 = 9;
pub const COMPLETED_STANDALONE_RETENTION_MS: i64 = 60 * 60 * 1000;
pub const FAILED_STANDALONE_RETENTION_MS: i64 = 6 * 60 * 60 * 1000;
const MAX_CORRUPT_PENDING_SKIPS: usize = 16;

/// Queue configuration needed by the admission/promotion primitives.
#[derive(Debug, Clone, Copy)]
pub struct OpsCtx<'a> {
  pub ks: Keyspace<'a>,
  pub ready_shards: NonZeroU32,
  pub buckets: NonZeroU32,
  pub team_pending_shards: NonZeroU32,
}

/// Which slots the leaving job actually holds.
#[derive(Debug, Clone, Copy, Default)]
pub struct Held {
  pub team: bool,
  pub key: bool,
  pub crawl: bool,
}

pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
  serde_json::to_vec(value)
}

pub fn entry_from_meta(id: &str, meta: &JobMeta) -> Entry {
  Entry {
    i: id.to_owned(),
    o: meta.o.clone(),
    g: meta.g.clone(),
    k: meta.k.clone(),
    p: meta.p,
    f: meta.f,
    c: meta.c,
    to: meta.to,
  }
}

pub fn loc_kind(loc: &Location) -> &'static str {
  match loc {
    Location::Team { .. } => "tq",
    Location::Key { .. } => "kq",
    Location::Group { .. } => "gq",
    Location::Delay { .. } => "dl",
  }
}

pub fn bump_team_active<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  team_id: &str,
  delta: i64,
) -> Result<(), Error<T::Error>> {
  if delta == 0 {
    return Ok(());
  }
  tx.add(&ks.team_active(team_id), delta);
  tx.add(&ks.team_active_index(team_id), delta);
  Ok(())
}

pub fn set_status_queued<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  id: &str,
  stalls: u32,
) -> Result<(), Error<T::Error>> {
  let rec = JobStatus {
    s: Status::Queued,
    l: None,
    e: None,
    st: stalls,
    fa: None,
    loc: None,
  };
  tx.set(&ks.job_status(id), &encode(&rec)?);
  Ok(())
}

pub fn set_status_pending<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  id: &str,
  loc: Location,
) -> Result<(), Error<T::Error>> {
  let rec = JobStatus {
    s: Status::Pending,
    l: None,
    e: None,
    st: 0,
    fa: None,
    loc: Some(loc),
  };
  tx.set(&ks.job_status(id), &encode(&rec)?);
  Ok(())
}

/// Insert one entry into a ready shard using a versionstamped key and bump the
/// shard occupancy counter.
pub fn push_ready<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  shard: i64,
  entry: &Entry,
  txc: &mut TxContext,
) -> Result<(), Error<T::Error>> {
  let prefix = ks.ready_prefix(shard, entry.p);
  let suffix = txc.uv_suffix();
  let value = encode(entry)?;
  tx.set_versionstamped_key(&prefix, &value, &suffix);
  tx.add(&ks.ready_shard_count(shard), 1);
  Ok(())
}

pub fn append_team_pending<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  entry: &Entry,
) -> Result<Location, Error<T::Error>> {
  let ks = ctx.ks;
  let shard = i64::from(firecrawl_queue::nuq_wire::team_pending_shard(
    &entry.i,
    ctx.team_pending_shards,
  ));
  tx.set(
    &ks.team_pending_key(&entry.o, shard, entry.p, entry.c, &entry.i),
    &encode(entry)?,
  );
  tx.add(&ks.team_shard_count(&entry.o, shard), 1);
  tx.add(&ks.team_pending_count(&entry.o), 1);
  if let Some(timeout) = entry.to {
    let bucket = i64::from(time_bucket(&entry.i, ctx.buckets));
    tx.set(&ks.backlog_timeout(bucket, timeout, &entry.i), b"");
  }
  Ok(Location::Team {
    s: shard,
    p: entry.p,
    c: entry.c,
  })
}

pub fn append_key_pending<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  entry: &Entry,
  buckets: NonZeroU32,
) -> Result<Location, Error<T::Error>> {
  let key_id = entry.k.as_deref().ok_or(Error::MissingKeyId)?;
  tx.set(
    &ks.key_pending_key(key_id, entry.p, entry.c, &entry.i),
    &encode(entry)?,
  );
  tx.add(&ks.key_pending_count(key_id), 1);
  tx.add(&ks.team_pending_count(&entry.o), 1);
  if let Some(timeout) = entry.to {
    let bucket = i64::from(time_bucket(&entry.i, buckets));
    tx.set(&ks.backlog_timeout(bucket, timeout, &entry.i), b"");
  }
  Ok(Location::Key {
    p: entry.p,
    c: entry.c,
  })
}

pub fn append_crawl_pending<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  entry: &Entry,
  buckets: NonZeroU32,
) -> Result<Location, Error<T::Error>> {
  let group_id = entry.g.as_deref().ok_or(Error::MissingGroupId)?;
  tx.set(
    &ks.group_pending_key(group_id, entry.p, entry.c, &entry.i),
    &encode(entry)?,
  );
  tx.add(&ks.group_pending_count(group_id), 1);
  tx.add(&ks.team_pending_count(&entry.o), 1);
  if let Some(timeout) = entry.to {
    let bucket = i64::from(time_bucket(&entry.i, buckets));
    tx.set(&ks.backlog_timeout(bucket, timeout, &entry.i), b"");
  }
  Ok(Location::Group {
    p: entry.p,
    c: entry.c,
  })
}

pub fn clear_backlog_timeout<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  buckets: NonZeroU32,
  id: &str,
  times_out_at: Option<i64>,
) {
  if let Some(timeout) = times_out_at {
    let bucket = i64::from(time_bucket(id, buckets));
    tx.clear(&ks.backlog_timeout(bucket, timeout, id));
  }
}

/// Move a pending entry into a ready shard, with group counter upkeep.
/// Callers are responsible for slot accounting.
pub fn promote_entry_to_ready<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  entry: &Entry,
  txc: &mut TxContext,
) -> Result<(), Error<T::Error>> {
  let shard = i64::from(time_bucket(&entry.i, ctx.ready_shards));
  push_ready(tx, ctx.ks, shard, entry, txc)?;
  set_status_queued(tx, ctx.ks, &entry.i, 0)?;
  if let Some(gid) = entry.g.as_deref()
    && entry.f & firecrawl_queue::nuq_wire::COUNTABLE != 0
  {
    bump_group_status_count(tx, ctx.ks, gid, "pending", -1);
    bump_group_status_count(tx, ctx.ks, gid, "queued", 1);
  }
  Ok(())
}

pub fn pending_key_from_loc(
  ks: Keyspace<'_>,
  id: &str,
  owner: &str,
  group: Option<&str>,
  key: Option<&str>,
  loc: &Location,
  buckets: NonZeroU32,
) -> Option<Vec<u8>> {
  Some(match loc {
    Location::Team { s, p, c } => ks.team_pending_key(owner, *s, *p, *c, id),
    Location::Key { p, c } => ks.key_pending_key(key?, *p, *c, id),
    Location::Group { p, c } => ks.group_pending_key(group?, *p, *c, id),
    Location::Delay { at } => ks.delayed(i64::from(time_bucket(id, buckets)), *at, id),
  })
}

/// Clears a pending job's queue entry, counters and backlog timeout. The caller
/// is responsible for slot accounting and the job's status/records.
pub fn clear_pending_placement<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  id: &str,
  meta: &JobMeta,
  loc: &Location,
) -> Result<(), Error<T::Error>> {
  let key = match loc {
    Location::Team { s, p, c } => ctx.ks.team_pending_key(&meta.o, *s, *p, *c, id),
    Location::Key { p, c } => {
      let key_id = meta.k.as_deref().ok_or(Error::MissingKeyId)?;
      ctx.ks.key_pending_key(key_id, *p, *c, id)
    }
    Location::Group { p, c } => {
      let gid = meta.g.as_deref().ok_or(Error::MissingGroupId)?;
      ctx.ks.group_pending_key(gid, *p, *c, id)
    }
    Location::Delay { at } => ctx
      .ks
      .delayed(i64::from(time_bucket(id, ctx.buckets)), *at, id),
  };
  tx.clear(&key);
  match loc {
    Location::Team { s, .. } => {
      tx.add(&ctx.ks.team_shard_count(&meta.o, *s), -1);
      tx.add(&ctx.ks.team_pending_count(&meta.o), -1);
    }
    Location::Key { .. } => {
      let key_id = meta.k.as_deref().ok_or(Error::MissingKeyId)?;
      tx.add(&ctx.ks.key_pending_count(key_id), -1);
      tx.add(&ctx.ks.team_pending_count(&meta.o), -1);
    }
    Location::Group { .. } => {
      let gid = meta.g.as_deref().ok_or(Error::MissingGroupId)?;
      tx.add(&ctx.ks.group_pending_count(gid), -1);
      tx.add(&ctx.ks.team_pending_count(&meta.o), -1);
    }
    Location::Delay { .. } => {}
  }
  if !matches!(loc, Location::Delay { .. }) {
    clear_backlog_timeout(tx, ctx.ks, ctx.buckets, id, meta.to);
  }
  Ok(())
}

fn decode_entry(value: &[u8]) -> Option<Entry> {
  serde_json::from_slice(value).ok()
}

fn decode_group_meta(value: &[u8]) -> Option<GroupMeta> {
  serde_json::from_slice(value).ok()
}

/// Pops the best entry from a team's pending shards. Snapshot-reads shard
/// occupancy counters and probes up to 3 non-empty shards.
pub async fn pop_team_pending<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  tid: &str,
  txc: &mut TxContext,
) -> Result<Option<Entry>, Error<T::Error>> {
  let ks = ctx.ks;
  let range = ks.team_shard_count_range(tid);
  let counts = tx
    .get_range(&range.start, &range.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let mut non_empty: Vec<i64> = Vec::new();
  for (key, value) in &counts {
    if decode_i64(value) > 0
      && let Some(shard) = ks.unpack_id(key, 0).and_then(|s| s.parse::<i64>().ok())
    {
      non_empty.push(shard);
    }
  }
  // Deterministic rotation instead of a random shuffle; spreads work when
  // multiple shards are occupied and stays reproducible in tests.
  non_empty.reverse();
  for shard in non_empty.iter().take(3) {
    let shard = *shard;
    let r = ks.team_pending_shard_range(tid, shard);
    let head = tx
      .get_range(&r.start, &r.end, Some(1), false)
      .await
      .map_err(Error::Tx)?;
    let Some((key, value)) = head.first() else {
      continue; // counter was stale
    };
    let key = key.clone();
    let value = value.clone();
    tx.clear(&key);
    tx.add(&ks.team_shard_count(tid, shard), -1);
    tx.add(&ks.team_pending_count(tid), -1);
    let Some(entry) = decode_entry(&value) else {
      fail_corrupt_pending_entry(tx, ctx, "tq", &key, txc, Some(tid)).await?;
      continue;
    };
    clear_backlog_timeout(tx, ks, ctx.buckets, &entry.i, entry.to);
    return Ok(Some(entry));
  }
  Ok(None)
}

/// Like `pop_team_pending`, key-pending is a single range; concurrent
/// finishers of the same key conflict on the head.
pub async fn pop_key_pending<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  kid: &str,
  txc: &mut TxContext,
) -> Result<Option<Entry>, Error<T::Error>> {
  let ks = ctx.ks;
  let r = ks.key_pending_range(kid);
  for _ in 0..MAX_CORRUPT_PENDING_SKIPS {
    let head = tx
      .get_range(&r.start, &r.end, Some(1), false)
      .await
      .map_err(Error::Tx)?;
    let Some((key, value)) = head.first() else {
      return Ok(None);
    };
    let key = key.clone();
    let value = value.clone();
    tx.clear(&key);
    tx.add(&ks.key_pending_count(kid), -1);
    let Some(entry) = decode_entry(&value) else {
      fail_corrupt_pending_entry(tx, ctx, "kq", &key, txc, None).await?;
      continue;
    };
    tx.add(&ks.team_pending_count(&entry.o), -1);
    clear_backlog_timeout(tx, ks, ctx.buckets, &entry.i, entry.to);
    return Ok(Some(entry));
  }
  tx.set(&ks.task_key_raise(kid), b"");
  Ok(None)
}

/// Pops the head of a crawl group's pending queue.
pub async fn pop_crawl_pending<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  gid: &str,
  txc: &mut TxContext,
) -> Result<Option<Entry>, Error<T::Error>> {
  let ks = ctx.ks;
  let r = ks.group_pending_range(gid);
  for _ in 0..MAX_CORRUPT_PENDING_SKIPS {
    let head = tx
      .get_range(&r.start, &r.end, Some(1), false)
      .await
      .map_err(Error::Tx)?;
    let Some((key, value)) = head.first() else {
      return Ok(None);
    };
    let key = key.clone();
    let value = value.clone();
    tx.clear(&key);
    tx.add(&ks.group_pending_count(gid), -1);
    let Some(entry) = decode_entry(&value) else {
      fail_corrupt_pending_entry(tx, ctx, "gq", &key, txc, None).await?;
      continue;
    };
    tx.add(&ks.team_pending_count(&entry.o), -1);
    clear_backlog_timeout(tx, ks, ctx.buckets, &entry.i, entry.to);
    return Ok(Some(entry));
  }
  Ok(None)
}

/// Release the slots held by a leaving job and hand them one-for-one to
/// pending work whenever possible. The gate chain is crawl -> key -> team ->
/// ready; a job entering an inner gate keeps the outer slots it already won.
pub async fn release_slots_and_promote<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  entry: &Entry,
  held: Held,
  now: i64,
  txc: &mut TxContext,
) -> Result<(), Error<T::Error>> {
  if entry.f & GATED == 0 {
    return Ok(());
  }
  let ks = ctx.ks;
  let tid = entry.o.as_str();

  let held_key_id = if held.key && entry.f & KEY_GATED != 0 {
    entry.k.as_deref()
  } else {
    None
  };
  let held_group_id = if held.crawl && entry.f & CRAWL_GATED != 0 {
    entry.g.as_deref()
  } else {
    None
  };
  if !held.team && held_key_id.is_none() && held_group_id.is_none() {
    return Ok(());
  }

  // Limit-lowering convergence: if the team is over its limit, don't hand off.
  let mut over_limit = false;
  if held.team {
    if let Some(limit_buf) = tx
      .get(&ks.team_limit(tid), false)
      .await
      .map_err(Error::Tx)?
    {
      let limit = decode_i64(&limit_buf);
      let snap_active = tx
        .get(&ks.team_active(tid), true)
        .await
        .map_err(Error::Tx)?;
      over_limit = decode_i64(snap_active.as_deref().unwrap_or_default()) > limit;
    }
  }

  enum TeamHead {
    None,
    Entry(Entry),
    Consumed,
  }
  let mut team_head = TeamHead::None;
  if held.team && !over_limit {
    if let Some(entry) = pop_team_pending(tx, ctx, tid, txc).await? {
      team_head = TeamHead::Entry(entry);
    }
  }

  // Key slot handoff: promote the key-pending head into the team gate.
  let mut key_handed_off = false;
  if let Some(key_id) = held_key_id {
    let mut key_over_limit = false;
    if let Some(limit_buf) = tx
      .get(&ks.key_limit(key_id), false)
      .await
      .map_err(Error::Tx)?
    {
      let k_limit = decode_i64(&limit_buf);
      let k_active = tx
        .get(&ks.key_active(key_id), true)
        .await
        .map_err(Error::Tx)?;
      key_over_limit = decode_i64(k_active.as_deref().unwrap_or_default()) > k_limit;
    }
    if key_over_limit {
      tx.add(&ks.key_active(key_id), -1);
      key_handed_off = true;
    } else if let Some(key_head) = pop_key_pending(tx, ctx, key_id, txc).await? {
      key_handed_off = true;
      let team_slot_free = held.team && !over_limit && matches!(team_head, TeamHead::None);
      if team_slot_free {
        promote_entry_to_ready(tx, ctx, &key_head, txc)?;
        team_head = TeamHead::Consumed;
      } else if !held.team {
        admit_through_team_gate(tx, ctx, &key_head, txc).await?;
      } else {
        let loc = append_team_pending(tx, ctx, &key_head)?;
        set_status_pending(tx, ks, &key_head.i, loc)?;
      }
    }
  }

  // Crawl slot handoff: promote the crawl-pending head out of the crawl gate.
  let mut crawl_promoted: Option<Entry> = None;
  let mut crawl_delay_seconds = 0.0_f64;
  if let Some(group_id) = held_group_id {
    let g_meta = tx
      .get(&ks.group_meta(group_id), true)
      .await
      .map_err(Error::Tx)?
      .and_then(|buf| decode_group_meta(&buf));
    if let Some(meta) = g_meta
      && meta.s == GroupStatus::Active
    {
      crawl_promoted = pop_crawl_pending(tx, ctx, group_id, txc).await?;
      if crawl_promoted.is_some() {
        crawl_delay_seconds = meta.d.unwrap_or(0.0);
      } else {
        tx.add(&ks.group_crawl_active(group_id), -1);
      }
    } else {
      tx.add(&ks.group_crawl_active(group_id), -1);
    }
  }

  if let Some(j2) = crawl_promoted {
    if crawl_delay_seconds > 0.0 {
      let delay_ms = (crawl_delay_seconds * 1000.0).round();
      let not_before = now.saturating_add(if delay_ms.is_finite() && delay_ms > 0.0 {
        delay_ms as i64
      } else {
        0
      });
      let bucket = i64::from(time_bucket(&j2.i, ctx.buckets));
      tx.set(&ks.delayed(bucket, not_before, &j2.i), &encode(&j2)?);
      set_status_pending(tx, ks, &j2.i, Location::Delay { at: not_before })?;
    } else {
      let j2_key_id = if j2.f & KEY_GATED != 0 {
        j2.k.as_deref()
      } else {
        None
      };
      let mut has_key_slot = j2_key_id.is_none();
      if let Some(j2_key_id) = j2_key_id {
        if held_key_id == Some(j2_key_id) && !key_handed_off {
          key_handed_off = true;
          has_key_slot = true;
        } else {
          let k_limit = tx
            .get(&ks.key_limit(j2_key_id), false)
            .await
            .map_err(Error::Tx)?
            .map(|buf| decode_i64(&buf))
            .unwrap_or(i64::MAX);
          let k_active = tx
            .get(&ks.key_active(j2_key_id), false)
            .await
            .map_err(Error::Tx)?;
          if decode_i64(k_active.as_deref().unwrap_or_default()) < k_limit {
            tx.add(&ks.key_active(j2_key_id), 1);
            has_key_slot = true;
          }
        }
      }
      let team_slot_free = held.team && !over_limit && matches!(team_head, TeamHead::None);
      if !has_key_slot {
        let loc = append_key_pending(tx, ks, &j2, ctx.buckets)?;
        set_status_pending(tx, ks, &j2.i, loc)?;
      } else if team_slot_free {
        promote_entry_to_ready(tx, ctx, &j2, txc)?;
        team_head = TeamHead::Consumed;
      } else if !held.team {
        admit_through_team_gate(tx, ctx, &j2, txc).await?;
      } else {
        let loc = append_team_pending(tx, ctx, &j2)?;
        set_status_pending(tx, ks, &j2.i, loc)?;
      }
    }
  }

  if let Some(key_id) = held_key_id
    && !key_handed_off
  {
    tx.add(&ks.key_active(key_id), -1);
  }

  if held.team {
    match team_head {
      TeamHead::Consumed => {}
      TeamHead::Entry(entry) => promote_entry_to_ready(tx, ctx, &entry, txc)?,
      TeamHead::None => bump_team_active(tx, ks, tid, -1)?,
    }
  }
  Ok(())
}

/// Admit an entry holding no team slot through the team gate. Conflicting read
/// of the team active counter; used on delayed promotion and limit raises.
pub async fn admit_through_team_gate<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  entry: &Entry,
  txc: &mut TxContext,
) -> Result<(), Error<T::Error>> {
  let ks = ctx.ks;
  let limit = tx
    .get(&ks.team_limit(&entry.o), false)
    .await
    .map_err(Error::Tx)?
    .map(|buf| decode_i64(&buf))
    .unwrap_or(i64::MAX);
  let active = tx
    .get(&ks.team_active(&entry.o), false)
    .await
    .map_err(Error::Tx)?;
  if decode_i64(active.as_deref().unwrap_or_default()) < limit {
    bump_team_active(tx, ks, &entry.o, 1)?;
    promote_entry_to_ready(tx, ctx, entry, txc)?;
  } else {
    let loc = append_team_pending(tx, ctx, entry)?;
    set_status_pending(tx, ks, &entry.i, loc)?;
  }
  Ok(())
}

/// Admit an entry holding only its crawl slot through the key gate and then
/// the team gate (delayed promotion wake-up).
pub async fn admit_through_gates<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  entry: &Entry,
  txc: &mut TxContext,
) -> Result<(), Error<T::Error>> {
  let ks = ctx.ks;
  if let Some(key_id) = entry.k.as_deref()
    && entry.f & KEY_GATED != 0
  {
    let k_limit = tx
      .get(&ks.key_limit(key_id), false)
      .await
      .map_err(Error::Tx)?
      .map(|buf| decode_i64(&buf))
      .unwrap_or(i64::MAX);
    let k_active = tx
      .get(&ks.key_active(key_id), false)
      .await
      .map_err(Error::Tx)?;
    if decode_i64(k_active.as_deref().unwrap_or_default()) >= k_limit {
      let loc = append_key_pending(tx, ks, entry, ctx.buckets)?;
      set_status_pending(tx, ks, &entry.i, loc)?;
      return Ok(());
    }
    tx.add(&ks.key_active(key_id), 1);
  }
  admit_through_team_gate(tx, ctx, entry, txc).await
}

pub fn delete_job_records<T: Tx>(tx: &T, ks: Keyspace<'_>, id: &str) {
  let r = ks.job_range(id);
  tx.clear_range(&r.start, &r.end);
}

pub const CORRUPT_PENDING_ENTRY_REASON: &str = "Corrupt pending queue entry";

/// Drop a corrupt pending entry, failing its job and releasing any slots or
/// group accounting it still held.
pub async fn fail_corrupt_pending_entry<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  queue: &str,
  key: &[u8],
  txc: &mut TxContext,
  owner_id: Option<&str>,
) -> Result<(), Error<T::Error>> {
  let ks = ctx.ks;
  let Some(id) = ks.unpack_id(key, 0) else {
    return Ok(());
  };
  let now = crate::tx::now_ms()?;
  let meta = tx
    .get(&ks.job_meta(&id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
  let st = tx
    .get(&ks.job_status(&id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());

  if queue == "kq" || queue == "gq" {
    let resolved_owner = meta
      .as_ref()
      .map(|m| m.o.as_str())
      .filter(|o| !o.is_empty())
      .or(owner_id);
    if let Some(owner) = resolved_owner {
      tx.add(&ks.team_pending_count(owner), -1);
    }
  }

  let Some(st) = st else {
    return Ok(());
  };
  if st.s != Status::Pending {
    return Ok(());
  }
  if let Some(loc) = st.loc.as_ref()
    && loc_kind(loc) != queue
  {
    return Ok(());
  }

  if queue != "dl"
    && let Some(meta) = meta.as_ref()
    && let Some(timeout) = meta.to
  {
    clear_backlog_timeout(tx, ks, ctx.buckets, &id, Some(timeout));
  }

  let failed = JobStatus {
    s: Status::Failed,
    l: None,
    e: None,
    st: st.st,
    fa: Some(now),
    loc: None,
  };
  tx.set(&ks.job_status(&id), &encode(&failed)?);
  tx.set(
    &ks.job_failed_reason(&id),
    CORRUPT_PENDING_ENTRY_REASON.as_bytes(),
  );

  if let Some(meta) = meta {
    if meta.f & firecrawl_queue::nuq_wire::ZDR != 0 {
      let range = ks.job_data_range(&id);
      tx.clear_range(&range.start, &range.end);
    }
    if queue != "gq" && meta.f & GATED != 0 {
      let entry = entry_from_meta(&id, &meta);
      // Boxed to break the async recursion cycle through pop_*_pending and
      // fail_corrupt_pending_entry.
      Box::pin(release_slots_and_promote(
        tx,
        ctx,
        &entry,
        Held {
          team: false,
          key: queue == "tq",
          crawl: true,
        },
        now,
        txc,
      ))
      .await?;
    }
    if let Some(gid) = meta.g.as_deref()
      && meta.f & firecrawl_queue::nuq_wire::GROUP_ACCOUNTED != 0
    {
      let countable = meta.f & firecrawl_queue::nuq_wire::COUNTABLE != 0;
      set_group_job_index(tx, ks, gid, &id, countable, "failed")?;
      if countable {
        bump_group_status_count(tx, ks, gid, "pending", -1);
        bump_group_status_count(tx, ks, gid, "failed", 1);
      }
      tx.add(&ks.group_remaining(gid), -1);
      tx.set(&ks.task_group_finish(gid), b"");
    } else if meta.g.is_none() {
      let bucket = i64::from(time_bucket(&id, ctx.buckets));
      tx.set(
        &ks.job_expiry(bucket, now + FAILED_STANDALONE_RETENTION_MS, &id),
        b"",
      );
    }
  } else {
    let bucket = i64::from(time_bucket(&id, ctx.buckets));
    tx.set(
      &ks.job_expiry(bucket, now + FAILED_STANDALONE_RETENTION_MS, &id),
      b"",
    );
  }
  Ok(())
}

// === Group accounting helpers

pub fn set_group_job_index<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  gid: &str,
  id: &str,
  countable: bool,
  status: &str,
) -> Result<(), Error<T::Error>> {
  let value = GroupJobIndexValue {
    m: if countable { 1 } else { 0 },
    s: status.to_owned(),
  };
  tx.set(&ks.group_job(gid, id), &encode(&value)?);
  Ok(())
}

pub fn bump_group_status_count<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  gid: &str,
  status: &str,
  delta: i64,
) {
  if delta != 0 {
    tx.add(&ks.group_status_count(gid, status), delta);
  }
}

/// Group accounting for a job reaching a terminal state. Must run in the same
/// transaction as the status transition.
#[allow(clippy::too_many_arguments)]
pub async fn terminal_accounting<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  finished_queue: Option<&str>,
  gid: &str,
  id: &str,
  prev_status: &str,
  outcome: &str,
  countable: bool,
  now: i64,
  txc: &mut TxContext,
) -> Result<(), Error<T::Error>> {
  let ks = ctx.ks;
  set_group_job_index(tx, ks, gid, id, countable, outcome)?;
  if countable {
    bump_group_status_count(tx, ks, gid, prev_status, -1);
    bump_group_status_count(tx, ks, gid, outcome, 1);
    if outcome == "completed" {
      let suffix = txc.uv_suffix();
      tx.set_versionstamped_key(&ks.group_done_prefix(gid), id.as_bytes(), &suffix);
    }
  }
  let rem_snap = tx
    .get(&ks.group_remaining(gid), true)
    .await
    .map_err(Error::Tx)?;
  let rem_snap = decode_i64(rem_snap.as_deref().unwrap_or_default());
  tx.set(&ks.task_group_finish(gid), b"");
  if rem_snap <= 5 {
    let rem_real = tx
      .get(&ks.group_remaining(gid), false)
      .await
      .map_err(Error::Tx)?;
    let rem_real = decode_i64(rem_real.as_deref().unwrap_or_default());
    tx.add(&ks.group_remaining(gid), -1);
    if rem_real - 1 <= 0 {
      try_complete_group(tx, ctx, finished_queue, gid, now, txc).await?;
    }
  } else {
    tx.add(&ks.group_remaining(gid), -1);
  }
  Ok(())
}

/// Complete a drained group: flip status, schedule TTL cleanup and emit the
/// crawl-finished job into the finished queue when configured. The normal read
/// of group meta serializes concurrent completers.
pub async fn try_complete_group<T: Tx>(
  tx: &T,
  ctx: OpsCtx<'_>,
  finished_queue: Option<&str>,
  gid: &str,
  now: i64,
  txc: &mut TxContext,
) -> Result<bool, Error<T::Error>> {
  let ks = ctx.ks;
  let meta = tx
    .get(&ks.group_meta(gid), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| decode_group_meta(&buf));
  let Some(meta) = meta else {
    tx.clear(&ks.task_group_finish(gid));
    return Ok(false);
  };
  if meta.s == GroupStatus::Completed {
    tx.clear(&ks.task_group_finish(gid));
    return Ok(false);
  }
  let expires_at = now.saturating_add(meta.t);
  let updated = GroupMeta {
    o: meta.o.clone(),
    c: meta.c,
    t: meta.t,
    s: GroupStatus::Completed,
    m: meta.m,
    d: meta.d,
    x: Some(expires_at),
  };
  tx.set(&ks.group_meta(gid), &encode(&updated)?);
  tx.set(&ks.group_expiry(expires_at, gid), b"");
  tx.clear(&ks.ongoing_group(&meta.o, gid));
  tx.clear(&ks.task_group_finish(gid));

  if let Some(finished_queue) = finished_queue {
    let finished_ks = Keyspace(finished_queue);
    let fid = uuid::Uuid::new_v4().to_string();
    let job_meta = JobMeta {
      c: now,
      p: 0,
      o: meta.o.clone(),
      g: Some(gid.to_owned()),
      k: None,
      f: 0,
      to: None,
      dc: 1,
    };
    tx.set(&finished_ks.job_meta(&fid), &encode(&job_meta)?);
    tx.set(&finished_ks.job_data(&fid, 0), b"{}");
    let entry = Entry {
      i: fid.clone(),
      o: meta.o.clone(),
      g: Some(gid.to_owned()),
      k: None,
      p: 0,
      f: 0,
      c: now,
      to: None,
    };
    let shard = i64::from(time_bucket(&fid, ctx.ready_shards));
    push_ready(tx, finished_ks, shard, &entry, txc)?;
    set_status_queued(tx, finished_ks, &fid, 0)?;
    tx.set(&ks.group_finished_job(gid), fid.as_bytes());
  }
  Ok(true)
}
