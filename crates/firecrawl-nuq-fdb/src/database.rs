use firecrawl_queue::nuq_wire::{JobMeta, JobStatus, Keyspace};
use foundationdb::{Database, FdbError, options::DatabaseOption};
use serde::Serialize;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("FoundationDB operation failed: {0}")]
  Database(#[from] FdbError),
  #[error("FoundationDB read exceeded its deadline")]
  Deadline,
  #[error("invalid cluster path")]
  ClusterPath,
  #[error("invalid NuQ queue or job ID")]
  InvalidKey,
  #[error("incomplete NuQ job record")]
  IncompleteJob,
  #[error("invalid NuQ job record: {0}")]
  InvalidRecord(#[from] serde_json::Error),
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

/// The caller owns the FoundationDB network lifecycle. A single client may
/// serve multiple reads. Each operation uses its own transaction.
pub struct Client {
  database: Database,
  deadline: Duration,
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
    Ok(Self { database, deadline })
  }

  pub async fn read_version(&self) -> Result<i64, Error> {
    let transaction = self.database.create_trx()?;
    Ok(
      tokio::time::timeout(self.deadline, transaction.get_read_version())
        .await
        .map_err(|_| Error::Deadline)??,
    )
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
}
