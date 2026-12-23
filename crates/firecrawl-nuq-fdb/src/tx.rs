//! Transaction abstraction shared by the FoundationDB adapter and the
//! in-memory test transaction. Every operation on a queue runs inside one
//! read/write transaction and is retried by the adapter on conflicts.
#![allow(async_fn_in_trait)]

use std::cell::RefCell;
use std::collections::BTreeMap;

/// Errors produced by the transaction layer.
#[derive(Debug, thiserror::Error)]
pub enum Error<E: std::error::Error + 'static> {
  #[error("FoundationDB transaction failed: {0}")]
  Tx(#[source] E),
  #[error("invalid NuQ queue or job ID")]
  InvalidKey,
  #[error("NuQ job id already exists in queue: {0}")]
  DuplicateJob(String),
  #[error("incomplete NuQ job record")]
  IncompleteJob,
  #[error("invalid NuQ job record: {0}")]
  InvalidRecord(#[from] serde_json::Error),
  #[error("NuQ queue is full: pending {pending} exceeds cap {cap}")]
  QueueFull { pending: i64, cap: i64 },
  #[error("NuQ job exceeds the inline payload limit")]
  PayloadTooLarge,
  #[error("NuQ return value exceeds the inline payload limit")]
  ResultTooLarge,
  #[error("NuQ job data is missing")]
  MissingData,
  #[error("NuQ key-gated entry is missing API key id")]
  MissingKeyId,
  #[error("NuQ crawl-gated entry is missing group id")]
  MissingGroupId,
  #[error("NuQ batch jobs must share one owner")]
  MixedOwners,
  #[error("invalid lease expiry or clock")]
  InvalidTime,
  #[error("NuQ ready record is invalid")]
  InvalidReadyJob,
  #[error("Corrupt NuQ FDB group metadata")]
  CorruptGroup,
}

impl<E: std::error::Error + 'static> Error<E> {
  pub fn is_tx(&self) -> bool {
    matches!(self, Self::Tx(_))
  }
}

/// Current wall-clock time in Unix milliseconds as a core error.
pub fn now_ms<E: std::error::Error + 'static>() -> Result<i64, Error<E>> {
  let time = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_err(|_| Error::InvalidTime)?;
  i64::try_from(time.as_millis()).map_err(|_| Error::InvalidTime)
}

/// A minimal transaction interface matching the operations used by the NuQ
/// FoundationDB backend. Keys and values are raw bytes.
pub trait Tx {
  type Error: std::error::Error + 'static;

