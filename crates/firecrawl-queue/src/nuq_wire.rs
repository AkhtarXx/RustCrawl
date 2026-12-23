//! Read and construct Firecrawl NuQ keys without opening a database.
//! See services/worker/nuq-fdb/keyspace.ts in Firecrawl 9d4422d.
//! The default server continues to use Redis and never writes these keys.
use foundationdb_tuple::{Element, pack, unpack};
use serde::{Deserialize, Serialize};
use std::{num::NonZeroU32, ops::Range};

pub const GATED: u8 = 1;
pub const CRAWL_GATED: u8 = 2;
pub const LISTENABLE: u8 = 4;
pub const ZDR: u8 = 8;
pub const COUNTABLE: u8 = 16;
pub const GROUP_ACCOUNTED: u8 = 32;
pub const KEY_GATED: u8 = 64;

pub fn decode_i64(data: &[u8]) -> i64 {
  data
    .first_chunk::<8>()
    .copied()
    .map(i64::from_le_bytes)
    .unwrap_or_default()
}
pub fn encode_i64(value: i64) -> [u8; 8] {
  value.to_le_bytes()
}

fn hash_units(units: impl Iterator<Item = u16>) -> u32 {
  units.fold(0x811c9dc5, |h, c| {
    (h ^ u32::from(c)).wrapping_mul(0x01000193)
  })
}
pub fn time_bucket(id: &str, buckets: NonZeroU32) -> u32 {
  hash_units(id.encode_utf16()) % buckets
}
pub fn team_pending_shard(id: &str, shards: NonZeroU32) -> u32 {
  hash_units(id.encode_utf16().chain("/tq".encode_utf16())) % shards
}
pub fn normalize_owner_id(id: &str) -> String {
  use uuid::{Uuid, Variant};
  const NS: Uuid = Uuid::from_u128(0x0f38e00ed7ee4b778a7aa787a3537ca2);
  if id.len() == 36
    && let Ok(parsed) = Uuid::parse_str(id)
    && (parsed.is_nil()
      || parsed.is_max()
      || (parsed.get_variant() == Variant::RFC4122 && (1..=8).contains(&parsed.get_version_num())))
  {
    id.to_owned()
  } else {
    Uuid::new_v5(&NS, id.as_bytes()).to_string()
  }
}

// A packed prefix includes "nuq", so there is always a non-ff byte.
fn prefix_range(begin: Vec<u8>) -> Range<Vec<u8>> {
  let mut end = begin.clone();
  while let Some(byte) = end.last_mut() {
    if *byte != 255 {
      *byte = byte.saturating_add(1);
      break;
    }
    end.pop();
  }
  begin..end
}

