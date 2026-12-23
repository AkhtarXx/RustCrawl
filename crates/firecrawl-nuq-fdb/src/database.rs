use crate::tx::{Error as CoreError, Tx as CoreTx};
use firecrawl_queue::nuq_wire::{
  CRAWL_GATED, Entry, GATED, JobMeta, JobStatus, KEY_GATED, Keyspace, Status, ZDR,
  normalize_owner_id, time_bucket,
};
use foundationdb::{
  Database, FdbBindingError, FdbError, RangeOption, Transaction,
  options::{DatabaseOption, MutationType},
};
use serde::Serialize;
use std::{
  num::NonZeroU32,
  time::{Duration, SystemTime, UNIX_EPOCH},
};

const CHUNK_BYTES: usize = 90 * 1024;
const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("FoundationDB operation failed: {0}")]
  Database(#[from] FdbError),
  #[error("FoundationDB transaction failed: {0}")]
  Transaction(#[from] FdbBindingError),
  #[error("invalid lease expiry or clock")]
  InvalidTime,
  #[error("FoundationDB operation exceeded its deadline")]
  Deadline,
  #[error("invalid cluster path")]
  ClusterPath,
  #[error("invalid NuQ queue or job ID")]
  InvalidKey,
  #[error("incomplete NuQ job record")]
  IncompleteJob,
  #[error("invalid NuQ job record: {0}")]
  InvalidRecord(#[from] serde_json::Error),
  #[error("NuQ claim commit outcome is unknown; wait for lease recovery")]
  UncertainClaim,
  #[error("NuQ claim requires a valid standalone ready record")]
  InvalidReadyJob,
  #[error("NuQ finalization requires an ungated standalone job")]
  UnsupportedFinalization,
  #[error("NuQ return value exceeds the inline payload limit")]
  ResultTooLarge,
  #[error("NuQ job exceeds the inline payload limit")]
  PayloadTooLarge,
  #[error("NuQ batch enqueue failed and rollback did not complete for {remaining} job(s): {cause}")]
  RollbackIncomplete {
    remaining: usize,
    #[source]
    cause: Box<Error>,
  },
}

impl Error {
  /// Whether this error is the core's duplicate-job rejection. Used by the
  /// worker adapter to map duplicates onto the `false` enqueue contract.
  pub fn is_duplicate_job(&self) -> bool {
    match self {
      Error::Transaction(FdbBindingError::CustomError(error)) => error
        .downcast_ref::<CoreError<FdbError>>()
        .is_some_and(|error| matches!(error, CoreError::DuplicateJob(_))),
      _ => false,
    }
  }
}

/// Terminal result for a standalone job in a queue that stores results inline.
#[derive(Debug)]
pub enum Outcome<'a> {
  Completed(Option<&'a serde_json::Value>),
  Failed(&'a str),
}
/// A read-only view of a job, excluding request data, owner, and lease token.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSnapshot {
  pub status: firecrawl_queue::nuq_wire::Status,
  pub created_at_ms: i64,
  pub priority: i64,
  pub finished_at_ms: Option<i64>,
  pub payload_chunks: u32,
}

/// A single job for an ungated, inline-results queue.
pub struct NewStandaloneJob<'a, T> {
  pub id: &'a str,
  pub owner: Option<&'a str>,
  pub priority: i64,
  pub zero_data_retention: bool,
  pub payload: &'a T,
}

impl<T> std::fmt::Debug for NewStandaloneJob<'_, T> {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("NewStandaloneJob")
      .field("id", &self.id)
      .field("priority", &self.priority)
      .field("zero_data_retention", &self.zero_data_retention)
      .finish_non_exhaustive()
  }
}

/// A standalone job and the expiry for the caller-provided lease token.
pub struct ClaimedJob<T> {
  pub id: String,
  pub lease_expires_at_ms: i64,
  pub payload: T,
}

impl<T> std::fmt::Debug for ClaimedJob<T> {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("ClaimedJob")
      .field("id", &self.id)
      .field("lease_expires_at_ms", &self.lease_expires_at_ms)
      .finish_non_exhaustive()
  }
}

/// Whether a FoundationDB backend is configured for this process.
pub fn is_fdb_configured(cluster_file: Option<&str>, backend: Option<&str>) -> bool {
  cluster_file.is_some_and(|path| !path.trim().is_empty()) || backend == Some("fdb")
}

