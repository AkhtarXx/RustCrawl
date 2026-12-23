//! NuQ FoundationDB queue producers, grouped claims, terminal accounting and
//! reads. Ported from `services/worker/nuq-fdb/queue.ts` (pinned 2d4c814).

use crate::ops::{
  COMPLETED_STANDALONE_RETENTION_MS, FAILED_STANDALONE_RETENTION_MS, Held, OpsCtx,
  append_crawl_pending, append_key_pending, append_team_pending, bump_group_status_count,
  bump_team_active, clear_pending_placement, delete_job_records, encode, entry_from_meta, loc_kind,
  push_ready, release_slots_and_promote, set_group_job_index, set_status_pending,
  set_status_queued, terminal_accounting,
};
use crate::tx::{Error, Tx, TxContext, now_ms};
use firecrawl_queue::nuq_wire::{
  COUNTABLE, CRAWL_GATED, Entry, GATED, GROUP_ACCOUNTED, GroupJobIndexValue, GroupMeta,
  GroupStatus, JobMeta, JobStatus, KEY_GATED, Keyspace, LISTENABLE, Location, Status, ZDR,
  decode_i64, normalize_owner_id, time_bucket,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::num::NonZeroU32;

pub const DATA_CHUNK_BYTES: usize = 90 * 1024;
pub const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
pub const ENQUEUE_BATCH_BYTE_BUDGET: usize = 750 * 1024;
pub const ENQUEUE_SINGLE_JOB_BYTE_LIMIT: usize = 8 * 1024 * 1024;
pub const ENQUEUE_MAX_JOBS_PER_TRANSACTION: usize = 250;
pub const DEFAULT_LEASE_MS: i64 = 90_000;

/// Queue configuration. `team_pending_shards` and `ready_shards` are separate
/// hash rotations like the upstream configuration values.
#[derive(Debug, Clone)]
pub struct QueueConfig {
  pub name: String,
  pub ready_shards: NonZeroU32,
  pub buckets: NonZeroU32,
  pub team_pending_shards: NonZeroU32,
  pub has_groups: bool,
  pub finished_queue: Option<String>,
  pub stores_results_externally: bool,
  pub lease_ms: i64,
}

impl QueueConfig {
  pub fn new(name: &str, ready_shards: NonZeroU32, buckets: NonZeroU32) -> Self {
    Self {
      name: name.to_owned(),
      ready_shards,
      buckets,
      team_pending_shards: ready_shards,
      has_groups: false,
      finished_queue: None,
      stores_results_externally: false,
      lease_ms: DEFAULT_LEASE_MS,
    }
  }
  pub fn ctx(&self) -> OpsCtx<'_> {
    OpsCtx {
      ks: Keyspace(&self.name),
      ready_shards: self.ready_shards,
      buckets: self.buckets,
      team_pending_shards: self.team_pending_shards,
    }
  }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobOptions {
  pub priority: Option<i64>,
  pub listenable: Option<bool>,
  pub owner_id: Option<String>,
  pub group_id: Option<String>,
  pub bypass_gate: Option<bool>,
  /// Backlog timeout in Unix milliseconds (upstream `timesOutAt.getTime()`).
  pub times_out_at_ms: Option<i64>,
  /// Explicit zero-data-retention override. When absent, ZDR is derived from
  /// the payload's `ctx.zeroDataRetention` / `zeroDataRetention` fields.
  pub zero_data_retention: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct KeyGate {
  pub id: String,
  pub limit: i64,
}

#[derive(Debug, Clone)]
pub struct Gate {
  /// `None` means unlimited (self-hosted); all gates are bypassed.
  pub team_limit: Option<i64>,
  pub queue_cap: i64,
  pub key: Option<KeyGate>,
}

impl Gate {
  pub fn unlimited() -> Self {
    Self {
      team_limit: None,
      queue_cap: i64::MAX,
      key: None,
    }
  }
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewJob {
  pub id: String,
  pub data: Value,
  #[serde(default)]
  pub options: JobOptions,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueuedJob {
  pub id: String,
  pub status: String,
  pub created_at_ms: i64,
  pub priority: i64,
  pub owner_id: Option<String>,
  pub group_id: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub backlog_limit: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimedJobView {
  pub id: String,
  pub status: String,
  pub created_at_ms: i64,
  pub priority: i64,
  pub data: Value,
  pub lock: String,
  pub lease_expires_at_ms: i64,
  pub owner_id: Option<String>,
  pub group_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobView {
  pub id: String,
  pub status: String,
  pub created_at_ms: i64,
  pub priority: i64,
  pub data: Option<Value>,
  pub finished_at_ms: Option<i64>,
  pub returnvalue: Option<Value>,
  pub failed_reason: Option<String>,
  pub lock: Option<String>,
  pub lease_expires_at_ms: Option<i64>,
  pub owner_id: Option<String>,
  pub group_id: Option<String>,
  pub payload_chunks: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GroupNumericStats {
  pub queued: i64,
  pub active: i64,
  pub completed: i64,
  pub failed: i64,
  pub backlog: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricCounts {
  pub queued: i64,
  pub active: i64,
  pub completed: i64,
  pub failed: i64,
  pub backlog: i64,
}

/// A prepared job with its encoded payload and chunking.
#[derive(Debug, Clone)]
pub struct PreparedJob {
  pub input: NewJob,
  pub data_chunks: Vec<Vec<u8>>,
  pub estimated_bytes: usize,
}

pub fn stored_zdr(data: &Value) -> bool {
  if let Some(value) = data
    .get("ctx")
    .and_then(|ctx| ctx.get("zeroDataRetention"))
    .and_then(Value::as_bool)
  {
    return value;
  }
  data
    .get("zeroDataRetention")
    .and_then(Value::as_bool)
    .unwrap_or(false)
}

pub fn is_single_urls(data: &Value) -> bool {
  data.get("mode").and_then(Value::as_str) == Some("single_urls")
}

fn chunk_data(buf: &[u8]) -> Vec<Vec<u8>> {
  if buf.is_empty() {
    return vec![Vec::new()];
  }
  buf.chunks(DATA_CHUNK_BYTES).map(<[u8]>::to_vec).collect()
}

fn encoded_len<T: Serialize>(value: &T) -> usize {
  serde_json::to_vec(value).map(|b| b.len()).unwrap_or(0)
}

/// Conservative estimate of affected bytes used to split enqueue batches.
fn estimate_affected_bytes(
  ks: Keyspace<'_>,
  job: &NewJob,
  owner: Option<&str>,
  key_id: Option<&str>,
  chunks: &[Vec<u8>],
  now: i64,
) -> usize {
  let priority = job.options.priority.unwrap_or(0);
  let gid = job.options.group_id.as_deref();
  let owner = owner.unwrap_or("");
  let entry = Entry {
    i: job.id.clone(),
    o: owner.to_owned(),
    g: gid.map(str::to_owned),
    k: key_id.map(str::to_owned),
    p: priority,
    f: GATED | CRAWL_GATED | KEY_GATED | LISTENABLE | ZDR | COUNTABLE | GROUP_ACCOUNTED,
    c: now,
    to: job.options.times_out_at_ms,
  };
  let meta = JobMeta {
    c: now,
    p: priority,
    o: owner.to_owned(),
    g: gid.map(str::to_owned),
    k: key_id.map(str::to_owned),
    f: entry.f,
    to: entry.to,
    dc: u32::try_from(chunks.len()).unwrap_or(u32::MAX),
  };
  let mut bytes = ks.job_meta(&job.id).len()
    + encoded_len(&meta)
    + ks.job_status(&job.id).len()
    + r#"{"s":"pending","st":0}"#.len()
    + ks.ready_prefix(0, priority).len()
    + encoded_len(&entry)
    + ks.ready_shard_count(0).len()
    + 8;
  for (i, chunk) in chunks.iter().enumerate() {
    bytes += ks.job_data(&job.id, i as i64).len() + chunk.len();
  }
  if !owner.is_empty() {
    bytes += ks.team_limit(owner).len()
      + 8
      + ks.team_active(owner).len()
      + 8
      + ks.team_active_index(owner).len()
      + 8
      + ks.team_pending_count(owner).len()
      + 8
      + ks.team_shard_count(owner, 0).len()
      + 8
      + ks.team_pending_key(owner, 0, priority, now, &job.id).len()
      + encoded_len(&entry);
  }
  if let Some(key_id) = key_id {
    bytes += ks.key_limit(key_id).len()
      + 8
      + ks.key_active(key_id).len()
      + 8
      + ks.key_pending_count(key_id).len()
      + 8
      + ks.key_pending_key(key_id, priority, now, &job.id).len()
      + encoded_len(&entry);
  }
  if let Some(gid) = gid {
    bytes += ks.group_meta(gid).len()
      + ks.group_remaining(gid).len()
      + 8
      + ks.group_crawl_active(gid).len()
      + 8
      + ks.group_status_count(gid, "pending").len()
      + 8
      + ks.group_pending_count(gid).len()
      + 8
      + ks.group_pending_key(gid, priority, now, &job.id).len()
      + encoded_len(&entry)
      + ks.group_job(gid, &job.id).len()
      + r#"{"m":1,"s":"pending"}"#.len();
  }
  if let Some(timeout) = entry.to {
    bytes += ks.backlog_timeout(0, timeout, &job.id).len();
  }
  bytes.saturating_add(4096)
}

/// Normalize the owner across a batch and prepare payload chunks.
pub fn prepare_jobs(
  config: &QueueConfig,
  jobs: &[NewJob],
  key_id: Option<&str>,
  now: i64,
) -> Result<(Option<String>, Vec<PreparedJob>), Error<std::convert::Infallible>> {
  if config.name.is_empty() || config.name.len() > 255 {
    return Err(Error::InvalidKey);
  }
  if jobs.is_empty() {
    return Ok((None, Vec::new()));
  }
  let owner = jobs
    .first()
    .and_then(|job| job.options.owner_id.as_deref())
    .map(normalize_owner_id);
  let mut prepared = Vec::with_capacity(jobs.len());
  let ks = Keyspace(&config.name);
  for job in jobs {
    if job.id.is_empty() || job.id.len() > 1024 {
      return Err(Error::InvalidKey);
    }
    let job_owner = job.options.owner_id.as_deref().map(normalize_owner_id);
    if job_owner != owner {
      return Err(Error::MixedOwners);
    }
    if job
      .options
      .group_id
      .as_deref()
      .is_some_and(|g| g.is_empty() || g.len() > 1024)
    {
      return Err(Error::InvalidKey);
    }
    let data_buf = serde_json::to_vec(&job.data).map_err(Error::InvalidRecord)?;
    let chunks = chunk_data(&data_buf);
    let estimated_bytes = estimate_affected_bytes(ks, job, owner.as_deref(), key_id, &chunks, now);
    prepared.push(PreparedJob {
      input: job.clone(),
      data_chunks: chunks,
      estimated_bytes,
    });
  }
  Ok((owner, prepared))
}

/// Split prepared jobs into transaction-sized batches matching the upstream
/// byte budget and per-transaction job cap.
pub fn split_batches(
  prepared: Vec<PreparedJob>,
) -> Result<Vec<Vec<PreparedJob>>, Error<std::convert::Infallible>> {
  let mut batches = Vec::new();
  let mut batch: Vec<PreparedJob> = Vec::new();
  let mut batch_bytes = 0usize;
  for job in prepared {
    if job.estimated_bytes > ENQUEUE_SINGLE_JOB_BYTE_LIMIT {
      return Err(Error::PayloadTooLarge);
    }
    if !batch.is_empty()
      && (batch_bytes.saturating_add(job.estimated_bytes) > ENQUEUE_BATCH_BYTE_BUDGET
        || batch.len() >= ENQUEUE_MAX_JOBS_PER_TRANSACTION)
    {
      batches.push(std::mem::take(&mut batch));
      batch_bytes = 0;
    }
    batch_bytes = batch_bytes.saturating_add(job.estimated_bytes);
    batch.push(job);
  }
  if !batch.is_empty() {
    batches.push(batch);
  }
  Ok(batches)
}

fn map_get<V: Copy>(map: &[(String, V)], key: &str) -> Option<V> {
  map.iter().find(|(k, _)| k == key).map(|(_, value)| *value)
}

fn map_set<V>(map: &mut Vec<(String, V)>, key: &str, value: V) {
  if let Some((_, existing)) = map.iter_mut().find(|(k, _)| k == key) {
    *existing = value;
  } else {
    map.push((key.to_owned(), value));
  }
}

fn bump_map(map: &mut Vec<(String, i64)>, key: &str, delta: i64) {
  if let Some((_, existing)) = map.iter_mut().find(|(k, _)| k == key) {
    *existing += delta;
  } else {
    map.push((key.to_owned(), delta));
  }
}

/// Validate every chunk of a multi-chunk atomic enqueue before any chunk is
/// written: duplicate/incomplete ids across the whole batch (not just within
/// one chunk) and the team queue cap for the whole batch. Deterministic
/// rejections therefore leave no jobs or counters behind.
pub async fn preflight_enqueue_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  batches: &[Vec<PreparedJob>],
  owner_id: Option<&str>,
  gate: &Gate,
) -> Result<(), Error<T::Error>> {
  let ks = Keyspace(&config.name);
  let mut seen = std::collections::BTreeSet::new();
  let mut total: i64 = 0;
  for batch in batches {
    for job in batch {
      let id = job.input.id.as_str();
      if !seen.insert(id) {
        return Err(Error::DuplicateJob(id.to_owned()));
      }
      let meta = tx.get(&ks.job_meta(id), false).await.map_err(Error::Tx)?;
      let status = tx.get(&ks.job_status(id), false).await.map_err(Error::Tx)?;
      match (meta, status) {
        (None, None) => {}
        (Some(_), Some(_)) => return Err(Error::DuplicateJob(id.to_owned())),
        _ => return Err(Error::IncompleteJob),
      }
      total = total.saturating_add(1);
    }
  }
  if gate.team_limit.is_some()
    && let Some(owner) = owner_id
  {
    let pend_buf = tx
      .get(&ks.team_pending_count(owner), true)
      .await
      .map_err(Error::Tx)?;
    let pend = decode_i64(pend_buf.as_deref().unwrap_or_default());
    if pend.saturating_add(total) > gate.queue_cap {
      return Err(Error::QueueFull {
        pending: pend,
        cap: gate.queue_cap,
      });
    }
  }
  Ok(())
}

/// Enqueue one transaction-sized batch with owner, key and crawl gates.
pub async fn add_jobs_batch_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  batch: &[PreparedJob],
  owner_id: Option<&str>,
  gate: &Gate,
  now: i64,
) -> Result<Vec<EnqueuedJob>, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();

  // Duplicate ids are rejected before any mutation so the whole batch is
  // all-or-nothing (including on non-transactional test doubles): an existing
  // id must never overwrite job records or double-count group counters.
  let mut seen = std::collections::BTreeSet::new();
  for job in batch {
    if !seen.insert(job.input.id.as_str()) {
      return Err(Error::DuplicateJob(job.input.id.clone()));
    }
    let meta = tx
      .get(&ks.job_meta(&job.input.id), false)
      .await
      .map_err(Error::Tx)?;
    let status = tx
      .get(&ks.job_status(&job.input.id), false)
      .await
      .map_err(Error::Tx)?;
    match (meta, status) {
      (None, None) => {}
      (Some(_), Some(_)) => return Err(Error::DuplicateJob(job.input.id.clone())),
      _ => return Err(Error::IncompleteJob),
    }
  }

  let team_limit = gate.team_limit;
  let key_gate = if team_limit.is_some() {
    gate.key.as_ref()
  } else {
    None
  };

  let mut free = i64::MAX;
  if let Some(team_limit) = team_limit
    && let Some(owner) = owner_id
  {
    let stored_buf = tx
      .get(&ks.team_limit(owner), false)
      .await
      .map_err(Error::Tx)?;
    let stored = stored_buf.as_deref().map(decode_i64);
    if stored != Some(team_limit) {
      tx.set(&ks.team_limit(owner), &team_limit.to_le_bytes());
      if let Some(stored) = stored
        && team_limit > stored
      {
        tx.set(&ks.task_team_raise(owner), b"");
      }
    }
    let pend_buf = tx
      .get(&ks.team_pending_count(owner), true)
      .await
      .map_err(Error::Tx)?;
    let pend = decode_i64(pend_buf.as_deref().unwrap_or_default());
    let jobs_len = i64::try_from(batch.len()).unwrap_or(i64::MAX);
    if pend.saturating_add(jobs_len) > gate.queue_cap {
      return Err(Error::QueueFull {
        pending: pend,
        cap: gate.queue_cap,
      });
    }
    let active_buf = if team_limit >= 256 {
      tx.get(&ks.team_active(owner), true)
        .await
        .map_err(Error::Tx)?
    } else {
      tx.get(&ks.team_active(owner), false)
        .await
        .map_err(Error::Tx)?
    };
    let active = decode_i64(active_buf.as_deref().unwrap_or_default());
    free = team_limit.saturating_sub(active).max(0);
  }

  let mut key_free = i64::MAX;
  let key_id = key_gate.map(|k| k.id.as_str());
  if let Some(key_gate) = key_gate {
    let stored_buf = tx
      .get(&ks.key_limit(&key_gate.id), false)
      .await
      .map_err(Error::Tx)?;
    let stored = stored_buf.as_deref().map(decode_i64);
    if stored != Some(key_gate.limit) {
      tx.set(&ks.key_limit(&key_gate.id), &key_gate.limit.to_le_bytes());
      if let Some(stored) = stored
        && key_gate.limit > stored
      {
        tx.set(&ks.task_key_raise(&key_gate.id), b"");
      }
    }
    let k_active = tx
      .get(&ks.key_active(&key_gate.id), false)
      .await
      .map_err(Error::Tx)?;
    let k_active = decode_i64(k_active.as_deref().unwrap_or_default());
    key_free = key_gate.limit.saturating_sub(k_active).max(0);
  }

  let mut group_metas: Vec<(String, Option<GroupMeta>)> = Vec::new();
  let mut crawl_free: Vec<(String, f64)> = Vec::new();
  let mut crawl_limits: Vec<(String, f64)> = Vec::new();
  if config.has_groups {
    for job in batch {
      let Some(gid) = job.input.options.group_id.as_deref() else {
        continue;
      };
      if group_metas.iter().any(|(id, _)| id == gid) {
        continue;
      }
      let meta = tx
        .get(&ks.group_meta(gid), false)
        .await
        .map_err(Error::Tx)?
        .and_then(|buf| serde_json::from_slice::<GroupMeta>(&buf).ok());
      let live = matches!(&meta, Some(m) if m.s == GroupStatus::Active);
      if live && team_limit.is_some() {
        let g_meta = meta.as_ref();
        let eff_m = g_meta.and_then(|m| {
          if m.d.unwrap_or(0.0) > 0.0 {
            Some(1.0)
          } else {
            m.m
          }
        });
        if let Some(eff_m) = eff_m {
          let cact = tx
            .get(&ks.group_crawl_active(gid), false)
            .await
            .map_err(Error::Tx)?;
          let cact = decode_i64(cact.as_deref().unwrap_or_default()) as f64;
          map_set(&mut crawl_free, gid, eff_m - cact);
          map_set(&mut crawl_limits, gid, eff_m);
        }
      }
      group_metas.push((gid.to_owned(), meta));
    }
  }

  let mut out = Vec::with_capacity(batch.len());
  let mut granted: i64 = 0;
  let mut key_granted: i64 = 0;
  let mut crawl_acquired: Vec<(String, i64)> = Vec::new();

  for job in batch {
    let gid = job.input.options.group_id.clone();
    let g_meta = gid.as_deref().and_then(|g| {
      group_metas
        .iter()
        .find(|(id, _)| id == g)
        .and_then(|(_, meta)| meta.clone())
    });
    let group_live = matches!(&g_meta, Some(m) if m.s == GroupStatus::Active);
    let gated = team_limit.is_some() && !job.input.options.bypass_gate.unwrap_or(false);
    let group_crawl_free = if gated && group_live {
      gid.as_deref().and_then(|g| map_get(&crawl_free, g))
    } else {
      None
    };
    let crawl_gated = group_crawl_free.is_some();
    let key_gated = gated && key_id.is_some();
    let countable = config.has_groups && group_live && is_single_urls(&job.input.data);
    let mut flags = 0u8;
    if gated {
      flags |= GATED;
    }
    if crawl_gated {
      flags |= CRAWL_GATED;
    }
    if key_gated {
      flags |= KEY_GATED;
    }
    if job.input.options.listenable.unwrap_or(false) {
      flags |= LISTENABLE;
    }
    if job
      .input
      .options
      .zero_data_retention
      .unwrap_or_else(|| stored_zdr(&job.input.data))
    {
      flags |= ZDR;
    }
    if countable {
      flags |= COUNTABLE;
    }
    if group_live {
      flags |= GROUP_ACCOUNTED;
    }
    let times_out_at = if gated {
      job.input.options.times_out_at_ms
    } else {
      None
    };
    let entry = Entry {
      i: job.input.id.clone(),
      o: owner_id.unwrap_or("").to_owned(),
      g: gid.clone(),
      k: if key_gated {
        key_id.map(str::to_owned)
      } else {
        None
      },
      p: job.input.options.priority.unwrap_or(0),
      f: flags,
      c: now,
      to: times_out_at,
    };
    let meta = JobMeta {
      c: now,
      p: entry.p,
      o: entry.o.clone(),
      g: gid.clone(),
      k: entry.k.clone(),
      f: flags,
      to: times_out_at,
      dc: u32::try_from(job.data_chunks.len()).unwrap_or(u32::MAX),
    };
    tx.set(&ks.job_meta(&entry.i), &encode(&meta)?);
    for (ci, chunk) in job.data_chunks.iter().enumerate() {
      tx.set(&ks.job_data(&entry.i, ci as i64), chunk);
    }

    let mut placed_status = "queued";
    let mut backlog_limit: Option<f64> = None;
    if !gated {
      let shard = i64::from(time_bucket(&entry.i, config.ready_shards));
      push_ready(tx, ks, shard, &entry, &mut txc)?;
      set_status_queued(tx, ks, &entry.i, 0)?;
    } else if crawl_gated && group_crawl_free.unwrap_or(0.0) <= 0.0 {
      let loc = append_crawl_pending(tx, ks, &entry, config.buckets)?;
      set_status_pending(tx, ks, &entry.i, loc)?;
      placed_status = "pending";
      backlog_limit = gid.as_deref().and_then(|g| map_get(&crawl_limits, g));
    } else if key_gated && key_free <= 0 {
      if crawl_gated && let Some(g) = gid.as_deref() {
        map_set(&mut crawl_free, g, group_crawl_free.unwrap_or(0.0) - 1.0);
        bump_map(&mut crawl_acquired, g, 1);
      }
      let loc = append_key_pending(tx, ks, &entry, config.buckets)?;
      set_status_pending(tx, ks, &entry.i, loc)?;
      placed_status = "pending";
      backlog_limit = key_gate.map(|k| k.limit as f64);
    } else {
      if crawl_gated && let Some(g) = gid.as_deref() {
        map_set(&mut crawl_free, g, group_crawl_free.unwrap_or(0.0) - 1.0);
        bump_map(&mut crawl_acquired, g, 1);
      }
      if key_gated {
        key_free -= 1;
        key_granted += 1;
      }
      if free > 0 {
        free -= 1;
        granted += 1;
        let shard = i64::from(time_bucket(&entry.i, config.ready_shards));
        push_ready(tx, ks, shard, &entry, &mut txc)?;
        set_status_queued(tx, ks, &entry.i, 0)?;
      } else {
        let loc = append_team_pending(tx, ctx, &entry)?;
        set_status_pending(tx, ks, &entry.i, loc)?;
        placed_status = "pending";
        backlog_limit = team_limit.map(|l| l as f64);
      }
    }

    if group_live && let Some(g) = gid.as_deref() {
      tx.add(&ks.group_remaining(g), 1);
      set_group_job_index(tx, ks, g, &entry.i, countable, placed_status)?;
      if countable {
        bump_group_status_count(tx, ks, g, placed_status, 1);
      }
    }
    out.push(EnqueuedJob {
      id: entry.i.clone(),
      status: if placed_status == "pending" {
        "backlog".to_owned()
      } else {
        "queued".to_owned()
      },
      created_at_ms: now,
      priority: entry.p,
      owner_id: if entry.o.is_empty() {
        None
      } else {
        Some(entry.o.clone())
      },
      group_id: gid,
      backlog_limit,
    });
  }

  if granted > 0
    && let Some(owner) = owner_id
  {
    bump_team_active(tx, ks, owner, granted)?;
  }
  if key_granted > 0
    && let Some(key_id) = key_id
  {
    tx.add(&ks.key_active(key_id), key_granted);
  }
  for (gid, n) in crawl_acquired {
    tx.add(&ks.group_crawl_active(&gid), n);
  }
  Ok(out)
}

/// Outcome of rolling back the jobs written by committed chunks of a failed
/// atomic enqueue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackOutcome {
  /// Every listed job was absent or fully removed.
  Complete,
  /// These jobs had already reached a terminal state (or were already
  /// cancelled) before rollback reached them, so their terminal accounting and
  /// any `crawl_finished` side effects were left untouched.
  Terminal(Vec<String>),
}

/// Hard-delete freshly enqueued jobs and reverse every counter, slot and group
/// accounting entry their enqueue added. Unlike `remove_job_core` (which
/// leaves a cancelled tombstone and a ready-shard entry for queued jobs), this
/// is the compensating transaction for a failed multi-chunk enqueue: after it
/// commits, the listed ids are absent from job records, ready shards, pending
/// queues and group counters, so they can be retried immediately.
///
/// Jobs that already reached a terminal state are reported in
/// [`RollbackOutcome::Terminal`] instead of being mutated: their completion or
/// failure may already have completed a group or emitted a `crawl_finished`
/// job, which cannot be undone safely. Team/key limit configuration keys and
/// raise tasks written by the committed chunks are left as configuration
/// state, not job state.
pub async fn rollback_enqueued_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  ids: &[String],
  now: i64,
) -> Result<RollbackOutcome, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let mut terminal = Vec::new();
  for id in ids {
    let status_buf = tx.get(&ks.job_status(id), false).await.map_err(Error::Tx)?;
    let meta_buf = tx.get(&ks.job_meta(id), false).await.map_err(Error::Tx)?;
    let (Some(status_buf), Some(meta_buf)) = (status_buf, meta_buf) else {
      delete_job_records(tx, ks, id);
      continue;
    };
    let (Ok(st), Ok(meta)) = (
      serde_json::from_slice::<JobStatus>(&status_buf),
      serde_json::from_slice::<JobMeta>(&meta_buf),
    ) else {
      delete_job_records(tx, ks, id);
      continue;
    };
    let entry = entry_from_meta(id, &meta);
    let countable = meta.f & COUNTABLE != 0;
    let accounted_gid = if meta.f & GROUP_ACCOUNTED != 0 && config.has_groups {
      meta.g.as_deref()
    } else {
      None
    };
    match st.s {
      Status::Pending => {
        if let Some(loc) = st.loc.as_ref() {
          clear_pending_placement(tx, ctx, id, &meta, loc)?;
          // Key-pending and delayed jobs hold a crawl slot; team-pending jobs
          // hold a key slot on top. Group-pending jobs hold no slot yet.
          if !matches!(loc, Location::Group { .. }) {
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
        }
        if let Some(gid) = accounted_gid {
          tx.clear(&ks.group_job(gid, id));
          tx.add(&ks.group_remaining(gid), -1);
          if countable {
            bump_group_status_count(tx, ks, gid, "pending", -1);
          }
        }
        delete_job_records(tx, ks, id);
      }
      Status::Queued | Status::Active => {
        let status_name = st.s.as_str();
        if st.s == Status::Queued {
          // The ready entry uses a versionstamped key, so locate it by id in
          // the job's shard/priority range.
          let shard = i64::from(time_bucket(id, config.ready_shards));
          let range = ks.ready_priority_range(shard, meta.p);
          let rows = tx
            .get_range(&range.start, &range.end, None, false)
            .await
            .map_err(Error::Tx)?;
          let mut removed: i64 = 0;
          for (key, value) in rows {
            let matches =
              serde_json::from_slice::<Entry>(&value).is_ok_and(|ready_entry| ready_entry.i == *id);
            if matches {
              tx.clear(&key);
              removed += 1;
            }
          }
          if removed > 0 {
            tx.add(&ks.ready_shard_count(shard), -removed);
          }
        } else if let Some(exp) = st.e {
          let bucket = i64::from(time_bucket(id, config.buckets));
          tx.clear(&ks.lease(bucket, exp, id));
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
        if let Some(gid) = accounted_gid {
          tx.clear(&ks.group_job(gid, id));
          tx.add(&ks.group_remaining(gid), -1);
          if countable {
            bump_group_status_count(tx, ks, gid, status_name, -1);
          }
        }
        delete_job_records(tx, ks, id);
      }
      Status::Completed | Status::Failed | Status::Cancelled => {
        terminal.push(id.clone());
      }
    }
  }
  if terminal.is_empty() {
    Ok(RollbackOutcome::Complete)
  } else {
    Ok(RollbackOutcome::Terminal(terminal))
  }
}

/// Number of times a failed multi-chunk enqueue retries each rollback
/// transaction before reporting the ids as remaining.
pub const ENQUEUE_ROLLBACK_ATTEMPTS: usize = 5;

/// Failure of an atomic batch enqueue.
#[derive(Debug)]
pub enum AtomicEnqueueError<E> {
  /// Deterministic preparation/validation error before any transaction ran.
  Prepare(Error<std::convert::Infallible>),
  /// A chunk transaction failed; all earlier chunks were rolled back.
  Enqueue(E),
  /// A chunk transaction failed and rollback could not remove every earlier
  /// job (terminal race or exhausted rollback attempts). `remaining` lists the
  /// ids that may still be published.
  RollbackIncomplete { cause: E, remaining: Vec<String> },
}

impl<E: std::fmt::Display> std::fmt::Display for AtomicEnqueueError<E> {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Prepare(error) => write!(formatter, "{error}"),
      Self::Enqueue(error) => write!(formatter, "{error}"),
      Self::RollbackIncomplete { cause, remaining } => write!(
        formatter,
        "NuQ batch enqueue failed ({cause}) and rollback did not complete for {} job(s)",
        remaining.len()
      ),
    }
  }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for AtomicEnqueueError<E> {}

/// Transaction driver used by [`add_jobs_atomic_core`]. Each method must run
/// its core operation in one FoundationDB transaction (all-or-nothing, with
/// the adapter's normal conflict retries); `rollback_chunk` must be idempotent
/// because the orchestrator retries it.
pub trait AtomicEnqueueRunner {
  type Error;
  async fn preflight(
    &mut self,
    config: &QueueConfig,
    batches: &[Vec<PreparedJob>],
    owner: Option<&str>,
    gate: &Gate,
  ) -> Result<(), Self::Error>;
  async fn enqueue_chunk(
    &mut self,
    config: &QueueConfig,
    batch: &[PreparedJob],
    owner: Option<&str>,
    gate: &Gate,
    now: i64,
  ) -> Result<Vec<EnqueuedJob>, Self::Error>;
  async fn rollback_chunk(
    &mut self,
    config: &QueueConfig,
    ids: &[String],
    now: i64,
  ) -> Result<RollbackOutcome, Self::Error>;
}

async fn rollback_committed_chunks<R: AtomicEnqueueRunner>(
  runner: &mut R,
  config: &QueueConfig,
  committed: &[Vec<String>],
  now: i64,
) -> Vec<String> {
  let mut remaining = Vec::new();
  for ids in committed.iter().rev() {
    if ids.is_empty() {
      continue;
    }
    let mut pending = ids.clone();
    for _ in 0..ENQUEUE_ROLLBACK_ATTEMPTS {
      match runner.rollback_chunk(config, &pending, now).await {
        Ok(RollbackOutcome::Complete) => {
          pending.clear();
          break;
        }
        Ok(RollbackOutcome::Terminal(terminal)) => {
          remaining.extend(terminal);
          pending.clear();
          break;
        }
        Err(_) => {}
      }
    }
    if !pending.is_empty() {
      remaining.extend(pending);
    }
  }
  remaining
}

/// Prepare, preflight and enqueue jobs with all-or-nothing semantics per
/// transaction-sized batch and converging rollback across oversized batches:
///
/// - One `split_batches` chunk runs in a single transaction (duplicate, queue
///   cap or transaction failure publishes nothing).
/// - Larger batches first run [`preflight_enqueue_core`] in one read-only
///   transaction over every chunk, so duplicate/incomplete ids and queue-cap
///   rejections write nothing at all.
/// - Each chunk then commits in its own transaction. If a later chunk fails
///   (transient transaction error, deadline, or a race with another producer),
///   every committed chunk is rolled back in reverse order with
///   [`rollback_enqueued_core`], retried up to [`ENQUEUE_ROLLBACK_ATTEMPTS`]
///   times per chunk. Jobs a worker already finalized in the gap are reported
///   as `RollbackIncomplete` instead of being silently mutated.
pub async fn add_jobs_atomic_core<R: AtomicEnqueueRunner>(
  runner: &mut R,
  config: &QueueConfig,
  jobs: &[NewJob],
  gate: &Gate,
  now: i64,
) -> Result<Vec<EnqueuedJob>, AtomicEnqueueError<R::Error>> {
  let key_id = if gate.team_limit.is_some() {
    gate.key.as_ref().map(|k| k.id.as_str())
  } else {
    None
  };
  let (owner, prepared) =
    prepare_jobs(config, jobs, key_id, now).map_err(AtomicEnqueueError::Prepare)?;
  let batches = split_batches(prepared).map_err(AtomicEnqueueError::Prepare)?;
  if batches.is_empty() {
    return Ok(Vec::new());
  }
  if batches.len() > 1 {
    runner
      .preflight(config, &batches, owner.as_deref(), gate)
      .await
      .map_err(AtomicEnqueueError::Enqueue)?;
  }
  let mut out = Vec::with_capacity(jobs.len());
  let mut committed: Vec<Vec<String>> = Vec::new();
  for batch in &batches {
    match runner
      .enqueue_chunk(config, batch, owner.as_deref(), gate, now)
      .await
    {
      Ok(results) => {
        committed.push(results.iter().map(|job| job.id.clone()).collect());
        out.extend(results);
      }
      Err(cause) => {
        let remaining = rollback_committed_chunks(runner, config, &committed, now).await;
        return if remaining.is_empty() {
          Err(AtomicEnqueueError::Enqueue(cause))
        } else {
          Err(AtomicEnqueueError::RollbackIncomplete { cause, remaining })
        };
      }
    }
  }
  Ok(out)
}

/// Result of a single ready-shard take attempt.
#[derive(Debug)]
pub enum TakeOutcome {
  Empty,
  Dropped,
  Job(Box<ClaimedJobView>),
}

fn truncate_utf8(value: &str, max: usize) -> &str {
  let mut limit = value.len().min(max);
  while !value.is_char_boundary(limit) {
    limit -= 1;
  }
  value.get(..limit).unwrap_or("")
}

/// Take the head of one ready shard. Corrupt entries are failed and dropped,
/// cancelled-group entries are lazily diverted, and valid entries become active
/// with a fresh lease token.
pub async fn take_from_shard_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  shard: i64,
  lock: &str,
  now: i64,
) -> Result<TakeOutcome, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let range = ks.ready_shard_range(shard);
  let head = tx
    .get_range(&range.start, &range.end, Some(1), false)
    .await
    .map_err(Error::Tx)?;
  let Some((key, value)) = head.first() else {
    return Ok(TakeOutcome::Empty);
  };
  let key = key.clone();
  let value = value.clone();
  tx.clear(&key);
  tx.add(&ks.ready_shard_count(shard), -1);
  let entry: Option<Entry> = serde_json::from_slice(&value).ok();
  let Some(entry) = entry else {
    // Corrupt ready entry: recover the job ID if possible and fail it.
    let recovered: Option<String> = serde_json::from_slice::<Value>(&value)
      .ok()
      .and_then(|v| v.get("i").and_then(Value::as_str).map(str::to_owned))
      .filter(|id| !id.is_empty());
    if let Some(id) = recovered {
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
      if let Some(st) = st
        && st.s == Status::Queued
      {
        let failed = JobStatus {
          s: Status::Failed,
          l: None,
          e: None,
          st: st.st,
          fa: Some(now),
          loc: None,
        };
        tx.set(&ks.job_status(&id), &encode(&failed)?);
        tx.set(&ks.job_failed_reason(&id), b"Corrupt ready queue entry");
        if let Some(meta) = meta {
          if meta.f & ZDR != 0 || (config.stores_results_externally && meta.g.is_none()) {
            let r = ks.job_data_range(&id);
            tx.clear_range(&r.start, &r.end);
          }
          if let Some(gid) = meta.g.as_deref()
            && meta.f & GROUP_ACCOUNTED != 0
            && config.has_groups
          {
            terminal_accounting(
              tx,
              ctx,
              config.finished_queue.as_deref(),
              gid,
              &id,
              "queued",
              "failed",
              meta.f & COUNTABLE != 0,
              now,
              &mut txc,
            )
            .await?;
          }
          let reconstructed = entry_from_meta(&id, &meta);
          release_slots_and_promote(
            tx,
            ctx,
            &reconstructed,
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
            let bucket = i64::from(time_bucket(&id, config.buckets));
            tx.set(
              &ks.job_expiry(bucket, now + FAILED_STANDALONE_RETENTION_MS, &id),
              b"",
            );
          }
        } else {
          let bucket = i64::from(time_bucket(&id, config.buckets));
          tx.set(
            &ks.job_expiry(bucket, now + FAILED_STANDALONE_RETENTION_MS, &id),
            b"",
          );
        }
      }
    }
    return Ok(TakeOutcome::Dropped);
  };

  let st = tx
    .get(&ks.job_status(&entry.i), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
  let Some(st) = st else {
    return Ok(TakeOutcome::Dropped);
  };
  if st.s != Status::Queued {
    // tombstone (removed job) -- slots were released by the remover
    return Ok(TakeOutcome::Dropped);
  }

  if let Some(gid) = entry.g.as_deref()
    && config.has_groups
  {
    let g_meta = tx
      .get(&ks.group_meta(gid), true)
      .await
      .map_err(Error::Tx)?
      .and_then(|buf| serde_json::from_slice::<GroupMeta>(&buf).ok());
    if let Some(g_meta) = g_meta
      && g_meta.s == GroupStatus::Cancelled
    {
      // lazy cancellation: this job dies at take time
      if entry.f & GROUP_ACCOUNTED != 0 {
        let gj = tx
          .get(&ks.group_job(gid, &entry.i), false)
          .await
          .map_err(Error::Tx)?;
        if gj.is_some() {
          tx.clear(&ks.group_job(gid, &entry.i));
          tx.add(&ks.group_remaining(gid), -1);
          if entry.f & COUNTABLE != 0 {
            bump_group_status_count(tx, ks, gid, "queued", -1);
          }
          tx.set(&ks.task_group_finish(gid), b"");
        }
      }
      delete_job_records(tx, ks, &entry.i);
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
      return Ok(TakeOutcome::Dropped);
    }
  }

  let meta = tx
    .get(&ks.job_meta(&entry.i), true)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
  let Some(meta) = meta else {
    return Ok(TakeOutcome::Dropped);
  };

  let data_range = ks.job_data_range(&entry.i);
  let data_parts = tx
    .get_range(&data_range.start, &data_range.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let mut data_bytes = Vec::new();
  for (_, value) in &data_parts {
    data_bytes.extend_from_slice(value);
  }
  let parsed = if data_parts.is_empty() {
    Err("Missing FDB job data payload".to_owned())
  } else {
    serde_json::from_slice::<Value>(&data_bytes).map_err(|error| error.to_string())
  };
  let data = match parsed {
    Ok(data) => data,
    Err(failed_reason) => {
      tx.clear_range(&data_range.start, &data_range.end);
      let failed = JobStatus {
        s: Status::Failed,
        l: None,
        e: None,
        st: st.st,
        fa: Some(now),
        loc: None,
      };
      tx.set(&ks.job_status(&entry.i), &encode(&failed)?);
      tx.set(
        &ks.job_failed_reason(&entry.i),
        truncate_utf8(&failed_reason, DATA_CHUNK_BYTES).as_bytes(),
      );
      if let Some(gid) = meta.g.as_deref()
        && meta.f & GROUP_ACCOUNTED != 0
        && config.has_groups
      {
        terminal_accounting(
          tx,
          ctx,
          config.finished_queue.as_deref(),
          gid,
          &entry.i,
          "queued",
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
        let bucket = i64::from(time_bucket(&entry.i, config.buckets));
        tx.set(
          &ks.job_expiry(bucket, now + FAILED_STANDALONE_RETENTION_MS, &entry.i),
          b"",
        );
      }
      return Ok(TakeOutcome::Dropped);
    }
  };

  let exp = now.checked_add(config.lease_ms).ok_or(Error::InvalidTime)?;
  let rec = JobStatus {
    s: Status::Active,
    l: Some(lock.to_owned()),
    e: Some(exp),
    st: st.st,
    fa: None,
    loc: None,
  };
  tx.set(&ks.job_status(&entry.i), &encode(&rec)?);
  let bucket = i64::from(time_bucket(&entry.i, config.buckets));
  tx.set(
    &ks.lease(bucket, exp, &entry.i),
    &encode(&serde_json::json!({ "l": lock }))?,
  );
  if let Some(gid) = entry.g.as_deref()
    && entry.f & COUNTABLE != 0
  {
    bump_group_status_count(tx, ks, gid, "queued", -1);
    bump_group_status_count(tx, ks, gid, "active", 1);
    set_group_job_index(tx, ks, gid, &entry.i, true, "active")?;
  }

  Ok(TakeOutcome::Job(Box::new(ClaimedJobView {
    id: entry.i.clone(),
    status: "active".to_owned(),
    created_at_ms: meta.c,
    priority: meta.p,
    data,
    lock: lock.to_owned(),
    lease_expires_at_ms: exp,
    owner_id: if meta.o.is_empty() {
      None
    } else {
      Some(meta.o)
    },
    group_id: meta.g,
  })))
}

/// Terminal outcome for `finish_or_fail_core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeKind {
  Completed,
  Failed,
}

impl OutcomeKind {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Completed => "completed",
      Self::Failed => "failed",
    }
  }
  fn status(self) -> Status {
    match self {
      Self::Completed => Status::Completed,
      Self::Failed => Status::Failed,
    }
  }
}

/// Complete or fail an active job. The first finalization owns the terminal
/// outcome and stored result; repeated calls with the same lock and outcome are
/// idempotent.
#[allow(clippy::too_many_arguments)]
pub async fn finish_or_fail_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  id: &str,
  lock: &str,
  outcome: OutcomeKind,
  returnvalue: Option<&Value>,
  failed_reason: Option<&str>,
  now: i64,
) -> Result<bool, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let st = tx
    .get(&ks.job_status(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
  let Some(st) = st else {
    return Ok(false);
  };
  if st.s == outcome.status() && st.l.as_deref() == Some(lock) {
    return Ok(true);
  }
  if st.s != Status::Active || st.l.as_deref() != Some(lock) {
    return Ok(false);
  }
  let meta = tx
    .get(&ks.job_meta(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
  let Some(meta) = meta else {
    return Ok(false);
  };

  let rec = JobStatus {
    s: outcome.status(),
    l: Some(lock.to_owned()),
    e: None,
    st: st.st,
    fa: Some(now),
    loc: None,
  };
  tx.set(&ks.job_status(id), &encode(&rec)?);
  if let Some(exp) = st.e {
    let bucket = i64::from(time_bucket(id, config.buckets));
    tx.clear(&ks.lease(bucket, exp, id));
  }

  match outcome {
    OutcomeKind::Completed => {
      if let Some(value) = returnvalue
        && !value.is_null()
        && !config.stores_results_externally
        && meta.f & ZDR == 0
      {
        let bytes = serde_json::to_vec(value)?;
        if bytes.len() > MAX_PAYLOAD_BYTES {
          return Err(Error::ResultTooLarge);
        }
        for (ci, chunk) in chunk_data(&bytes).iter().enumerate() {
          tx.set(&ks.job_returnvalue(id, ci as i64), chunk);
        }
      }
    }
    OutcomeKind::Failed => {
      let reason = failed_reason.unwrap_or("");
      tx.set(
        &ks.job_failed_reason(id),
        truncate_utf8(reason, DATA_CHUNK_BYTES).as_bytes(),
      );
    }
  }

  if meta.f & ZDR != 0 || (config.stores_results_externally && meta.g.is_none()) {
    let r = ks.job_data_range(id);
    tx.clear_range(&r.start, &r.end);
  }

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
      outcome.as_str(),
      meta.f & COUNTABLE != 0,
      now,
      &mut txc,
    )
    .await?;
  }

  let entry = entry_from_meta(id, &meta);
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
    let retention = if outcome == OutcomeKind::Completed {
      COMPLETED_STANDALONE_RETENTION_MS
    } else {
      FAILED_STANDALONE_RETENTION_MS
    };
    let bucket = i64::from(time_bucket(id, config.buckets));
    tx.set(&ks.job_expiry(bucket, now + retention, id), b"");
  }
  Ok(true)
}

