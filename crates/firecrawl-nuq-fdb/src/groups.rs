//! NuQ FoundationDB group metadata, per-owner listing and cancellation.
//! Ported from `services/worker/nuq-fdb/groups.ts` (pinned 2d4c814).

use crate::ops::encode;
use crate::tx::{Error, Tx};
use firecrawl_queue::nuq_wire::{GroupMeta, GroupStatus, Keyspace, normalize_owner_id};
use serde::{Deserialize, Serialize};

pub const DEFAULT_GROUP_TTL_MS: i64 = 86_400_000;

/// Optional upstream scheduling values stored with a group. A 24-hour
/// retention period is used when the caller omits a TTL.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupOptions {
  pub ttl_ms: Option<i64>,
  pub max_concurrency: Option<f64>,
  pub delay_seconds: Option<f64>,
}

/// Public group shape returned by listing and creation helpers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GroupSummary {
  pub id: String,
  pub status: GroupStatus,
  pub created_at_ms: i64,
  pub owner_id: String,
  pub ttl: i64,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub expires_at_ms: Option<i64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub max_concurrency: Option<f64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub delay_seconds: Option<f64>,
}

impl GroupSummary {
  pub fn from_meta(id: &str, meta: &GroupMeta) -> Self {
    Self {
      id: id.to_owned(),
      status: meta.s,
      created_at_ms: meta.c,
      owner_id: meta.o.clone(),
      ttl: meta.t,
      expires_at_ms: meta.x,
      max_concurrency: meta.m,
      delay_seconds: meta.d,
    }
  }
}

pub fn group_keys<'a>(
  queue: &'a str,
  id: &str,
) -> Result<Keyspace<'a>, Error<std::convert::Infallible>> {
  if queue.is_empty() || queue.len() > 255 || id.is_empty() || id.len() > 1024 {
    return Err(Error::InvalidKey);
  }
  Ok(Keyspace(queue))
}

/// Store a group's metadata and owner index together. Existing group IDs
/// return the persisted configuration, including across unknown commits.
pub async fn create_group_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  id: &str,
  owner: &str,
  options: GroupOptions,
  now: i64,
) -> Result<GroupMeta, Error<T::Error>> {
  if owner.len() > 1024 {
    return Err(Error::InvalidKey);
  }
  let key = ks.group_meta(id);
  let owner = normalize_owner_id(owner);
  let index = ks.ongoing_group(&owner, id);
  let proposed = GroupMeta {
    o: owner,
    c: now,
    t: options.ttl_ms.unwrap_or(DEFAULT_GROUP_TTL_MS),
    s: GroupStatus::Active,
    m: options.max_concurrency.filter(|n| n.is_finite()),
    d: options.delay_seconds.filter(|n| n.is_finite()),
    x: None,
  };
  if let Some(existing) = tx.get(&key, false).await.map_err(Error::Tx)? {
    return serde_json::from_slice(&existing).map_err(|_| Error::CorruptGroup);
  }
  tx.set(&key, &encode(&proposed)?);
  tx.set(&index, &encode(&serde_json::json!({ "c": now }))?);
  Ok(proposed)
}

/// Read a group's metadata; corrupt records read as absent, matching the
/// TypeScript `getGroup` path.
pub async fn read_group_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  id: &str,
) -> Result<Option<GroupMeta>, Error<T::Error>> {
  let key = ks.group_meta(id);
  let value = tx.get(&key, true).await.map_err(Error::Tx)?;
  Ok(value.and_then(|buf| serde_json::from_slice(&buf).ok()))
}

/// Mark an active group cancelled, remove it from the owner index, and persist
/// the work item for an upstream cancellation sweeper.
pub async fn cancel_group_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  id: &str,
) -> Result<bool, Error<T::Error>> {
  let key = ks.group_meta(id);
  let task = ks.task_group_cancel(id);
  let Some(bytes) = tx.get(&key, false).await.map_err(Error::Tx)? else {
    return Ok(false);
  };
  let Ok(meta) = serde_json::from_slice::<GroupMeta>(&bytes) else {
    return Ok(false);
  };
  if meta.s != GroupStatus::Active {
    return Ok(false);
  }
  let updated = GroupMeta {
    s: GroupStatus::Cancelled,
    ..meta.clone()
  };
  tx.set(&key, &encode(&updated)?);
  tx.set(&task, b"");
  tx.clear(&ks.ongoing_group(&meta.o, id));
  Ok(true)
}

