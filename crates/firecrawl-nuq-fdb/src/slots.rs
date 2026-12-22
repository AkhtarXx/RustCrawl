//! Live FoundationDB adapter for external-slot transactions and promotion.
//! Ported from `services/worker/nuq-fdb/slots.ts` (pinned 2d4c814).

use crate::database::{Client, Error as DbError, custom_error, unix_ms};
use crate::ops::{Held, OpsCtx, release_slots_and_promote};
use crate::queue::QueueConfig;
use crate::tx::{Error as CoreError, Tx as FdbTx, TxContext};
use firecrawl_queue::nuq_slots::{Error as SlotError, Slots, Transaction as SlotTransaction};
use firecrawl_queue::nuq_wire::{Entry, GATED, Keyspace};
use foundationdb::{FdbBindingError, FdbError, Transaction};

fn map_core(error: CoreError<FdbError>) -> FdbBindingError {
  match error {
    CoreError::Tx(error) => FdbBindingError::from(error),
    other => custom_error(other),
  }
}

fn map_slot_error(error: SlotError<FdbBindingError>) -> FdbBindingError {
  match error {
    SlotError::Database(error) => error,
    SlotError::Record(error) => custom_error(error),
    SlotError::Expiry => custom_error(DbError::InvalidTime),
  }
}

/// Adapts one live FoundationDB transaction to the portable slot transaction
/// trait. Releasing a slot promotes pending jobs through the full gate chain
/// in the same transaction.
pub struct FdbSlotTx<'a> {
  pub tx: &'a Transaction,
  pub ready_shards: std::num::NonZeroU32,
  pub team_pending_shards: std::num::NonZeroU32,
  pub buckets: std::num::NonZeroU32,
}

impl std::fmt::Debug for FdbSlotTx<'_> {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.debug_struct("FdbSlotTx").finish_non_exhaustive()
  }
}

impl SlotTransaction for FdbSlotTx<'_> {
  type Error = FdbBindingError;

  async fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error> {
    FdbTx::get(self.tx, key, false)
      .await
      .map_err(FdbBindingError::from)
  }
  fn set(&mut self, key: Vec<u8>, value: Vec<u8>) {
    FdbTx::set(self.tx, &key, &value);
  }
  fn clear(&mut self, key: &[u8]) {
    FdbTx::clear(self.tx, key);
  }
  fn add(&mut self, key: Vec<u8>, delta: i64) {
    FdbTx::add(self.tx, &key, delta);
  }
  async fn release_or_promote(
    &mut self,
    ks: Keyspace<'_>,
    owner: &str,
    now: i64,
  ) -> Result<(), Self::Error> {
    let ctx = OpsCtx {
      ks,
      ready_shards: self.ready_shards,
      buckets: self.buckets,
      team_pending_shards: self.team_pending_shards,
    };
    let entry = Entry {
      i: String::new(),
      o: owner.to_owned(),
      g: None,
      k: None,
      p: 0,
      f: GATED,
      c: 0,
      to: None,
    };
    let mut txc = TxContext::new();
    release_slots_and_promote(
      self.tx,
      ctx,
      &entry,
      Held {
        team: true,
        key: false,
        crawl: false,
      },
      now,
      &mut txc,
    )
    .await
    .map_err(map_core)
  }
}