#[derive(Debug, Clone, Copy)]
pub struct Keyspace<'a>(pub &'a str);
impl Keyspace<'_> {
  pub fn unpack_id(&self, key: &[u8], offset: usize) -> Option<String> {
    let parts: Vec<Element<'_>> = unpack(key).ok()?;
    match parts.as_slice() {
      [Element::String(prefix), Element::String(queue), tail @ ..]
        if prefix == "nuq" && queue == self.0 =>
      {
        match tail.iter().rev().nth(offset)? {
          Element::String(s) => Some(s.to_string()),
          Element::Int(n) => Some(n.to_string()),
          _ => None,
        }
      }
      _ => None,
    }
  }
  pub fn job_meta(&self, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "j", id, "m"))
  }
  pub fn job_status(&self, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "j", id, "s"))
  }
  pub fn job_data(&self, id: &str, chunk: i64) -> Vec<u8> {
    pack(&("nuq", self.0, "j", id, "d", chunk))
  }
  pub fn job_data_range(&self, id: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "j", id, "d")))
  }
  pub fn job_returnvalue(&self, id: &str, chunk: i64) -> Vec<u8> {
    pack(&("nuq", self.0, "j", id, "r", chunk))
  }
  pub fn job_returnvalue_range(&self, id: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "j", id, "r")))
  }
  pub fn job_failed_reason(&self, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "j", id, "f"))
  }
  pub fn job_range(&self, id: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "j", id)))
  }
  pub fn team_limit(&self, tid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "t", tid, "limit"))
  }
  pub fn team_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "t")))
  }
  pub fn team_active(&self, tid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "t", tid, "active"))
  }
  pub fn team_active_index(&self, tid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "ta", tid))
  }
  pub fn team_active_index_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "ta")))
  }
  pub fn team_pending_count(&self, tid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "t", tid, "pend"))
  }
  pub fn team_shard_count(&self, tid: &str, shard: i64) -> Vec<u8> {
    pack(&("nuq", self.0, "t", tid, "qn", shard))
  }
  pub fn team_shard_count_range(&self, tid: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "t", tid, "qn")))
  }
  pub fn team_pending_key(
    &self,
    tid: &str,
    shard: i64,
    priority: i64,
    created_at_ms: i64,
    id: &str,
  ) -> Vec<u8> {
    pack(&(
      "nuq",
      self.0,
      "t",
      tid,
      "q",
      shard,
      priority,
      created_at_ms,
      id,
    ))
  }
  pub fn team_pending_shard_range(&self, tid: &str, shard: i64) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "t", tid, "q", shard)))
  }
  pub fn key_limit(&self, kid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "k", kid, "limit"))
  }
  pub fn key_active(&self, kid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "k", kid, "active"))
  }
  pub fn key_pending_count(&self, kid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "k", kid, "qn"))
  }
  pub fn key_pending_key(&self, kid: &str, priority: i64, created_at_ms: i64, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "k", kid, "q", priority, created_at_ms, id))
  }
  pub fn key_pending_range(&self, kid: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "k", kid, "q")))
  }
  pub fn group_meta(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "meta"))
  }
  pub fn group_remaining(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "rem"))
  }
  pub fn group_crawl_active(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "cact"))
  }
  pub fn group_status_count(&self, gid: &str, status: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "n", status))
  }
  pub fn group_status_count_range(&self, gid: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "g", gid, "n")))
  }
  pub fn group_pending_count(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "qn"))
  }
  pub fn group_pending_key(
    &self,
    gid: &str,
    priority: i64,
    created_at_ms: i64,
    id: &str,
  ) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "q", priority, created_at_ms, id))
  }
  pub fn group_pending_range(&self, gid: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "g", gid, "q")))
  }
  pub fn group_job(&self, gid: &str, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "jobs", id))
  }
  pub fn group_job_range(&self, gid: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "g", gid, "jobs")))
  }
  pub fn group_done_prefix(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "done"))
  }
  pub fn group_done_range(&self, gid: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "g", gid, "done")))
  }
  pub fn group_finished_job(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "g", gid, "fjob"))
  }
  pub fn group_range(&self, gid: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "g", gid)))
  }
  pub fn ongoing_group(&self, owner_id: &str, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "go", owner_id, gid))
  }
  pub fn ongoing_group_range(&self, owner_id: &str) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "go", owner_id)))
  }
  pub fn ready_prefix(&self, shard: i64, priority: i64) -> Vec<u8> {
    pack(&("nuq", self.0, "r", shard, "q", priority))
  }
  pub fn ready_shard_range(&self, shard: i64) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "r", shard, "q")))
  }
  pub fn ready_priority_range(&self, shard: i64, priority: i64) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "r", shard, "q", priority)))
  }
  pub fn ready_shard_count(&self, shard: i64) -> Vec<u8> {
    pack(&("nuq", self.0, "rn", shard))
  }
  pub fn ready_shard_count_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "rn")))
  }
  pub fn lease(&self, bucket: i64, exp_ms: i64, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "lease", bucket, exp_ms, id))
  }
  pub fn lease_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "lease")))
  }
  pub fn lease_scan_range(&self, bucket: i64, until_ms: i64) -> Range<Vec<u8>> {
    pack(&("nuq", self.0, "lease", bucket))..pack(&("nuq", self.0, "lease", bucket, until_ms))
  }
  pub fn backlog_timeout(&self, bucket: i64, at_ms: i64, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "bto", bucket, at_ms, id))
  }
  pub fn backlog_timeout_scan_range(&self, bucket: i64, until_ms: i64) -> Range<Vec<u8>> {
    pack(&("nuq", self.0, "bto", bucket))..pack(&("nuq", self.0, "bto", bucket, until_ms))
  }
  pub fn delayed(&self, bucket: i64, not_before_ms: i64, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "delay", bucket, not_before_ms, id))
  }
  pub fn delayed_scan_range(&self, bucket: i64, until_ms: i64) -> Range<Vec<u8>> {
    pack(&("nuq", self.0, "delay", bucket))..pack(&("nuq", self.0, "delay", bucket, until_ms))
  }
  pub fn job_expiry(&self, bucket: i64, at_ms: i64, id: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "jexp", bucket, at_ms, id))
  }
  pub fn job_expiry_scan_range(&self, bucket: i64, until_ms: i64) -> Range<Vec<u8>> {
    pack(&("nuq", self.0, "jexp", bucket))..pack(&("nuq", self.0, "jexp", bucket, until_ms))
  }
  pub fn group_expiry(&self, at_ms: i64, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "gexp", at_ms, gid))
  }
  pub fn group_expiry_scan_range(&self, until_ms: i64) -> Range<Vec<u8>> {
    pack(&("nuq", self.0, "gexp"))..pack(&("nuq", self.0, "gexp", until_ms))
  }
  pub fn task_group_finish(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "task", "gfin", gid))
  }
  pub fn task_group_finish_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "task", "gfin")))
  }
  pub fn task_group_cancel(&self, gid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "task", "gcancel", gid))
  }
  pub fn task_group_cancel_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "task", "gcancel")))
  }
  pub fn task_team_raise(&self, tid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "task", "traise", tid))
  }
  pub fn task_team_raise_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "task", "traise")))
  }
  pub fn task_key_raise(&self, kid: &str) -> Vec<u8> {
    pack(&("nuq", self.0, "task", "kraise", kid))
  }
  pub fn task_key_raise_range(&self) -> Range<Vec<u8>> {
    prefix_range(pack(&("nuq", self.0, "task", "kraise")))
  }
  pub fn sweeper_lock(&self) -> Vec<u8> {
    pack(&("nuq", self.0, "sweep", "lock"))
  }
}