fn decode_nullable_json_chunks(parts: &[(Vec<u8>, Vec<u8>)]) -> Option<Value> {
  if parts.is_empty() {
    return None;
  }
  let mut bytes = Vec::new();
  for (_, value) in parts {
    bytes.extend_from_slice(value);
  }
  serde_json::from_slice::<Value>(&bytes).ok()
}

/// Read the full job view (data, returnvalue, failed reason, lease) in one
/// snapshot. Cancelled jobs read as absent and pending jobs as backlog.
pub async fn read_job_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  id: &str,
) -> Result<Option<JobView>, Error<T::Error>> {
  let ks = Keyspace(&config.name);
  let meta_key = ks.job_meta(id);
  let status_key = ks.job_status(id);
  let (meta_buf, status_buf) =
    tokio::try_join!(tx.get(&meta_key, true), tx.get(&status_key, true),).map_err(Error::Tx)?;
  let meta = meta_buf.and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
  let st = status_buf.and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
  let (Some(meta), Some(st)) = (meta, st) else {
    return Ok(None);
  };
  let Some(status) = st.s.external() else {
    return Ok(None);
  };
  let data_range = ks.job_data_range(id);
  let data_parts = tx
    .get_range(&data_range.start, &data_range.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let data = decode_nullable_json_chunks(&data_parts);
  let mut returnvalue = None;
  if st.s == Status::Completed {
    let rv_range = ks.job_returnvalue_range(id);
    let rv_parts = tx
      .get_range(&rv_range.start, &rv_range.end, None, true)
      .await
      .map_err(Error::Tx)?;
    returnvalue = decode_nullable_json_chunks(&rv_parts);
  }
  let mut failed_reason = None;
  if st.s == Status::Failed {
    failed_reason = tx
      .get(&ks.job_failed_reason(id), true)
      .await
      .map_err(Error::Tx)?
      .map(|buf| String::from_utf8_lossy(&buf).into_owned());
  }
  Ok(Some(JobView {
    id: id.to_owned(),
    status: status.to_owned(),
    created_at_ms: meta.c,
    priority: meta.p,
    data,
    finished_at_ms: st.fa,
    returnvalue,
    failed_reason,
    lock: if st.s == Status::Active { st.l } else { None },
    lease_expires_at_ms: if st.s == Status::Active { st.e } else { None },
    owner_id: if meta.o.is_empty() {
      None
    } else {
      Some(meta.o)
    },
    group_id: meta.g,
    payload_chunks: meta.dc,
  }))
}

pub async fn has_job_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  id: &str,
) -> Result<bool, Error<T::Error>> {
  let ks = Keyspace(&config.name);
  Ok(
    tx.get(&ks.job_status(id), true)
      .await
      .map_err(Error::Tx)?
      .is_some(),
  )
}