  async fn get(&self, key: &[u8], snapshot: bool) -> Result<Option<Vec<u8>>, Self::Error>;
  async fn get_range(
    &self,
    begin: &[u8],
    end: &[u8],
    limit: Option<usize>,
    snapshot: bool,
  ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Self::Error>;
  async fn get_read_version(&self) -> Result<i64, Self::Error>;
  fn set(&self, key: &[u8], value: &[u8]);
  fn clear(&self, key: &[u8]);
  fn clear_range(&self, begin: &[u8], end: &[u8]);
  fn add(&self, key: &[u8], delta: i64);
  /// Append a versionstamped key mutation: the committed key is
  /// `prefix + versionstamp(10 bytes) + suffix`.
  fn set_versionstamped_key(&self, prefix: &[u8], value: &[u8], suffix: &[u8]);
}

/// Per-transaction-attempt context. The user version suffix makes ready and
/// done keys unique within one transaction and resets when the adapter retries.
#[derive(Debug, Default)]
pub struct TxContext {
  pub uv: u16,
}

impl TxContext {
  pub fn new() -> Self {
    Self::default()
  }
  pub fn uv_suffix(&mut self) -> [u8; 2] {
    let suffix = self.uv.to_be_bytes();
    self.uv = self.uv.wrapping_add(1);
    suffix
  }
}

#[derive(Debug, Clone, Default)]
struct MockState {
  data: BTreeMap<Vec<u8>, Vec<u8>>,
  version: u64,
}

/// Point-in-time copy of a [`MockTx`] used by tests to emulate an aborted
/// FoundationDB transaction (discarding every write from the attempt).
#[derive(Debug, Clone, Default)]
pub struct MockTxSnapshot {
  data: BTreeMap<Vec<u8>, Vec<u8>>,
  version: u64,
}

/// In-memory transaction used by the portable unit tests. It resolves
/// versionstamped keys with a synthetic, monotonically increasing versionstamp
/// and ignores snapshot flags (there are no concurrent transactions).
#[derive(Debug, Default)]
pub struct MockTx {
  state: RefCell<MockState>,
}

impl MockTx {
  pub fn new() -> Self {
    Self::default()
  }
  pub fn get_raw(&self, key: &[u8]) -> Option<Vec<u8>> {
    self.state.borrow().data.get(key).cloned()
  }
  pub fn put_raw(&self, key: Vec<u8>, value: Vec<u8>) {
    self.state.borrow_mut().data.insert(key, value);
  }
  pub fn remove_raw(&self, key: &[u8]) {
    self.state.borrow_mut().data.remove(key);
  }
  pub fn len(&self) -> usize {
    self.state.borrow().data.len()
  }
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }
  pub fn entries(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
    self
      .state
      .borrow()
      .data
      .iter()
      .map(|(k, v)| (k.clone(), v.clone()))
      .collect()
  }
  pub fn range(&self, begin: &[u8], end: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    self
      .state
      .borrow()
      .data
      .range(begin.to_vec()..end.to_vec())
      .map(|(k, v)| (k.clone(), v.clone()))
      .collect()
  }
  pub fn bump_version(&self) -> u64 {
    let mut state = self.state.borrow_mut();
    state.version = state.version.wrapping_add(1);
    state.version
  }
  pub fn snapshot(&self) -> MockTxSnapshot {
    let state = self.state.borrow();
    MockTxSnapshot {
      data: state.data.clone(),
      version: state.version,
    }
  }
  pub fn restore(&self, snapshot: MockTxSnapshot) {
    *self.state.borrow_mut() = MockState {
      data: snapshot.data,
      version: snapshot.version,
    };
  }
}

impl Tx for MockTx {
  type Error = std::convert::Infallible;

  async fn get(&self, key: &[u8], _snapshot: bool) -> Result<Option<Vec<u8>>, Self::Error> {
    Ok(self.get_raw(key))
  }

  async fn get_range(
    &self,
    begin: &[u8],
    end: &[u8],
    limit: Option<usize>,
    _snapshot: bool,
  ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Self::Error> {
    let mut rows = self.range(begin, end);
    if let Some(limit) = limit {
      rows.truncate(limit);
    }
    Ok(rows)
  }

  async fn get_read_version(&self) -> Result<i64, Self::Error> {
    let version = self.state.borrow().version;
    Ok(i64::try_from(version).unwrap_or(i64::MAX))
  }

  fn set(&self, key: &[u8], value: &[u8]) {
    self
      .state
      .borrow_mut()
      .data
      .insert(key.to_vec(), value.to_vec());
  }

  fn clear(&self, key: &[u8]) {
    self.state.borrow_mut().data.remove(key);
  }

  fn clear_range(&self, begin: &[u8], end: &[u8]) {
    let mut state = self.state.borrow_mut();
    let keys: Vec<Vec<u8>> = state
      .data
      .range(begin.to_vec()..end.to_vec())
      .map(|(k, _)| k.clone())
      .collect();
    for key in keys {
      state.data.remove(&key);
    }
  }

  fn add(&self, key: &[u8], delta: i64) {
    let mut state = self.state.borrow_mut();
    let current = state
      .data
      .get(key)
      .map(|value| firecrawl_queue::nuq_wire::decode_i64(value))
      .unwrap_or_default();
    let next = current.wrapping_add(delta);
    state.data.insert(key.to_vec(), next.to_le_bytes().to_vec());
  }

  fn set_versionstamped_key(&self, prefix: &[u8], value: &[u8], suffix: &[u8]) {
    let version = self.bump_version();
    let mut key = Vec::with_capacity(prefix.len() + 12);
    key.extend_from_slice(prefix);
    // 10-byte versionstamp: 8-byte commit version followed by 2 bytes of
    // transaction batch order, then the 2-byte user version suffix.
    key.extend_from_slice(&version.to_be_bytes());
    key.extend_from_slice(&[0u8, 0u8]);
    key.extend_from_slice(suffix);
    self.put_raw(key, value.to_vec());
  }
}
