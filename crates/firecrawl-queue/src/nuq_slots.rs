//! External-slot transactions for the optional NuQ wire layer.
//! A database adapter must run each operation inside one read/write transaction.
//! Discard all writes on error, and retry from the beginning on a conflict.
//! This is separate from the Redis semaphore used by the default server.
#![allow(async_fn_in_trait)]
use crate::nuq_wire::{Keyspace, decode_i64, normalize_owner_id, time_bucket};
use foundationdb_tuple::pack;
use serde::{Deserialize, Serialize};
use std::{num::NonZeroU32, ops::Range};

/// Reads used for admission and renewal must add a read conflict range.
/// `release_or_promote` must release the team slot and, in the same
/// transaction, hand it to a pending job through the normal promotion chain
/// (decrementing both active counters when no job inherits the slot).
pub trait Transaction {
  type Error;
  async fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error>;
  fn set(&mut self, key: Vec<u8>, value: Vec<u8>);
  fn clear(&mut self, key: &[u8]);
  fn add(&mut self, key: Vec<u8>, delta: i64);
  async fn release_or_promote(
    &mut self,
    ks: Keyspace<'_>,
    owner: &str,
    now: i64,
  ) -> Result<(), Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error<E> {
  #[error("transaction failed")]
  Database(E),
  #[error("external slot record is invalid")]
  Record(#[from] serde_json::Error),
  #[error("invalid external slot expiry")]
  Expiry,
}

#[derive(Serialize, Deserialize)]
struct Expiry {
  e: i64,
}
#[derive(Serialize, Deserialize)]
struct Owner {
  t: String,
}

#[derive(Debug, Clone, Copy)]
pub struct Slots<'a> {
  pub keys: Keyspace<'a>,
  pub buckets: NonZeroU32,
}

impl Slots<'_> {
  fn holder(&self, owner: &str, id: &str) -> Vec<u8> {
    pack(&("nuq", self.keys.0, "xs", owner, id))
  }
  fn expiry(&self, id: &str, expiry: i64) -> Vec<u8> {
    pack(&(
      "nuq",
      self.keys.0,
      "xsexp",
      i64::from(time_bucket(id, self.buckets)),
      expiry,
      id,
    ))
  }
  pub fn scan(&self, bucket: u32, until: i64) -> Range<Vec<u8>> {
    let b = i64::from(bucket);
    pack(&("nuq", self.keys.0, "xsexp", b))..pack(&("nuq", self.keys.0, "xsexp", b, until))
  }
  async fn current<T: Transaction>(tx: &mut T, key: &[u8]) -> Result<Option<i64>, Error<T::Error>> {
    let value = tx.get(key).await.map_err(Error::Database)?;
    Ok(
      value
        .as_deref()
        .map(serde_json::from_slice::<Expiry>)
        .transpose()?
        .map(|v| v.e),
    )
  }
  pub async fn acquire<T: Transaction>(
    &self,
    tx: &mut T,
    team: &str,
    id: &str,
    now: i64,
    ttl: i64,
    limit: Option<i64>,
  ) -> Result<bool, Error<T::Error>> {
    let expiry = now
      .checked_add(ttl)
      .filter(|v| *v > now)
      .ok_or(Error::Expiry)?;
    let owner = normalize_owner_id(team);
    let key = self.holder(&owner, id);
    let prior = Self::current(tx, &key).await?;
    if prior.is_none()
      && let Some(cap) = limit
    {
      let active = tx
        .get(&self.keys.team_active(&owner))
        .await
        .map_err(Error::Database)?;
      if decode_i64(active.as_deref().unwrap_or_default()) >= cap {
        return Ok(false);
      }
    }
    let value = serde_json::to_vec(&Expiry { e: expiry })?;
    let index = serde_json::to_vec(&Owner { t: owner.clone() })?;
    if let Some(old) = prior {
      tx.clear(&self.expiry(id, old));
    } else {
      tx.add(self.keys.team_active(&owner), 1);
      tx.add(self.keys.team_active_index(&owner), 1);
    }
    tx.set(key, value);
    tx.set(self.expiry(id, expiry), index);
    Ok(true)
  }
  pub async fn release<T: Transaction>(
    &self,
    tx: &mut T,
    team: &str,
    id: &str,
    now: i64,
  ) -> Result<bool, Error<T::Error>> {
    let owner = normalize_owner_id(team);
    let key = self.holder(&owner, id);
    let Some(old) = Self::current(tx, &key).await? else {
      return Ok(false);
    };
    tx.clear(&key);
    tx.clear(&self.expiry(id, old));
    tx.release_or_promote(self.keys, &owner, now)
      .await
      .map_err(Error::Database)?;
    Ok(true)
  }
  /// Re-read an index discovered by an earlier snapshot scan. A renewal
  /// between the scan and this transaction must never release the new slot.
  pub async fn expire<T: Transaction>(
    &self,
    tx: &mut T,
    id: &str,
    expiry: i64,
    now: i64,
  ) -> Result<bool, Error<T::Error>> {
    if expiry >= now {
      return Ok(false);
    }
    let key = self.expiry(id, expiry);
    let Some(raw) = tx.get(&key).await.map_err(Error::Database)? else {
      return Ok(false);
    };
    let owner = serde_json::from_slice::<Owner>(&raw)?.t;
    if Self::current(tx, &self.holder(&owner, id)).await? != Some(expiry) {
      tx.clear(&key);
      return Ok(false);
    }
    self.release(tx, &owner, id, now).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{cell::RefCell, collections::BTreeMap, convert::Infallible};
  #[derive(Default)]
  struct Tx(RefCell<BTreeMap<Vec<u8>, Vec<u8>>>);
  impl Transaction for Tx {
    type Error = Infallible;
    async fn get(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>, Self::Error> {
      Ok(self.0.borrow().get(k).cloned())
    }
    fn set(&mut self, k: Vec<u8>, v: Vec<u8>) {
      self.0.borrow_mut().insert(k, v);
    }
    fn clear(&mut self, k: &[u8]) {
      self.0.borrow_mut().remove(k);
    }
    fn add(&mut self, k: Vec<u8>, d: i64) {
      let mut map = self.0.borrow_mut();
      let v = map.get(&k).map(|v| decode_i64(v)).unwrap_or_default();
      map.insert(k, v.wrapping_add(d).to_le_bytes().to_vec());
    }
    async fn release_or_promote(
      &mut self,
      ks: Keyspace<'_>,
      owner: &str,
      _: i64,
    ) -> Result<(), Self::Error> {
      self.add(ks.team_active(owner), -1);
      self.add(ks.team_active_index(owner), -1);
      Ok(())
    }
  }
  #[tokio::test]
  async fn renewal_is_idempotent_and_survives_stale_scans() -> Result<(), Error<Infallible>> {
    let mut tx = Tx::default();
    let s = Slots {
      keys: Keyspace("scrape"),
      buckets: NonZeroU32::MIN,
    };
    assert!(
      s.acquire(&mut tx, "team", "browser", 0, 10, Some(1))
        .await?
    );
    assert!(!s.acquire(&mut tx, "team", "other", 1, 10, Some(1)).await?);
    assert_eq!(tx.0.borrow().range(s.scan(0, 11)).count(), 1);
    assert!(
      s.acquire(&mut tx, "team", "browser", 5, 10, Some(1))
        .await?
    );
    assert!(!s.expire(&mut tx, "browser", 10, 11).await?);
    assert!(!s.expire(&mut tx, "browser", 15, 15).await?);
    assert!(s.expire(&mut tx, "browser", 15, 16).await?);
    assert!(!s.release(&mut tx, "team", "browser", 16).await?);
    assert!(s.acquire(&mut tx, "team", "other", 17, 10, Some(1)).await?);
    assert!(s.release(&mut tx, "team", "other", 18).await?);
    assert_eq!(tx.0.borrow().len(), 2);
    assert!(tx.0.borrow().values().all(|v| decode_i64(v) == 0));
    assert!(
      s.acquire(&mut tx, "a", "b", i64::MAX, 1, None)
        .await
        .is_err()
    );
    Ok(())
  }
}