/// Read up to 100 jobs in one transaction, preserving input order and
/// skipping absent/cancelled jobs.
pub async fn read_jobs_batch_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  ids: &[String],
) -> Result<Vec<JobView>, Error<T::Error>> {
  let mut out = Vec::new();
  for id in ids {
    if let Some(job) = read_job_core(tx, config, id).await? {
      out.push(job);
    }
  }
  Ok(out)
}

/// Remove a job and release its slots / group accounting. Matches the upstream
/// pending/queued/active/terminal branches.
pub async fn remove_job_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  id: &str,
  now: i64,
) -> Result<bool, Error<T::Error>> {
  let ctx = config.ctx();
  let ks = ctx.ks;
  let mut txc = TxContext::new();
  let st = tx
    .get(&ks.job_status(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobStatus>(&buf).ok());
  let Some(st) = st else {
    return Ok(false);
  };
  if st.s == Status::Cancelled {
    return Ok(false);
  }
  let meta = tx
    .get(&ks.job_meta(id), false)
    .await
    .map_err(Error::Tx)?
    .and_then(|buf| serde_json::from_slice::<JobMeta>(&buf).ok());
  let Some(meta) = meta else {
    return Ok(false);
  };
  let entry = entry_from_meta(id, &meta);
  let countable = meta.f & COUNTABLE != 0;
  let accounted_gid = if meta.f & GROUP_ACCOUNTED != 0 && config.has_groups {
    meta.g.as_deref()
  } else {
    None
  };

  match st.s {
    Status::Pending => {
      if let Some(loc) = st.loc.as_ref() {
        clear_pending_placement(tx, ctx, id, &meta, loc)?;
        // key-pending and delayed jobs hold a crawl slot; team-pending jobs
        // hold a key slot on top
        if !matches!(loc, Location::Group { .. }) {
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
      }
      if let Some(gid) = accounted_gid {
        tx.clear(&ks.group_job(gid, id));
        tx.add(&ks.group_remaining(gid), -1);
        if countable {
          bump_group_status_count(tx, ks, gid, "pending", -1);
        }
        tx.set(&ks.task_group_finish(gid), b"");
      }
      delete_job_records(tx, ks, id);
    }
    Status::Queued | Status::Active => {
      let cancelled = JobStatus {
        s: Status::Cancelled,
        l: None,
        e: None,
        st: st.st,
        fa: None,
        loc: None,
      };
      tx.set(&ks.job_status(id), &encode(&cancelled)?);
      if st.s == Status::Active
        && let Some(exp) = st.e
      {
        let bucket = i64::from(time_bucket(id, config.buckets));
        tx.clear(&ks.lease(bucket, exp, id));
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
      if let Some(gid) = accounted_gid {
        tx.clear(&ks.group_job(gid, id));
        tx.add(&ks.group_remaining(gid), -1);
        if countable {
          bump_group_status_count(tx, ks, gid, st.s.as_str(), -1);
        }
        tx.set(&ks.task_group_finish(gid), b"");
      }
      let bucket = i64::from(time_bucket(id, config.buckets));
      tx.set(
        &ks.job_expiry(bucket, now + COMPLETED_STANDALONE_RETENTION_MS, id),
        b"",
      );
    }
    _ => {
      if let Some(gid) = accounted_gid {
        tx.clear(&ks.group_job(gid, id));
        if countable {
          bump_group_status_count(tx, ks, gid, st.s.as_str(), -1);
        }
      }
      delete_job_records(tx, ks, id);
    }
  }
  Ok(true)
}

/// Numeric group statistics mapped to external compatibility statuses.
pub async fn group_numeric_stats_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  gid: &str,
) -> Result<GroupNumericStats, Error<T::Error>> {
  let r = ks.group_status_count_range(gid);
  let counts = tx
    .get_range(&r.start, &r.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let mut out = GroupNumericStats::default();
  for (key, value) in counts {
    let Some(status) = ks.unpack_id(&key, 0) else {
      continue;
    };
    let n = decode_i64(&value).max(0);
    match status.as_str() {
      "pending" | "backlog" => out.backlog += n,
      "queued" => out.queued += n,
      "active" => out.active += n,
      "completed" => out.completed += n,
      "failed" => out.failed += n,
      "cancelled" => {}
      _ => {}
    }
  }
  Ok(out)
}

fn key_after(key: &[u8]) -> Vec<u8> {
  let mut next = key.to_vec();
  next.push(0);
  next
}

/// Find the first countable member of a group and return its job view.
pub async fn group_any_job_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  gid: &str,
  owner: Option<&str>,
) -> Result<Option<JobView>, Error<T::Error>> {
  let ks = Keyspace(&config.name);
  let r = ks.group_job_range(gid);
  let mut begin = r.start.clone();
  let mut scanned = 0usize;
  let mut candidate: Option<String> = None;
  while scanned < 2000 {
    let batch = tx
      .get_range(&begin, &r.end, Some(200), true)
      .await
      .map_err(Error::Tx)?;
    if batch.is_empty() {
      break;
    }
    for (key, value) in &batch {
      if let Ok(gj) = serde_json::from_slice::<GroupJobIndexValue>(value)
        && gj.m == 1
      {
        candidate = ks.unpack_id(key, 0);
        if candidate.is_some() {
          break;
        }
      }
    }
    if candidate.is_some() {
      break;
    }
    scanned += batch.len();
    let Some((last_key, _)) = batch.last() else {
      break;
    };
    begin = key_after(last_key);
  }
  let Some(candidate) = candidate else {
    return Ok(None);
  };
  let Some(job) = read_job_core(tx, config, &candidate).await? else {
    return Ok(None);
  };
  if let Some(owner) = owner {
    let owner = normalize_owner_id(owner);
    if job.owner_id.as_deref() != Some(owner.as_str()) {
      return Ok(None);
    }
  }
  Ok(Some(job))
}

/// Group-scoped job listing for completed or failed members.
pub async fn group_jobs_core<T: Tx>(
  tx: &T,
  config: &QueueConfig,
  gid: &str,
  status: &str,
  limit: Option<usize>,
  offset: usize,
) -> Result<Vec<JobView>, Error<T::Error>> {
  let ks = Keyspace(&config.name);
  let ids: Vec<String> = if status == "failed" {
    let r = ks.group_job_range(gid);
    let target = limit
      .map(|l| offset.saturating_add(l))
      .unwrap_or(usize::MAX);
    let mut ids: Vec<String> = Vec::new();
    let mut begin = r.start.clone();
    while ids.len() < target {
      let rows = tx
        .get_range(&begin, &r.end, Some(500), true)
        .await
        .map_err(Error::Tx)?;
      for (key, value) in &rows {
        if let Ok(gj) = serde_json::from_slice::<GroupJobIndexValue>(value)
          && gj.m == 1
          && gj.s == "failed"
          && let Some(id) = ks.unpack_id(key, 0)
        {
          ids.push(id);
          if ids.len() == target {
            break;
          }
        }
      }
      if rows.len() < 500 || ids.len() == target {
        break;
      }
      let Some((last_key, _)) = rows.last() else {
        break;
      };
      begin = key_after(last_key);
    }
    ids.into_iter().skip(offset).collect()
  } else {
    let r = ks.group_done_range(gid);
    let limit_rows = limit.map(|l| offset.saturating_add(l));
    let rows = tx
      .get_range(&r.start, &r.end, limit_rows, true)
      .await
      .map_err(Error::Tx)?;
    rows
      .into_iter()
      .skip(offset)
      .take(limit.unwrap_or(usize::MAX))
      .filter_map(|(_, value)| String::from_utf8(value).ok())
      .collect()
  };
  let mut out = Vec::new();
  for id in ids {
    if let Some(job) = read_job_core(tx, config, &id).await?
      && job.status == status
    {
      out.push(job);
    }
  }
  Ok(out)
}

pub async fn team_active_count_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  team: &str,
) -> Result<i64, Error<T::Error>> {
  let owner = normalize_owner_id(team);
  let value = tx
    .get(&ks.team_active(&owner), true)
    .await
    .map_err(Error::Tx)?;
  Ok(decode_i64(value.as_deref().unwrap_or_default()).max(0))
}

pub async fn team_active_counts_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
) -> Result<BTreeMap<String, i64>, Error<T::Error>> {
  let r = ks.team_active_index_range();
  let rows = tx
    .get_range(&r.start, &r.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let mut counts = BTreeMap::new();
  for (key, value) in rows {
    let parts: Vec<foundationdb_tuple::Element<'_>> = match foundationdb_tuple::unpack(&key) {
      Ok(parts) => parts,
      Err(_) => continue,
    };
    let Some(foundationdb_tuple::Element::String(team)) = parts.get(3) else {
      continue;
    };
    let count = decode_i64(&value).max(0);
    if count > 0 {
      counts.insert(team.to_string(), count);
    }
  }
  Ok(counts)
}

