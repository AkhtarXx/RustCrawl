#![deny(unsafe_code)]

use firecrawl_nuq_fdb::{Client, GroupOptions, NewStandaloneJob, Outcome};
use std::{error::Error, io::Read, time::Duration};

#[derive(serde::Deserialize)]
struct FinishInput {
  token: String,
  value: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnqueueInput {
  owner: Option<String>,
  priority: i64,
  #[serde(default)]
  zero_data_retention: bool,
  payload: serde_json::Value,
}

#[derive(serde::Deserialize)]
struct GroupInput {
  owner: String,
  #[serde(flatten)]
  options: GroupOptions,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
  let args: Vec<_> = std::env::args().skip(1).collect();
  let cluster = std::env::var("FDB_CLUSTER_FILE").ok();
  let deadline_ms = match std::env::var("NUQ_FDB_DIAGNOSTIC_TIMEOUT_MS") {
    Ok(value) => value.parse::<std::num::NonZeroU32>()?.get(),
    Err(std::env::VarError::NotPresent) => 2_000,
    Err(error) => return Err(error.into()),
  };
  let builder = foundationdb::api::FdbApiBuilder::default()
    .set_runtime_version(720)
    .build()?;
  // SAFETY: the executable starts the network exactly once and drops the guard
  // at normal return. It outlives all databases and transactions in run().
  #[allow(unsafe_code)]
  let _network = unsafe { builder.boot()? };
  let client = Client::open(
    cluster.as_deref(),
    Duration::from_millis(u64::from(deadline_ms)),
  )?;
  match args.as_slice() {
    [command] if command == "health" => {
      println!(
        "{}",
        serde_json::json!({"readVersion":client.read_version().await?})
      );
    }
    [command, queue, id] if command == "inspect-job" => {
      println!(
        "{}",
        serde_json::to_string(&client.read_job(queue, id).await?)?
      );
    }
    [command, queue, id, buckets, ttl] if command == "renew-lease" => {
      // The owning lease token is read from stdin, keeping it out of argv.
      let token = read_token()?;
      let renewed = client
        .renew_lease(
          queue,
          id,
          &token,
          buckets.parse()?,
          Duration::from_millis(ttl.parse()?),
        )
        .await?;
      println!("{}", serde_json::json!({"renewed": renewed}));
    }
    [command, queue, id, buckets, expiry, shards] if command == "requeue-expired-standalone" => {
      let requeued = client
        .requeue_expired_standalone(
          queue,
          id,
          buckets.parse()?,
          expiry.parse()?,
          shards.parse()?,
        )
        .await?;
      println!("{}", serde_json::json!({"requeued":requeued}));
    }
    [command, queue, shard, shards, buckets, ttl] if command == "claim-standalone" => {
      let token = read_token()?;
      let job = client
        .claim_standalone::<serde_json::Value>(
          queue,
          shard.parse()?,
          shards.parse()?,
          buckets.parse()?,
          &token,
          Duration::from_millis(ttl.parse()?),
        )
        .await?;
      let summary = job.map(|job| {
        serde_json::json!({
          "id": job.id, "leaseExpiresAtMs": job.lease_expires_at_ms,
        })
      });
      println!("{}", serde_json::to_string(&summary)?);
    }
    [command, queue, id, shards] if command == "enqueue-standalone" => {
      let input: EnqueueInput = read_json()?;
      let inserted = client
        .enqueue_standalone(
          queue,
          shards.parse()?,
          NewStandaloneJob {
            id,
            owner: input.owner.as_deref(),
            priority: input.priority,
            zero_data_retention: input.zero_data_retention,
            payload: &input.payload,
          },
        )
        .await?;
      println!("{}", serde_json::json!({"inserted":inserted}));
    }
    [command, queue, id, buckets, status] if command == "finish-standalone" => {
      let input: FinishInput = read_json()?;
      let outcome = match status.as_str() {
        "completed" => Outcome::Completed(input.value.as_ref()),
        "failed" => Outcome::Failed(
          input
            .value
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .ok_or("missing failure reason")?,
        ),
        _ => return Err("expected completed or failed".into()),
      };
      let finished = client
        .finish_standalone(queue, id, buckets.parse()?, &input.token, outcome)
        .await?;
      println!("{}", serde_json::json!({"finished":finished}));
    }
    [command, queue, id] if command == "create-group" => {
      let input: GroupInput = read_json()?;
      let group = client
        .create_group(queue, id, &input.owner, input.options)
        .await?;
      println!("{}", serde_json::to_string(&group)?);
    }
    [command, queue, id] if command == "inspect-group" => {
      let group = client.read_group(queue, id).await?;
      println!("{}", serde_json::to_string(&group)?);
    }
    [command, queue, id] if command == "cancel-group" => {
      let cancelled = client.cancel_group(queue, id).await?;
      println!("{}", serde_json::json!({"cancelled":cancelled}));
    }
    _ => {
      return Err(
        concat!(
          "usage: firecrawl-nuq-fdb health | inspect-job QUEUE ID | ",
          "renew-lease QUEUE ID TIME_BUCKETS TTL_MS (token on stdin) | ",
          "requeue-expired-standalone QUEUE ID TIME_BUCKETS EXPIRY_MS READY_SHARDS | ",
          "claim-standalone QUEUE SHARD READY_SHARDS TIME_BUCKETS TTL_MS (fresh token on stdin) | ",
          "enqueue-standalone QUEUE ID READY_SHARDS (job JSON on stdin) | ",
          "finish-standalone QUEUE ID TIME_BUCKETS STATUS (token and value JSON on stdin) | ",
          "create-group QUEUE ID (owner and optional limits JSON on stdin) | ",
          "inspect-group QUEUE ID | cancel-group QUEUE ID",
        )
        .into(),
      );
    }
  }
  Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>() -> Result<T, Box<dyn Error>> {
  const MAX_INPUT: usize = 9 * 1024 * 1024;
  let mut input = Vec::new();
  std::io::stdin()
    .take(MAX_INPUT as u64 + 1)
    .read_to_end(&mut input)?;
  if input.len() > MAX_INPUT {
    return Err("JSON input exceeds 9 MiB".into());
  }
  Ok(serde_json::from_slice(&input)?)
}

fn read_token() -> std::io::Result<String> {
  let mut token = String::new();
  std::io::stdin().take(1027).read_to_string(&mut token)?;
  token.truncate(token.trim_end_matches(['\r', '\n']).len());
  Ok(token)
}