/// The caller owns the FoundationDB network lifecycle. A single client may
/// serve multiple reads. Each operation uses its own transaction.
pub struct Client {
  pub(crate) database: Database,
  pub(crate) deadline: Duration,
  health_cache: std::sync::Mutex<Option<(std::time::Instant, Duration, bool)>>,
}

impl std::fmt::Debug for Client {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("Client")
      .field("deadline", &self.deadline)
      .finish_non_exhaustive()
  }
}

impl Client {
  pub fn open(cluster_file: Option<&str>, deadline: Duration) -> Result<Self, Error> {
    if cluster_file.is_some_and(|p| p.contains('\0') || p.trim().is_empty()) {
      return Err(Error::ClusterPath);
    }
    let database = Database::new(cluster_file)?;
    database.set_option(DatabaseOption::TransactionTimeout(
      i32::try_from(deadline.as_millis())
        .unwrap_or(i32::MAX)
        .max(1),
    ))?;
    Ok(Self {
      database,
      deadline,
      health_cache: std::sync::Mutex::new(None),
    })
  }

  pub async fn read_version(&self) -> Result<i64, Error> {
    self.read_version_within(self.deadline).await
  }

  async fn read_version_within(&self, timeout: Duration) -> Result<i64, Error> {
    let transaction = self.database.create_trx()?;
    Ok(
      tokio::time::timeout(timeout, transaction.get_read_version())
        .await
        .map_err(|_| Error::Deadline)??,
    )
  }

  /// Bounded readiness probe matching `nuqFdbHealthCheck`: succeeds when a
  /// read version can be fetched within `timeout`, caching the result for five
  /// seconds per timeout value so frequent health checks stay cheap.
  pub async fn health_check(&self, timeout: Duration) -> bool {
    if let Ok(cache) = self.health_cache.lock()
      && let Some((checked_at, cached_timeout, ok)) = *cache
      && cached_timeout == timeout
      && checked_at.elapsed() < Duration::from_secs(5)
    {
      return ok;
    }
    let ok = self.read_version_within(timeout).await.is_ok();
    if let Ok(mut cache) = self.health_cache.lock() {
      *cache = Some((std::time::Instant::now(), timeout, ok));
    }
    ok
  }

  pub async fn read_job(&self, queue: &str, id: &str) -> Result<Option<JobSnapshot>, Error> {
    if queue.is_empty() || queue.len() > 255 || id.is_empty() || id.len() > 1024 {
      return Err(Error::InvalidKey);
    }
    let keys = Keyspace(queue);
    let metadata_key = keys.job_meta(id);
    let status_key = keys.job_status(id);
    let transaction = self.database.create_trx()?;
    // Use the same transaction so both halves come from one read version.
    let (metadata, status) = tokio::time::timeout(self.deadline, async {
      tokio::try_join!(
        transaction.get(&metadata_key, true),
        transaction.get(&status_key, true),
      )
    })
    .await
    .map_err(|_| Error::Deadline)??;
    let (metadata, status) = match (metadata, status) {
      (None, None) => return Ok(None),
      (Some(metadata), Some(status)) => (metadata, status),
      _ => return Err(Error::IncompleteJob),
    };
    let meta: JobMeta = serde_json::from_slice(&metadata)?;
    let status: JobStatus = serde_json::from_slice(&status)?;
    Ok(Some(JobSnapshot {
      status: status.s,
      created_at_ms: meta.c,
      priority: meta.p,
      finished_at_ms: status.fa,
      payload_chunks: meta.dc,
    }))
  }

