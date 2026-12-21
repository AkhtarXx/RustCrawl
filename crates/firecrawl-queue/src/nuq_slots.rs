//! External-slot transactions for the optional NuQ wire layer.
//! A database adapter must run each operation inside one read/write transaction.
//! Discard all writes on error, and retry from the beginning on a conflict.
//! This is separate from the Redis semaphore used by the default server.
use crate::nuq_wire::{Keyspace, decode_i64, normalize_owner_id, time_bucket};
use foundationdb_tuple::pack;
use serde::{Deserialize, Serialize};
use std::{num::NonZeroU32, ops::Range};

/// Reads used for admission and renewal must add a read conflict range.
/// The queue adapter handles pending promotion and decrementing both active
/// counters when no job inherits the slot, in the same transaction.
pub trait Transaction {
  type Error;
  fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, Self::Error>;
  fn set(&mut self, key: Vec<u8>, value: Vec<u8>);
  fn clear(&mut self, key: &[u8]);
  fn add(&mut self, key: Vec<u8>, delta: i64);
  fn release_or_promote(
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
  fn current<T: Transaction>(tx: &mut T, key: &[u8]) -> Result<Option<i64>, Error<T::Error>> {
    let value = tx.get(key).map_err(Error::Database)?;
    Ok(
      value
        .as_deref()
        .map(serde_json::from_slice::<Expiry>)
        .transpose()?
        .map(|v| v.e),
    )
  }
  pub fn acquire<T: Transaction>(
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
    let prior = Self::current(tx, &key)?;
    if prior.is_none()
      && let Some(cap) = limit
    {
      let active = tx
        .get(&self.keys.team_active(&owner))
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
  pub fn release<T: Transaction>(
    &self,
    tx: &mut T,
    team: &str,
    id: &str,
    now: i64,
  ) -> Result<bool, Error<T::Error>> {
    let owner = normalize_owner_id(team);
    let key = self.holder(&owner, id);
    let Some(old) = Self::current(tx, &key)? else {
      return Ok(false);
    };
    tx.clear(&key);
    tx.clear(&self.expiry(id, old));
    tx.release_or_promote(self.keys, &owner, now)
      .map_err(Error::Database)?;
    Ok(true)
  }
  /// Re-read an index discovered by an earlier snapshot scan. A renewal
  /// between the scan and this transaction must never release the new slot.
  pub fn expire<T: Transaction>(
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
    let Some(raw) = tx.get(&key).map_err(Error::Database)? else {
      return Ok(false);
    };
    let owner = serde_json::from_slice::<Owner>(&raw)?.t;
    if Self::current(tx, &self.holder(&owner, id))? != Some(expiry) {
      tx.clear(&key);
      return Ok(false);
    }
    self.release(tx, &owner, id, now)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{collections::BTreeMap, convert::Infallible};
  #[derive(Default)]
  struct Tx(BTreeMap<Vec<u8>, Vec<u8>>);
  impl Transaction for Tx {
    type Error = Infallible;
    fn get(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>, Self::Error> {
      Ok(self.0.get(k).cloned())
    }
    fn set(&mut self, k: Vec<u8>, v: Vec<u8>) {
      self.0.insert(k, v);
    }
    fn clear(&mut self, k: &[u8]) {
      self.0.remove(k);
    }
    fn add(&mut self, k: Vec<u8>, d: i64) {
      let v = self.0.get(&k).map(|v| decode_i64(v)).unwrap_or_default();
      self.set(k, v.wrapping_add(d).to_le_bytes().to_vec());
    }
    fn release_or_promote(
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
  #[test]
  fn renewal_is_idempotent_and_survives_stale_scans() -> Result<(), Error<Infallible>> {
    let mut tx = Tx::default();
    let s = Slots {
      keys: Keyspace("scrape"),
      buckets: NonZeroU32::MIN,
    };
    assert!(s.acquire(&mut tx, "team", "browser", 0, 10, Some(1))?);
    assert!(!s.acquire(&mut tx, "team", "other", 1, 10, Some(1))?);
    assert_eq!(tx.0.range(s.scan(0, 11)).count(), 1);
    assert!(s.acquire(&mut tx, "team", "browser", 5, 10, Some(1))?);
    assert!(!s.expire(&mut tx, "browser", 10, 11)?);
    assert!(!s.expire(&mut tx, "browser", 15, 15)?);
    assert!(s.expire(&mut tx, "browser", 15, 16)?);
    assert!(!s.release(&mut tx, "team", "browser", 16)?);
    assert!(s.acquire(&mut tx, "team", "other", 17, 10, Some(1))?);
    assert!(s.release(&mut tx, "team", "other", 18)?);
    assert_eq!(tx.0.len(), 2);
    assert!(tx.0.values().all(|v| decode_i64(v) == 0));
    assert!(s.acquire(&mut tx, "a", "b", i64::MAX, 1, None).is_err());
    Ok(())
  }
}
