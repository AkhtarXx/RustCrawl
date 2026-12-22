use crate::database::{Client, Error, custom_error, decode, unix_ms};
use firecrawl_queue::nuq_wire::{GroupMeta, GroupStatus, Keyspace, normalize_owner_id};
use serde::Deserialize;

/// Optional upstream scheduling values stored with a group. A 24-hour
/// retention period is used when the caller omits a TTL.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupOptions {
  pub ttl_ms: Option<i64>,
  pub max_concurrency: Option<f64>,
  pub delay_seconds: Option<f64>,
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
  ) -> Result<GroupMeta, Error> {
    if owner.len() > 1024 {
      return Err(Error::InvalidKey);
    }
    let keys = group_keys(queue, id)?;
    let key = keys.group_meta(id);
    let owner = normalize_owner_id(owner);
    let index = keys.ongoing_group(&owner, id);
    let now = unix_ms()?;
    let proposed = GroupMeta {
      o: owner,
      c: now,
      t: options.ttl_ms.unwrap_or(86_400_000),
      s: GroupStatus::Active,
      m: options.max_concurrency.filter(|n| n.is_finite()),
      d: options.delay_seconds.filter(|n| n.is_finite()),
      x: None,
    };
    let bytes = serde_json::to_vec(&proposed)?;
    let index_bytes = serde_json::to_vec(&serde_json::json!({"c":now}))?;
    let run = self.database.run(|tx, _| {
      let (key, bytes, index, index_bytes, proposed) =
        (&key, &bytes, &index, &index_bytes, &proposed);
      async move {
        if let Some(existing) = tx.get(key, false).await? {
          return decode(&existing);
        }
        tx.set(key, bytes);
        tx.set(index, index_bytes);
        Ok(proposed.clone())
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| Error::Deadline)??,
    )
  }

  pub async fn read_group(&self, queue: &str, id: &str) -> Result<Option<GroupMeta>, Error> {
    let key = group_keys(queue, id)?.group_meta(id);
    let tx = self.database.create_trx()?;
    let value = tokio::time::timeout(self.deadline, tx.get(&key, true))
      .await
      .map_err(|_| Error::Deadline)??;
    Ok(value.as_deref().map(serde_json::from_slice).transpose()?)
  }

  /// Mark an active group cancelled, remove it from the owner index, and
  /// persist the work item for an upstream cancellation sweeper.
  pub async fn cancel_group(&self, queue: &str, id: &str) -> Result<bool, Error> {
    let keys = group_keys(queue, id)?;
    let key = keys.group_meta(id);
    let task = keys.task_group_cancel(id);
    let run = self.database.run(|tx, _| {
      let (key, task) = (&key, &task);
      async move {
        let Some(bytes) = tx.get(key, false).await? else {
          return Ok(false);
        };
        let mut record: serde_json::Value = decode(&bytes)?;
        let meta: GroupMeta = serde_json::from_value(record.clone()).map_err(custom_error)?;
        if meta.s != GroupStatus::Active {
          return Ok(false);
        }
        record["s"] = "cancelled".into();
        tx.set(key, &serde_json::to_vec(&record).map_err(custom_error)?);
        tx.set(task, b"");
        tx.clear(&keys.ongoing_group(&meta.o, id));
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

fn group_keys<'a>(queue: &'a str, id: &str) -> Result<Keyspace<'a>, Error> {
  if queue.is_empty() || queue.len() > 255 || id.is_empty() || id.len() > 1024 {
    return Err(Error::InvalidKey);
  }
  Ok(Keyspace(queue))
}