  /// Renew an existing active lease. Use the same bucket count as its owning
  /// queue. A conflicting sweeper or worker commit forces a fresh ownership
  /// read. This operation never claims a new job or releases queue capacity.
  pub async fn renew_lease(
    &self,
    queue: &str,
    id: &str,
    lock: &str,
    buckets: NonZeroU32,
    ttl: Duration,
  ) -> Result<bool, Error> {
    if queue.is_empty()
      || queue.len() > 255
      || id.is_empty()
      || id.len() > 1024
      || lock.is_empty()
      || lock.len() > 1024
    {
      return Err(Error::InvalidKey);
    }
    let ttl_ms = i64::try_from(ttl.as_millis())
      .ok()
      .filter(|ms| *ms > 0)
      .ok_or(Error::InvalidTime)?;
    let desired = unix_ms()?.checked_add(ttl_ms).ok_or(Error::InvalidTime)?;
    let keys = Keyspace(queue);
    let bucket = i64::from(time_bucket(id, buckets));
    let status_key = keys.job_status(id);
    let new_index = keys.lease(bucket, desired, id);
    let run = self.database.run(|tx, _| {
      let status_key = &status_key;
      let new_index = &new_index;
      async move {
        let Some(raw) = tx.get(status_key, false).await? else {
          return Ok(false);
        };
        let mut record: serde_json::Value = decode(&raw)?;
        let status: JobStatus = serde_json::from_value(record.clone()).map_err(custom_error)?;
        let Some(expiry) = status.e else {
          return Ok(false);
        };
        if status.s != Status::Active
          || status.l.as_deref() != Some(lock)
          || expiry <= unix_ms().map_err(custom_error)?
        {
          return Ok(false);
        }
        let old_index = keys.lease(bucket, expiry, id);
        let Some(value) = tx.get(&old_index, false).await? else {
          return Ok(false);
        };
        let owner: serde_json::Value = decode(&value)?;
        if owner.get("l").and_then(serde_json::Value::as_str) != Some(lock) {
          return Ok(false);
        }
        // Reuse the requested expiry across retries, including an unknown
        // commit result. Never shorten a lease another renewal extended.
        if desired <= expiry {
          return Ok(true);
        }
        record["e"] = desired.into();
        tx.clear(&old_index);
        tx.set(new_index, &value);
        tx.set(
          status_key,
          &serde_json::to_vec(&record).map_err(custom_error)?,
        );
        Ok(true)
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| Error::Deadline)??,
    )
  }

  /// Requeue a stalled standalone job without releasing its admission slot.
  /// Grouped jobs and terminal failures require the remaining NuQ accounting.
  /// Use the upstream queue's configured shard and time bucket counts.
  pub async fn requeue_expired_standalone(
    &self,
    queue: &str,
    id: &str,
    buckets: NonZeroU32,
    expiry: i64,
    ready_shards: NonZeroU32,
  ) -> Result<bool, Error> {
    const MAX_STALLS: u32 = 9;
    if queue.is_empty() || queue.len() > 255 || id.is_empty() || id.len() > 1024 {
      return Err(Error::InvalidKey);
    }
    if expiry <= 0 || expiry >= unix_ms()? {
      return Ok(false);
    }
    let keys = Keyspace(queue);
    let shard = i64::from(time_bucket(id, ready_shards));
    let index = keys.lease(i64::from(time_bucket(id, buckets)), expiry, id);
    let status = keys.job_status(id);
    let metadata = keys.job_meta(id);
    let run = self.database.run(|tx, _| {
      let (index, status, metadata) = (&index, &status, &metadata);
      async move {
        let (Some(lease), Some(raw), Some(meta)) = tokio::try_join!(
          tx.get(index, false),
          tx.get(status, false),
          tx.get(metadata, false),
        )?
        else {
          return Ok(false);
        };
        let st: JobStatus = decode(&raw)?;
        let lease: serde_json::Value = decode(&lease)?;
        let meta: JobMeta = decode(&meta)?;
        if st.s != Status::Active
          || st.e != Some(expiry)
          || st.l.is_none()
          || st.l.as_deref() != lease.get("l").and_then(serde_json::Value::as_str)
          || st.st >= MAX_STALLS
          || meta.g.is_some()
        {
          return Ok(false);
        }
        let entry = Entry {
          i: id.to_owned(),
          o: meta.o,
          g: meta.g,
          k: meta.k,
          p: meta.p,
          f: meta.f,
          c: meta.c,
          to: meta.to,
        };
        push_ready(&tx, keys, shard, &entry)?;
        tx.clear(index);
        tx.set(
          status,
          &serde_json::to_vec(&serde_json::json!({
            "s": "queued", "st": st.st + 1,
          }))
          .map_err(custom_error)?,
        );
        Ok(true)
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| Error::Deadline)??,
    )
  }

  /// Claim the head of one ready shard using a fresh lease token. The caller
  /// supplies the configured shard and bucket counts. An incompatible head
  /// is left intact for the upstream worker to handle.
  pub async fn claim_standalone<T: serde::de::DeserializeOwned>(
    &self,
    queue: &str,
    shard: u32,
    ready_shards: NonZeroU32,
    buckets: NonZeroU32,
    lock: &str,
    ttl: Duration,
  ) -> Result<Option<ClaimedJob<T>>, Error> {
    if queue.is_empty()
      || queue.len() > 255
      || lock.is_empty()
      || lock.len() > 1024
      || shard >= ready_shards.get()
    {
      return Err(Error::InvalidKey);
    }
    let ttl_ms = i64::try_from(ttl.as_millis())
      .ok()
      .filter(|ms| *ms > 0)
      .ok_or(Error::InvalidTime)?;
    let keys = Keyspace(queue);
    let shard = i64::from(shard);
    let bounds = keys.ready_shard_range(shard);
    let mut range = RangeOption::from((bounds.start.as_slice(), bounds.end.as_slice()));
    range.limit = Some(1);
    let run = self.database.run(|tx, maybe_committed| {
      let range = &range;
      async move {
        // A blind retry could take the next job after an unknown commit.
        if maybe_committed.into() {
          return Err(custom_error(Error::UncertainClaim));
        }
        let heads = tx.get_range(range, 1, false).await?;
        let Some(head) = heads.first() else {
          return Ok(None);
        };
        let entry: Entry = decode(head.value())?;
        if entry.i.is_empty() || entry.i.len() > 1024 || entry.g.is_some() {
          return Err(custom_error(Error::InvalidReadyJob));
        }
        let meta_key = keys.job_meta(&entry.i);
        let status_key = keys.job_status(&entry.i);
        let (Some(meta), Some(status)) =
          tokio::try_join!(tx.get(&meta_key, false), tx.get(&status_key, false),)?
        else {
          return Err(custom_error(Error::IncompleteJob));
        };
        let meta: JobMeta = decode(&meta)?;
        let status: JobStatus = decode(&status)?;
        if status.s != Status::Queued
          || meta.g.is_some()
          || meta.dc == 0
          || meta.dc as usize > MAX_PAYLOAD_BYTES.div_ceil(CHUNK_BYTES)
          || entry.o != meta.o
          || entry.p != meta.p
          || entry.k != meta.k
          || entry.f != meta.f
          || entry.c != meta.c
          || entry.to != meta.to
        {
          return Err(custom_error(Error::InvalidReadyJob));
        }
        let mut data = Vec::new();
        for part in 0..meta.dc {
          let key = keys.job_data(&entry.i, i64::from(part));
          let Some(chunk) = tx.get(&key, false).await? else {
            return Err(custom_error(Error::IncompleteJob));
          };
          if chunk.is_empty()
            || chunk.len() > CHUNK_BYTES
            || data.len() + chunk.len() > MAX_PAYLOAD_BYTES
          {
            return Err(custom_error(Error::InvalidReadyJob));
          }
          data.extend_from_slice(&chunk);
        }
        let payload: T = decode(&data)?;
        let expiry = unix_ms()
          .map_err(custom_error)?
          .checked_add(ttl_ms)
          .ok_or_else(|| custom_error(Error::InvalidTime))?;
        let lease = keys.lease(i64::from(time_bucket(&entry.i, buckets)), expiry, &entry.i);
        tx.clear(head.key());
        tx.atomic_op(
          &keys.ready_shard_count(shard),
          &(-1i64).to_le_bytes(),
          MutationType::Add,
        );
        tx.set(
          &status_key,
          &serde_json::to_vec(&serde_json::json!({
            "s": "active", "l": lock, "e": expiry, "st": status.st,
          }))
          .map_err(custom_error)?,
        );
        tx.set(
          &lease,
          &serde_json::to_vec(&serde_json::json!({"l": lock})).map_err(custom_error)?,
        );
        Ok(Some(ClaimedJob {
          id: entry.i,
          lease_expires_at_ms: expiry,
          payload,
        }))
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| Error::Deadline)??,
    )
  }
}

impl Client {
  /// Publish one owned job. On an uncertain commit the caller can inspect or
  /// retry the same ID without appending another ready entry.
  pub async fn enqueue_standalone<T: Serialize>(
    &self,
    queue: &str,
    ready_shards: NonZeroU32,
    job: NewStandaloneJob<'_, T>,
  ) -> Result<bool, Error> {
    if queue.is_empty()
      || queue.len() > 255
      || job.id.is_empty()
      || job.id.len() > 1024
      || job.owner.is_some_and(|owner| owner.len() > 1024)
    {
      return Err(Error::InvalidKey);
    }
    let data = serde_json::to_vec(job.payload)?;
    if data.len() > MAX_PAYLOAD_BYTES {
      return Err(Error::PayloadTooLarge);
    }
    let keys = Keyspace(queue);
    let shard = i64::from(time_bucket(job.id, ready_shards));
    let entry = Entry {
      i: job.id.to_owned(),
      o: job.owner.map(normalize_owner_id).unwrap_or_default(),
      g: None,
      k: None,
      p: job.priority,
      f: if job.zero_data_retention { ZDR } else { 0 },
      c: unix_ms()?,
      to: None,
    };
    let meta = JobMeta {
      c: entry.c,
      p: entry.p,
      o: entry.o.clone(),
      g: None,
      k: None,
      f: entry.f,
      to: None,
      dc: u32::try_from(data.len().div_ceil(CHUNK_BYTES)).map_err(|_| Error::PayloadTooLarge)?,
    };
    let meta = serde_json::to_vec(&meta)?;
    let status_key = keys.job_status(job.id);
    let meta_key = keys.job_meta(job.id);
    let run = self.database.run(|tx, _| {
      let (data, entry, meta, status_key, meta_key) =
        (&data, &entry, &meta, &status_key, &meta_key);
      async move {
        match tokio::try_join!(tx.get(meta_key, false), tx.get(status_key, false))? {
          (Some(_), Some(_)) => return Ok(false),
          (None, None) => {}
          _ => return Err(custom_error(Error::IncompleteJob)),
        }
        for (part, chunk) in (0i64..).zip(data.chunks(CHUNK_BYTES)) {
          tx.set(&keys.job_data(&entry.i, part), chunk);
        }
        tx.set(meta_key, meta);
        tx.set(status_key, br#"{"s":"queued","st":0}"#);
        push_ready(&tx, keys, shard, entry)?;
        Ok(true)
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| Error::Deadline)??,
    )
  }

  /// The first finalization owns the terminal outcome and stored result.
  pub async fn finish_standalone(
    &self,
    queue: &str,
    id: &str,
    buckets: NonZeroU32,
    token: &str,
    outcome: Outcome<'_>,
  ) -> Result<bool, Error> {
    const SLOT_FLAGS: u8 = GATED | CRAWL_GATED | KEY_GATED;
    if queue.is_empty()
      || queue.len() > 255
      || id.is_empty()
      || id.len() > 1024
      || token.is_empty()
      || token.len() > 1024
    {
      return Err(Error::InvalidKey);
    }
    let (outcome_status, retention_ms) = match outcome {
      Outcome::Completed(_) => (Status::Completed, 3_600_000),
      Outcome::Failed(_) => (Status::Failed, 21_600_000),
    };
    let keys = Keyspace(queue);
    let bucket = i64::from(time_bucket(id, buckets));
    let status_key = keys.job_status(id);
    let metadata_key = keys.job_meta(id);
    let run = self.database.run(|tx, _| {
      let (status_key, metadata_key, outcome) = (&status_key, &metadata_key, &outcome);
      async move {
        let Some(status) = tx.get(status_key, false).await? else {
          return Ok(false);
        };
        let st: JobStatus = decode(&status)?;
        if st.l.as_deref() != Some(token) {
          return Ok(false);
        }
        if st.s == outcome_status {
          return Ok(true);
        }
        let Some(expiry) = st.e.filter(|_| st.s == Status::Active) else {
          return Ok(false);
        };
        let lease = keys.lease(bucket, expiry, id);
        let (Some(meta), Some(owner)) =
          tokio::try_join!(tx.get(metadata_key, false), tx.get(&lease, false),)?
        else {
          return Ok(false);
        };
        let meta: JobMeta = decode(&meta)?;
        let owner: serde_json::Value = decode(&owner)?;
        let now = unix_ms().map_err(custom_error)?;
        if expiry <= now || owner.get("l").and_then(serde_json::Value::as_str) != Some(token) {
          return Ok(false);
        }
        if meta.g.is_some() || meta.f & SLOT_FLAGS != 0 {
          return Err(custom_error(Error::UnsupportedFinalization));
        }
        let zdr = meta.f & ZDR != 0;
        match outcome {
          Outcome::Completed(Some(value)) if !zdr && !value.is_null() => {
            let bytes = serde_json::to_vec(value).map_err(custom_error)?;
            if bytes.len() > MAX_PAYLOAD_BYTES {
              return Err(custom_error(Error::ResultTooLarge));
            }
            for (part, chunk) in (0i64..).zip(bytes.chunks(CHUNK_BYTES)) {
              tx.set(&keys.job_returnvalue(id, part), chunk);
            }
          }
          Outcome::Failed(reason) => {
            let mut limit = reason.len().min(CHUNK_BYTES);
            while !reason.is_char_boundary(limit) {
              limit -= 1;
            }
            tx.set(&keys.job_failed_reason(id), &reason.as_bytes()[..limit]);
          }
          _ => {}
        }
        if zdr {
          let range = keys.job_data_range(id);
          tx.clear_range(&range.start, &range.end);
        }
        tx.clear(&lease);
        tx.set(&keys.job_expiry(bucket, now + retention_ms, id), b"");
        tx.set(
          status_key,
          &serde_json::to_vec(&serde_json::json!({
            "s": outcome_status, "l": token, "st": st.st, "fa": now,
          }))
          .map_err(custom_error)?,
        );
        Ok(true)
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| Error::Deadline)??,
    )
  }
}

fn push_ready(
  tx: &Transaction,
  keys: Keyspace<'_>,
  shard: i64,
  entry: &Entry,
) -> Result<(), FdbBindingError> {
  let mut key = keys.ready_prefix(shard, entry.p);
  let stamp_offset = u32::try_from(key.len()).map_err(custom_error)?;
  // The upstream layout places a ten-byte commit stamp before a two-byte
  // transaction-local suffix. Each of these transactions inserts one entry.
  key.extend_from_slice(&[0; 12]);
  key.extend_from_slice(&stamp_offset.to_le_bytes());
  tx.atomic_op(
    &key,
    &serde_json::to_vec(entry).map_err(custom_error)?,
    MutationType::SetVersionstampedKey,
  );
  tx.atomic_op(
    &keys.ready_shard_count(shard),
    &1i64.to_le_bytes(),
    MutationType::Add,
  );
  Ok(())
}

pub(crate) fn unix_ms() -> Result<i64, Error> {
  let time = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_err(|_| Error::InvalidTime)?;
  i64::try_from(time.as_millis()).map_err(|_| Error::InvalidTime)
}

pub(crate) fn custom_error(
  error: impl std::error::Error + Send + Sync + 'static,
) -> FdbBindingError {
  FdbBindingError::new_custom_error(Box::new(error))
}

pub(crate) fn decode<T: serde::de::DeserializeOwned>(value: &[u8]) -> Result<T, FdbBindingError> {
  serde_json::from_slice(value).map_err(custom_error)
}

/// Map a core transaction error into a binding error, preserving retryable
/// FoundationDB errors so `Database::run` retries conflicts and transients.
pub(crate) fn map_core(error: CoreError<FdbError>) -> FdbBindingError {
  match error {
    CoreError::Tx(error) => FdbBindingError::from(error),
    other => custom_error(other),
  }
}

impl CoreTx for Transaction {
  type Error = FdbError;

  async fn get(&self, key: &[u8], snapshot: bool) -> Result<Option<Vec<u8>>, Self::Error> {
    Ok(
      Transaction::get(self, key, snapshot)
        .await?
        .map(|value| value.as_ref().to_vec()),
    )
  }

  async fn get_range(
    &self,
    begin: &[u8],
    end: &[u8],
    limit: Option<usize>,
    snapshot: bool,
  ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Self::Error> {
    let mut range = RangeOption::from((begin, end));
    range.limit = limit;
    let rows = Transaction::get_range(self, &range, 1, snapshot).await?;
    Ok(
      rows
        .iter()
        .map(|kv| (kv.key().to_vec(), kv.value().to_vec()))
        .collect(),
    )
  }

  async fn get_read_version(&self) -> Result<i64, Self::Error> {
    Transaction::get_read_version(self).await
  }

  fn set(&self, key: &[u8], value: &[u8]) {
    Transaction::set(self, key, value);
  }

  fn clear(&self, key: &[u8]) {
    Transaction::clear(self, key);
  }

  fn clear_range(&self, begin: &[u8], end: &[u8]) {
    Transaction::clear_range(self, begin, end);
  }

  fn add(&self, key: &[u8], delta: i64) {
    Transaction::atomic_op(self, key, &delta.to_le_bytes(), MutationType::Add);
  }

  fn set_versionstamped_key(&self, prefix: &[u8], value: &[u8], suffix: &[u8]) {
    let mut key = prefix.to_vec();
    let offset = u32::try_from(key.len()).unwrap_or(0);
    key.extend_from_slice(&[0u8; 10]);
    key.extend_from_slice(suffix);
    key.extend_from_slice(&offset.to_le_bytes());
    Transaction::atomic_op(self, &key, value, MutationType::SetVersionstampedKey);
  }
}