pub async fn team_pending_count_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  team: &str,
) -> Result<i64, Error<T::Error>> {
  let owner = normalize_owner_id(team);
  let value = tx
    .get(&ks.team_pending_count(&owner), true)
    .await
    .map_err(Error::Tx)?;
  Ok(decode_i64(value.as_deref().unwrap_or_default()).max(0))
}

pub async fn worker_load_count_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
) -> Result<i64, Error<T::Error>> {
  let ready = ks.ready_shard_count_range();
  let leases = ks.lease_range();
  let ready_rows = tx
    .get_range(&ready.start, &ready.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let active_rows = tx
    .get_range(&leases.start, &leases.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let queued: i64 = ready_rows
    .iter()
    .map(|(_, value)| decode_i64(value).max(0))
    .sum();
  let active = i64::try_from(active_rows.len()).unwrap_or(i64::MAX);
  Ok(queued.saturating_add(active))
}

pub async fn metric_counts_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
) -> Result<MetricCounts, Error<T::Error>> {
  let ready = ks.ready_shard_count_range();
  let leases = ks.lease_range();
  let team = ks.team_range();
  let ready_rows = tx
    .get_range(&ready.start, &ready.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let active_rows = tx
    .get_range(&leases.start, &leases.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let team_rows = tx
    .get_range(&team.start, &team.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let queued: i64 = ready_rows
    .iter()
    .map(|(_, value)| decode_i64(value).max(0))
    .sum();
  let mut backlog = 0i64;
  for (key, value) in team_rows {
    let parts: Vec<foundationdb_tuple::Element<'_>> = match foundationdb_tuple::unpack(&key) {
      Ok(parts) => parts,
      Err(_) => continue,
    };
    if let Some(foundationdb_tuple::Element::String(part)) = parts.get(4)
      && part.as_ref() == "pend"
    {
      backlog += decode_i64(&value).max(0);
    }
  }
  Ok(MetricCounts {
    queued,
    active: i64::try_from(active_rows.len()).unwrap_or(i64::MAX),
    completed: 0,
    failed: 0,
    backlog,
  })
}

pub fn metrics_string(queue: &str, counts: &MetricCounts) -> String {
  let metric_name: String = format!(
    "nuq_fdb_queue_{}_job_count",
    queue
      .chars()
      .map(|c| if c.is_ascii_alphanumeric() || c == '_' {
        c
      } else {
        '_'
      })
      .collect::<String>()
  );
  let mut out =
    format!("# HELP {metric_name} Number of FDB jobs in each status\n# TYPE {metric_name} gauge\n");
  for (status, value) in [
    ("queued", counts.queued),
    ("active", counts.active),
    ("completed", counts.completed),
    ("failed", counts.failed),
    ("backlog", counts.backlog),
  ] {
    out.push_str(&format!("{metric_name}{{status=\"{status}\"}} {value}\n"));
  }
  out
}

/// Current time helper for callers.
pub fn now() -> Result<i64, Error<std::convert::Infallible>> {
  now_ms()
}

/// Check that a queue name and job ID are within the upstream key bounds.
pub fn validate_key(queue: &str, id: &str) -> Result<(), Error<std::convert::Infallible>> {
  if queue.is_empty() || queue.len() > 255 || id.is_empty() || id.len() > 1024 {
    return Err(Error::InvalidKey);
  }
  Ok(())
}

/// Keep the unused import warning away while documenting that `loc_kind` is
/// shared with ops.
pub fn location_kind(loc: &Location) -> &'static str {
  loc_kind(loc)
}

#[cfg(feature = "native")]
mod native {
  use super::*;
  use crate::database::{Client, Error as DbError, custom_error, map_core, unix_ms};
  use crate::tx::Error as CoreError;
  use foundationdb::{FdbBindingError, FdbError};

  fn prep_error(error: CoreError<std::convert::Infallible>) -> DbError {
    match error {
      CoreError::InvalidKey => DbError::InvalidKey,
      CoreError::InvalidRecord(error) => DbError::InvalidRecord(error),
      CoreError::DuplicateJob(id) => {
        DbError::Transaction(custom_error(CoreError::<FdbError>::DuplicateJob(id)))
      }
      CoreError::MixedOwners => {
        DbError::Transaction(custom_error(CoreError::<FdbError>::MixedOwners))
      }
      CoreError::PayloadTooLarge => {
        DbError::Transaction(custom_error(CoreError::<FdbError>::PayloadTooLarge))
      }
      _ => DbError::Transaction(custom_error(CoreError::<FdbError>::InvalidKey)),
    }
  }

  struct NativeAtomicRunner<'a> {
    client: &'a Client,
  }

  impl AtomicEnqueueRunner for NativeAtomicRunner<'_> {
    type Error = DbError;

    async fn preflight(
      &mut self,
      config: &QueueConfig,
      batches: &[Vec<PreparedJob>],
      owner: Option<&str>,
      gate: &Gate,
    ) -> Result<(), Self::Error> {
      let config = config.clone();
      let batches = batches.to_vec();
      let owner = owner.map(str::to_owned);
      let gate = gate.clone();
      let run = self.client.database.run(|tx, _| {
        let config = config.clone();
        let batches = batches.clone();
        let owner = owner.clone();
        let gate = gate.clone();
        async move {
          preflight_enqueue_core(&*tx, &config, &batches, owner.as_deref(), &gate)
            .await
            .map_err(map_core)
        }
      });
      Ok(
        tokio::time::timeout(self.client.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    async fn enqueue_chunk(
      &mut self,
      config: &QueueConfig,
      batch: &[PreparedJob],
      owner: Option<&str>,
      gate: &Gate,
      now: i64,
    ) -> Result<Vec<EnqueuedJob>, Self::Error> {
      let config = config.clone();
      let batch = batch.to_vec();
      let owner = owner.map(str::to_owned);
      let gate = gate.clone();
      let run = self.client.database.run(|tx, _| {
        let config = config.clone();
        let batch = batch.clone();
        let owner = owner.clone();
        let gate = gate.clone();
        async move {
          add_jobs_batch_core(&*tx, &config, &batch, owner.as_deref(), &gate, now)
            .await
            .map_err(map_core)
        }
      });
      Ok(
        tokio::time::timeout(self.client.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    async fn rollback_chunk(
      &mut self,
      config: &QueueConfig,
      ids: &[String],
      now: i64,
    ) -> Result<RollbackOutcome, Self::Error> {
      let config = config.clone();
      let ids = ids.to_vec();
      let run = self.client.database.run(|tx, _| {
        let config = config.clone();
        let ids = ids.clone();
        async move {
          rollback_enqueued_core(&*tx, &config, &ids, now)
            .await
            .map_err(map_core)
        }
      });
      Ok(
        tokio::time::timeout(self.client.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }
  }

  impl Client {
    /// Enqueue one or more jobs with owner, key and crawl gates. Jobs are
    /// normalized to one owner, prepared, split into transaction-sized batches
    /// and committed in order.
    pub async fn add_jobs(
      &self,
      config: &QueueConfig,
      jobs: &[NewJob],
      gate: &Gate,
    ) -> Result<Vec<EnqueuedJob>, DbError> {
      if config.name.is_empty() || config.name.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      if jobs.is_empty() {
        return Ok(Vec::new());
      }
      let key_id = if gate.team_limit.is_some() {
        gate.key.as_ref().map(|k| k.id.as_str())
      } else {
        None
      };
      let now = unix_ms()?;
      let (owner, prepared) = prepare_jobs(config, jobs, key_id, now).map_err(prep_error)?;
      let batches = split_batches(prepared).map_err(prep_error)?;
      let mut out = Vec::with_capacity(jobs.len());
      for batch in batches {
        let config = config.clone();
        let owner = owner.clone();
        let gate = gate.clone();
        let run = self.database.run(|tx, _| {
          let config = config.clone();
          let owner = owner.clone();
          let gate = gate.clone();
          let batch = batch.clone();
          async move {
            add_jobs_batch_core(&*tx, &config, &batch, owner.as_deref(), &gate, now)
              .await
              .map_err(map_core)
          }
        });
        let mut results = tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??;
        out.append(&mut results);
      }
      Ok(out)
    }

    /// Enqueue a batch atomically. A batch that fits one transaction-sized
    /// chunk (`split_batches`) is one FDB transaction, so a duplicate, gate
    /// rejection or transaction failure publishes none of it. Oversized
    /// batches split at the same byte/job budgets as upstream; all chunks are
    /// preflighted in one read-only transaction (duplicate/incomplete ids and
    /// team queue cap) before any write, then each chunk commits in its own
    /// transaction. If a later chunk fails, committed chunks are hard-deleted
    /// and their counters reversed with retried compensating transactions
    /// (`rollback_enqueued_core`). Only jobs a worker finalized in the gap
    /// between chunks, or an exhausted rollback retry budget, can remain; both
    /// are surfaced as `Error::RollbackIncomplete`.
    pub async fn add_jobs_atomic(
      &self,
      config: &QueueConfig,
      jobs: &[NewJob],
      gate: &Gate,
    ) -> Result<Vec<EnqueuedJob>, DbError> {
      if config.name.is_empty() || config.name.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      if jobs.is_empty() {
        return Ok(Vec::new());
      }
      let now = unix_ms()?;
      let mut runner = NativeAtomicRunner { client: self };
      add_jobs_atomic_core(&mut runner, config, jobs, gate, now)
        .await
        .map_err(|error| match error {
          AtomicEnqueueError::Prepare(error) => prep_error(error),
          AtomicEnqueueError::Enqueue(error) => error,
          AtomicEnqueueError::RollbackIncomplete { cause, remaining } => {
            DbError::RollbackIncomplete {
              remaining: remaining.len(),
              cause: Box::new(cause),
            }
          }
        })
    }

    pub async fn enqueue_job(
      &self,
      config: &QueueConfig,
      job: NewJob,
      gate: &Gate,
    ) -> Result<EnqueuedJob, DbError> {
      let mut out = self
        .add_jobs(config, std::slice::from_ref(&job), gate)
        .await?;
      out.pop().ok_or(DbError::InvalidKey)
    }

    /// Enqueue one job only when its id is not already stored in the queue.
    /// The existence check and the enqueue run in one transaction, so two
    /// producers racing on the same id cannot both insert it. Returns
    /// `Ok(false)` when the id already exists (the stored job is untouched).
    pub async fn enqueue_job_if_absent(
      &self,
      config: &QueueConfig,
      job: NewJob,
      gate: &Gate,
    ) -> Result<bool, DbError> {
      if config.name.is_empty() || config.name.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let key_id = if gate.team_limit.is_some() {
        gate.key.as_ref().map(|k| k.id.as_str())
      } else {
        None
      };
      let now = unix_ms()?;
      let id = job.id.clone();
      let (owner, prepared) =
        prepare_jobs(config, std::slice::from_ref(&job), key_id, now).map_err(prep_error)?;
      let batches = split_batches(prepared).map_err(prep_error)?;
      // A single job fits in one transaction-sized batch or is rejected by
      // `split_batches` as `PayloadTooLarge`.
      let Some(batch) = batches.into_iter().next() else {
        return Ok(false);
      };
      let config = config.clone();
      let owner = owner.clone();
      let gate = gate.clone();
      let run = self.database.run(|tx, _| {
        let config = config.clone();
        let owner = owner.clone();
        let gate = gate.clone();
        let batch = batch.clone();
        let id = id.clone();
        async move {
          // A non-snapshot read adds a read conflict range on the status key,
          // so a racing producer with the same id fails and retries into the
          // duplicate branch instead of overwriting the stored job.
          let ks = Keyspace(&config.name);
          if Tx::get(&*tx, &ks.job_status(&id), false)
            .await
            .map_err(FdbBindingError::from)?
            .is_some()
          {
            return Ok(None);
          }
          add_jobs_batch_core(&*tx, &config, &batch, owner.as_deref(), &gate, now)
            .await
            .map(Some)
            .map_err(map_core)
        }
      });
      let inserted = tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| DbError::Deadline)??;
      Ok(inserted.is_some())
    }

    /// Claim the head of one specific ready shard. Dropped entries (tombstones
    /// or cancelled-group diversions) are retried a few times before returning.
    pub async fn claim_from_shard(
      &self,
      config: &QueueConfig,
      shard: i64,
      lock: &str,
    ) -> Result<Option<ClaimedJobView>, DbError> {
      if config.name.is_empty()
        || config.name.len() > 255
        || lock.is_empty()
        || lock.len() > 1024
        || shard < 0
      {
        return Err(DbError::InvalidKey);
      }
      for _ in 0..4 {
        let config = config.clone();
        let lock = lock.to_owned();
        let run = self.database.run(|tx, _| {
          let config = config.clone();
          let lock = lock.clone();
          async move {
            let now = unix_ms().map_err(custom_error)?;
            take_from_shard_core(&*tx, &config, shard, &lock, now)
              .await
              .map_err(map_core)
          }
        });
        let outcome = tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??;
        match outcome {
          TakeOutcome::Job(job) => return Ok(Some(*job)),
          TakeOutcome::Empty => return Ok(None),
          TakeOutcome::Dropped => continue,
        }
      }
      Ok(None)
    }

    /// Claim the next available job by probing non-empty ready shards from
    /// their occupancy counters (up to 8 shards, 4 attempts each).
    pub async fn claim_job(
      &self,
      config: &QueueConfig,
      lock: &str,
    ) -> Result<Option<ClaimedJobView>, DbError> {
      if config.name.is_empty() || config.name.len() > 255 || lock.is_empty() || lock.len() > 1024 {
        return Err(DbError::InvalidKey);
      }
      let cfg = config.clone();
      let counts = self.database.run(|tx, _| {
        let cfg = cfg.clone();
        async move {
          let ks = Keyspace(&cfg.name);
          let r = ks.ready_shard_count_range();
          let rows = crate::tx::Tx::get_range(&*tx, &r.start, &r.end, None, true)
            .await
            .map_err(FdbBindingError::from)?;
          let mut non_empty: Vec<i64> = rows
            .into_iter()
            .filter_map(|(key, value)| {
              if decode_i64(&value) > 0 {
                ks.unpack_id(&key, 0).and_then(|s| s.parse::<i64>().ok())
              } else {
                None
              }
            })
            .collect();
          non_empty.reverse();
          Ok::<_, FdbBindingError>(non_empty)
        }
      });
      let mut candidates = tokio::time::timeout(self.deadline, counts)
        .await
        .map_err(|_| DbError::Deadline)??;
      candidates.truncate(8);
      for shard in candidates {
        for _ in 0..4 {
          let config = config.clone();
          let lock = lock.to_owned();
          let run = self.database.run(|tx, _| {
            let config = config.clone();
            let lock = lock.clone();
            async move {
              let now = unix_ms().map_err(custom_error)?;
              take_from_shard_core(&*tx, &config, shard, &lock, now)
                .await
                .map_err(map_core)
            }
          });
          let outcome = tokio::time::timeout(self.deadline, run)
            .await
            .map_err(|_| DbError::Deadline)??;
          match outcome {
            TakeOutcome::Job(job) => return Ok(Some(*job)),
            TakeOutcome::Empty => break,
            TakeOutcome::Dropped => continue,
          }
        }
      }
      Ok(None)
    }

    /// Complete an active job, running group accounting, slot promotion and
    /// retention scheduling in the same transaction.
    pub async fn finish_job(
      &self,
      config: &QueueConfig,
      id: &str,
      lock: &str,
      returnvalue: Option<&Value>,
    ) -> Result<bool, DbError> {
      self
        .finish_or_fail(config, id, lock, OutcomeKind::Completed, returnvalue, None)
        .await
    }

    pub async fn fail_job(
      &self,
      config: &QueueConfig,
      id: &str,
      lock: &str,
      reason: &str,
    ) -> Result<bool, DbError> {
      self
        .finish_or_fail(config, id, lock, OutcomeKind::Failed, None, Some(reason))
        .await
    }

    async fn finish_or_fail(
      &self,
      config: &QueueConfig,
      id: &str,
      lock: &str,
      outcome: OutcomeKind,
      returnvalue: Option<&Value>,
      reason: Option<&str>,
    ) -> Result<bool, DbError> {
      if config.name.is_empty()
        || config.name.len() > 255
        || id.is_empty()
        || id.len() > 1024
        || lock.is_empty()
        || lock.len() > 1024
      {
        return Err(DbError::InvalidKey);
      }
      let config = config.clone();
      let id = id.to_owned();
      let lock = lock.to_owned();
      let returnvalue = returnvalue.cloned();
      let reason = reason.map(str::to_owned);
      let run = self.database.run(|tx, _| {
        let config = config.clone();
        let id = id.clone();
        let lock = lock.clone();
        let returnvalue = returnvalue.clone();
        let reason = reason.clone();
        async move {
          let now = unix_ms().map_err(custom_error)?;
          finish_or_fail_core(
            &*tx,
            &config,
            &id,
            &lock,
            outcome,
            returnvalue.as_ref(),
            reason.as_deref(),
            now,
          )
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

    pub async fn get_job(
      &self,
      config: &QueueConfig,
      id: &str,
    ) -> Result<Option<JobView>, DbError> {
      validate_key(&config.name, id).map_err(prep_error)?;
      let config = config.clone();
      let id = id.to_owned();
      let run = self.database.run(|tx, _| {
        let config = config.clone();
        let id = id.clone();
        async move { read_job_core(&*tx, &config, &id).await.map_err(map_core) }
      });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    pub async fn has_job(&self, config: &QueueConfig, id: &str) -> Result<bool, DbError> {
      validate_key(&config.name, id).map_err(prep_error)?;
      let config = config.clone();
      let id = id.to_owned();
      let run = self.database.run(|tx, _| {
        let config = config.clone();
        let id = id.clone();
        async move { has_job_core(&*tx, &config, &id).await.map_err(map_core) }
      });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    pub async fn get_jobs(
      &self,
      config: &QueueConfig,
      ids: &[String],
    ) -> Result<Vec<JobView>, DbError> {
      if config.name.is_empty() || config.name.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let mut out = Vec::new();
      for chunk in ids.chunks(100) {
        let config = config.clone();
        let batch = chunk.to_vec();
        let run = self.database.run(|tx, _| {
          let config = config.clone();
          let batch = batch.clone();
          async move {
            read_jobs_batch_core(&*tx, &config, &batch)
              .await
              .map_err(map_core)
          }
        });
        let mut jobs = tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??;
        out.append(&mut jobs);
      }
      Ok(out)
    }

    pub async fn remove_job(&self, config: &QueueConfig, id: &str) -> Result<bool, DbError> {
      validate_key(&config.name, id).map_err(prep_error)?;
      let config = config.clone();
      let id = id.to_owned();
      let run = self.database.run(|tx, _| {
        let config = config.clone();
        let id = id.clone();
        async move {
          let now = unix_ms().map_err(custom_error)?;
          remove_job_core(&*tx, &config, &id, now)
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

    pub async fn group_numeric_stats(
      &self,
      queue: &str,
      gid: &str,
    ) -> Result<GroupNumericStats, DbError> {
      if queue.is_empty() || queue.len() > 255 || gid.is_empty() || gid.len() > 1024 {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let gid = gid.to_owned();
      let run = self.database.run(|tx, _| {
        let gid = gid.clone();
        async move {
          group_numeric_stats_core(&*tx, ks, &gid)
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

    pub async fn group_any_job(
      &self,
      config: &QueueConfig,
      gid: &str,
      owner: Option<&str>,
    ) -> Result<Option<JobView>, DbError> {
      if config.name.is_empty() || config.name.len() > 255 || gid.is_empty() || gid.len() > 1024 {
        return Err(DbError::InvalidKey);
      }
      let config = config.clone();
      let gid = gid.to_owned();
      let owner = owner.map(str::to_owned);
      let run = self.database.run(|tx, _| {
        let config = config.clone();
        let gid = gid.clone();
        let owner = owner.clone();
        async move {
          group_any_job_core(&*tx, &config, &gid, owner.as_deref())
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

    pub async fn group_jobs(
      &self,
      config: &QueueConfig,
      gid: &str,
      status: &str,
      limit: Option<usize>,
      offset: usize,
    ) -> Result<Vec<JobView>, DbError> {
      if config.name.is_empty()
        || config.name.len() > 255
        || gid.is_empty()
        || gid.len() > 1024
        || !matches!(status, "completed" | "failed")
      {
        return Err(DbError::InvalidKey);
      }
      let config = config.clone();
      let gid = gid.to_owned();
      let status = status.to_owned();
      let run = self.database.run(|tx, _| {
        let config = config.clone();
        let gid = gid.clone();
        let status = status.clone();
        async move {
          group_jobs_core(&*tx, &config, &gid, &status, limit, offset)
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

    pub async fn team_active_count(&self, queue: &str, team: &str) -> Result<i64, DbError> {
      if queue.is_empty() || queue.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let team = team.to_owned();
      let run = self.database.run(|tx, _| {
        let team = team.clone();
        async move {
          team_active_count_core(&*tx, ks, &team)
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

    pub async fn team_active_counts(&self, queue: &str) -> Result<BTreeMap<String, i64>, DbError> {
      if queue.is_empty() || queue.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let run = self
        .database
        .run(|tx, _| async move { team_active_counts_core(&*tx, ks).await.map_err(map_core) });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    pub async fn team_pending_count(&self, queue: &str, team: &str) -> Result<i64, DbError> {
      if queue.is_empty() || queue.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let team = team.to_owned();
      let run = self.database.run(|tx, _| {
        let team = team.clone();
        async move {
          team_pending_count_core(&*tx, ks, &team)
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

    pub async fn worker_load_count(&self, queue: &str) -> Result<i64, DbError> {
      if queue.is_empty() || queue.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let run = self
        .database
        .run(|tx, _| async move { worker_load_count_core(&*tx, ks).await.map_err(map_core) });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    pub async fn get_metrics(&self, queue: &str) -> Result<String, DbError> {
      if queue.is_empty() || queue.len() > 255 {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let run = self
        .database
        .run(|tx, _| async move { metric_counts_core(&*tx, ks).await.map_err(map_core) });
      let counts = tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| DbError::Deadline)??;
      Ok(metrics_string(queue, &counts))
    }
  }
}