/// Compact stored record fields use the same JSON names as the TypeScript reader.
/// Scheduling timestamps and priorities are integer values in this implementation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
  Pending,
  Queued,
  Active,
  Completed,
  Failed,
  Cancelled,
}

impl Status {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Pending => "pending",
      Self::Queued => "queued",
      Self::Active => "active",
      Self::Completed => "completed",
      Self::Failed => "failed",
      Self::Cancelled => "cancelled",
    }
  }
  /// External compatibility status: pending maps to backlog and cancelled
  /// jobs read as gone (None), matching the TypeScript queue adapter.
  pub fn external(self) -> Option<&'static str> {
    match self {
      Self::Pending => Some("backlog"),
      Self::Cancelled => None,
      other => Some(other.as_str()),
    }
  }
}

/// Value stored under `groupJob(gid, id)` for member listing and accounting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupJobIndexValue {
  /// 1 if countable (single_urls), 0 otherwise.
  pub m: i64,
  /// Job status string.
  pub s: String,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "k")]
pub enum Location {
  #[serde(rename = "tq")]
  Team { s: i64, p: i64, c: i64 },
  #[serde(rename = "kq")]
  Key { p: i64, c: i64 },
  #[serde(rename = "gq")]
  Group { p: i64, c: i64 },
  #[serde(rename = "dl")]
  Delay { at: i64 },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobMeta {
  pub c: i64,
  pub p: i64,
  pub o: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub g: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub k: Option<String>,
  pub f: u8,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub to: Option<i64>,
  pub dc: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
  pub s: Status,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub l: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub e: Option<i64>,
  pub st: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub fa: Option<i64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub loc: Option<Location>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
  pub i: String,
  pub o: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub g: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub k: Option<String>,
  pub p: i64,
  pub f: u8,
  pub c: i64,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub to: Option<i64>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GroupStatus {
  Active,
  Completed,
  Cancelled,
}

impl GroupStatus {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Active => "active",
      Self::Completed => "completed",
      Self::Cancelled => "cancelled",
    }
  }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupMeta {
  pub o: String,
  pub c: i64,
  pub t: i64,
  pub s: GroupStatus,
  #[serde(
    default,
    deserialize_with = "finite",
    skip_serializing_if = "Option::is_none"
  )]
  pub m: Option<f64>,
  #[serde(
    default,
    deserialize_with = "finite",
    skip_serializing_if = "Option::is_none"
  )]
  pub d: Option<f64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub x: Option<i64>,
}
fn finite<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<f64>, D::Error> {
  use serde_json::Value;
  let n = match Value::deserialize(de)? {
    Value::Null => return Ok(None),
    Value::Number(v) => v.as_f64(),
    Value::String(v) if v.trim().is_empty() => return Ok(None),
    Value::String(v) => v.trim().parse::<f64>().ok(),
    _ => None,
  };
  n.filter(|v| v.is_finite())
    .map(Some)
    .ok_or_else(|| serde::de::Error::custom("expected a finite number"))
}