/// List active groups for one owner from the owner index.
pub async fn ongoing_by_owner_core<T: Tx>(
  tx: &T,
  ks: Keyspace<'_>,
  owner: &str,
) -> Result<Vec<GroupSummary>, Error<T::Error>> {
  let owner = normalize_owner_id(owner);
  let range = ks.ongoing_group_range(&owner);
  let rows = tx
    .get_range(&range.start, &range.end, None, true)
    .await
    .map_err(Error::Tx)?;
  let mut out = Vec::new();
  for (key, _) in rows {
    let Some(gid) = ks.unpack_id(&key, 0) else {
      continue;
    };
    let meta = tx
      .get(&ks.group_meta(&gid), true)
      .await
      .map_err(Error::Tx)?;
    if let Some(meta) = meta.and_then(|buf| serde_json::from_slice::<GroupMeta>(&buf).ok())
      && meta.s == GroupStatus::Active
    {
      out.push(GroupSummary::from_meta(&gid, &meta));
    }
  }
  Ok(out)
}

#[cfg(feature = "native")]
mod native {
  use super::*;
  use crate::database::{Client, Error as DbError, custom_error, decode, unix_ms};
  use foundationdb::FdbBindingError;

  fn map_core(error: Error<foundationdb::FdbError>) -> FdbBindingError {
    match error {
      Error::Tx(error) => FdbBindingError::from(error),
      other => custom_error(other),
    }
  }

  impl Client {
    /// Store a group's metadata and owner index together. Existing group IDs
    /// return the persisted configuration, including across unknown commits.
    pub async fn create_group(
      &self,
      queue: &str,
      id: &str,
      owner: &str,
      options: GroupOptions,
    ) -> Result<GroupMeta, DbError> {
      let ks = group_keys(queue, id).map_err(|_| DbError::InvalidKey)?;
      let now = unix_ms()?;
      let run = self.database.run(|tx, _| {
        let ks = ks;
        let options = GroupOptions {
          ttl_ms: options.ttl_ms,
          max_concurrency: options.max_concurrency,
          delay_seconds: options.delay_seconds,
        };
        async move {
          create_group_core(&*tx, ks, id, owner, options, now)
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

    pub async fn read_group(&self, queue: &str, id: &str) -> Result<Option<GroupMeta>, DbError> {
      let key = group_keys(queue, id)
        .map_err(|_| DbError::InvalidKey)?
        .group_meta(id);
      let tx = self.database.create_trx()?;
      let value = tokio::time::timeout(self.deadline, tx.get(&key, true))
        .await
        .map_err(|_| DbError::Deadline)??;
      Ok(value.as_deref().map(serde_json::from_slice).transpose()?)
    }

    /// Mark an active group cancelled, remove it from the owner index, and
    /// persist the work item for an upstream cancellation sweeper.
    pub async fn cancel_group(&self, queue: &str, id: &str) -> Result<bool, DbError> {
      let ks = group_keys(queue, id).map_err(|_| DbError::InvalidKey)?;
      let run = self
        .database
        .run(|tx, _| async move { cancel_group_core(&*tx, ks, id).await.map_err(map_core) });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    /// List the active groups owned by `owner` (normalized like enqueue).
    pub async fn list_groups(
      &self,
      queue: &str,
      owner: &str,
    ) -> Result<Vec<GroupSummary>, DbError> {
      if queue.is_empty() || queue.len() > 255 || owner.len() > 1024 {
        return Err(DbError::InvalidKey);
      }
      let ks = Keyspace(queue);
      let run = self.database.run(|tx, _| async move {
        ongoing_by_owner_core(&*tx, ks, owner)
          .await
          .map_err(map_core)
      });
      Ok(
        tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??,
      )
    }

    /// Read and decode a single group, mapping malformed records to `None`.
    #[allow(dead_code)]
    pub(crate) async fn read_group_lenient(
      &self,
      queue: &str,
      id: &str,
    ) -> Result<Option<GroupMeta>, DbError> {
      let key = group_keys(queue, id)
        .map_err(|_| DbError::InvalidKey)?
        .group_meta(id);
      let tx = self.database.create_trx()?;
      let value = tokio::time::timeout(self.deadline, tx.get(&key, true))
        .await
        .map_err(|_| DbError::Deadline)??;
      Ok(value.and_then(|buf| decode(&buf).ok()))
    }
  }
}