impl Client {
  /// Acquire or renew an external slot for `holder`. With a limit, reject new
  /// holders when the team is full; existing holders only renew their expiry.
  pub async fn slot_acquire(
    &self,
    config: &QueueConfig,
    team: &str,
    holder: &str,
    ttl_ms: i64,
    limit: Option<i64>,
  ) -> Result<bool, DbError> {
    if config.name.is_empty()
      || config.name.len() > 255
      || holder.is_empty()
      || holder.len() > 1024
      || ttl_ms <= 0
    {
      return Err(DbError::InvalidKey);
    }
    let config = config.clone();
    let team = team.to_owned();
    let holder = holder.to_owned();
    let run = self.database.run(|tx, _| {
      let config = config.clone();
      let team = team.clone();
      let holder = holder.clone();
      async move {
        let slots = Slots {
          keys: Keyspace(&config.name),
          buckets: config.buckets,
        };
        let mut adapter = FdbSlotTx {
          tx: &*tx,
          ready_shards: config.ready_shards,
          team_pending_shards: config.team_pending_shards,
          buckets: config.buckets,
        };
        let now = unix_ms().map_err(custom_error)?;
        slots
          .acquire(&mut adapter, &team, &holder, now, ttl_ms, limit)
          .await
          .map_err(map_slot_error)
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| DbError::Deadline)??,
    )
  }

  /// Release an external slot, handing it to a pending job when one exists.
  pub async fn slot_release(
    &self,
    config: &QueueConfig,
    team: &str,
    holder: &str,
  ) -> Result<bool, DbError> {
    if config.name.is_empty() || config.name.len() > 255 || holder.len() > 1024 {
      return Err(DbError::InvalidKey);
    }
    let config = config.clone();
    let team = team.to_owned();
    let holder = holder.to_owned();
    let run = self.database.run(|tx, _| {
      let config = config.clone();
      let team = team.clone();
      let holder = holder.clone();
      async move {
        let slots = Slots {
          keys: Keyspace(&config.name),
          buckets: config.buckets,
        };
        let mut adapter = FdbSlotTx {
          tx: &*tx,
          ready_shards: config.ready_shards,
          team_pending_shards: config.team_pending_shards,
          buckets: config.buckets,
        };
        let now = unix_ms().map_err(custom_error)?;
        slots
          .release(&mut adapter, &team, &holder, now)
          .await
          .map_err(map_slot_error)
      }
    });
    Ok(
      tokio::time::timeout(self.deadline, run)
        .await
        .map_err(|_| DbError::Deadline)??,
    )
  }

  /// Release expired external slots (up to 50 per bucket per pass).
  pub async fn slot_sweep(&self, config: &QueueConfig, now: i64) -> Result<usize, DbError> {
    let slots = Slots {
      keys: Keyspace(&config.name),
      buckets: config.buckets,
    };
    let mut released = 0usize;
    for bucket in 0..config.buckets.get() {
      let range = slots.scan(bucket, now);
      let tx = self.database.create_trx()?;
      let due = tokio::time::timeout(
        self.deadline,
        FdbTx::get_range(&tx, &range.start, &range.end, Some(50), true),
      )
      .await
      .map_err(|_| DbError::Deadline)??;
      for (key, _) in due {
        let parts: Vec<foundationdb_tuple::Element<'_>> =
          foundationdb_tuple::unpack(&key).map_err(|_| DbError::InvalidKey)?;
        // The key layout is (nuq, queue, "xsexp", bucket, expiry, holder).
        let expiry = match parts.as_slice() {
          [
            _,
            _,
            _,
            _,
            foundationdb_tuple::Element::Int(expiry),
            foundationdb_tuple::Element::String(_),
          ] => *expiry,
          _ => continue,
        };
        let Some(holder) = slots.keys.unpack_id(&key, 0) else {
          continue;
        };
        let item_config = config.clone();
        let item_key = key.clone();
        let run = self.database.run(|tx, _| {
          let config = item_config.clone();
          let holder = holder.clone();
          let key = item_key.clone();
          async move {
            let slots = Slots {
              keys: Keyspace(&config.name),
              buckets: config.buckets,
            };
            let mut adapter = FdbSlotTx {
              tx: &*tx,
              ready_shards: config.ready_shards,
              team_pending_shards: config.team_pending_shards,
              buckets: config.buckets,
            };
            let expired = slots
              .expire(&mut adapter, &holder, expiry, now)
              .await
              .map_err(map_slot_error)?;
            if !expired {
              adapter.clear(&key);
            }
            Ok(expired)
          }
        });
        let expired = tokio::time::timeout(self.deadline, run)
          .await
          .map_err(|_| DbError::Deadline)??;
        if expired {
          released += 1;
        }
      }
    }
    Ok(released)
  }
}