impl Entry {
  /// Resolve the exact index location. Missing gate IDs must not create an
  /// empty-owner prefix when inspecting malformed records.
  pub fn pending_key(
    &self,
    ks: Keyspace<'_>,
    loc: Location,
    buckets: NonZeroU32,
  ) -> Option<Vec<u8>> {
    Some(match loc {
      Location::Team { s, p, c } => ks.team_pending_key(&self.o, s, p, c, &self.i),
      Location::Key { p, c } => ks.key_pending_key(self.k.as_deref()?, p, c, &self.i),
      Location::Group { p, c } => ks.group_pending_key(self.g.as_deref()?, p, c, &self.i),
      Location::Delay { at } => ks.delayed(i64::from(time_bucket(&self.i, buckets)), at, &self.i),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::{from_value, json, to_value};
  #[test]
  fn decodes_records_and_resolves_index_keys() -> Result<(), Box<dyn std::error::Error>> {
    let ks = Keyspace("scrape");
    let status: JobStatus =
      from_value(json!({"s":"pending","st":0,"l":null,"loc":{"k":"kq","p":10,"c":11}}))?;
    let mut entry: Entry = from_value(json!({"i":"id","o":"team","k":"key","p":10,"f":64,"c":11}))?;
    let loc = status.loc.ok_or("location")?;
    assert_eq!(
      entry.pending_key(ks, loc, NonZeroU32::MIN),
      Some(ks.key_pending_key("key", 10, 11, "id"))
    );
    entry.k = None;
    assert!(entry.pending_key(ks, loc, NonZeroU32::MIN).is_none());
    assert!(from_value::<JobStatus>(json!({"s":"final","st":0})).is_err());
    let mut group = json!({"o":"o","s":"active","c":2,"t":10,"d":" 0.25 ","m":" "});
    let parsed = from_value::<GroupMeta>(group.clone())?;
    assert_eq!(parsed.d, Some(0.25));
    assert!(to_value(parsed)?.get("m").is_none());
    group["d"] = json!("Infinity");
    assert!(from_value::<GroupMeta>(group).is_err());
    Ok(())
  }
  #[test]
  fn decodes_full_status_and_group_job_records() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(Status::Pending.external(), Some("backlog"));
    assert_eq!(Status::Cancelled.external(), None);
    assert_eq!(Status::Active.external(), Some("active"));
    assert_eq!(Status::Failed.as_str(), "failed");
    assert_eq!(GroupStatus::Completed.as_str(), "completed");
    let status: JobStatus = from_value(json!({
      "s": "active", "l": "lock", "e": 123, "st": 2, "fa": null, "loc": null
    }))?;
    assert_eq!(status.l.as_deref(), Some("lock"));
    assert_eq!(status.fa, None);
    let gj: GroupJobIndexValue = from_value(json!({"m": 1, "s": "completed"}))?;
    assert_eq!(gj.m, 1);
    assert_eq!(gj.s, "completed");
    let entry: Entry =
      from_value(json!({"i": "id", "o": "o", "p": 0, "f": 0, "c": 1, "to": null}))?;
    assert_eq!(entry.to, None);
    let ks = Keyspace("scrape");
    assert_eq!(
      entry.pending_key(ks, Location::Delay { at: 55 }, NonZeroU32::MIN),
      Some(ks.delayed(0, 55, "id"))
    );
    Ok(())
  }
  #[test]
  fn handles_unicode_owner_ids_and_lease_boundaries() -> Result<(), Box<dyn std::error::Error>> {
    let n = NonZeroU32::new(37).ok_or("buckets")?;
    let id = "x\u{1f4a1}";
    assert_eq!(time_bucket(id, n), 31);
    assert_eq!(team_pending_shard(id, n), 33);
    assert_eq!(
      normalize_owner_id("team"),
      "295e8c00-a3fd-5b58-86d7-c7fafc611b47"
    );
    let uuid = "295E8C00-A3FD-5B58-86D7-C7FAFC611B47";
    assert_eq!(normalize_owner_id(uuid), uuid);
    let ks = Keyspace("scrape");
    let key = ks.lease(31, 9876, id);
    assert_eq!(ks.unpack_id(&key, 0).as_deref(), Some(id));
    assert!(Keyspace("other").unpack_id(&key, 0).is_none());
    assert!(ks.lease_scan_range(31, 9877).contains(&key));
    assert!(!ks.lease_scan_range(31, 9876).contains(&key));
    assert_eq!(decode_i64(&encode_i64(-1024)), -1024);
    assert_eq!(decode_i64(&[1, 2]), 0);
    Ok(())
  }
}
