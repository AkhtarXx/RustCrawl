#![deny(unsafe_code)]

use firecrawl_nuq_fdb::{
  Client, Gate, GroupOptions, KeyGate, NewJob, NewStandaloneJob, Outcome, QueueConfig,
  is_fdb_configured,
};
use std::{
  error::Error,
  io::Read,
  num::NonZeroU32,
  time::{Duration, SystemTime, UNIX_EPOCH},
};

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

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueInput {
  queue: String,
  ready_shards: u32,
  buckets: u32,
  #[serde(default)]
  team_pending_shards: Option<u32>,
  #[serde(default)]
  has_groups: bool,
  #[serde(default)]
  finished_queue: Option<String>,
  #[serde(default)]
  stores_results_externally: bool,
  #[serde(default)]
  lease_ms: Option<i64>,
}

impl QueueInput {
  fn config(&self) -> Result<QueueConfig, Box<dyn Error>> {
    let ready_shards = NonZeroU32::new(self.ready_shards).ok_or("readyShards must be nonzero")?;
    let buckets = NonZeroU32::new(self.buckets).ok_or("buckets must be nonzero")?;
    let team_pending_shards = match self.team_pending_shards {
      Some(value) => NonZeroU32::new(value).ok_or("teamPendingShards must be nonzero")?,
      None => ready_shards,
    };
    let finished_queue = self
      .finished_queue
      .as_deref()
      .filter(|value| !value.is_empty() && *value != "-")
      .map(str::to_owned);
    Ok(QueueConfig {
      name: self.queue.clone(),
      ready_shards,
      buckets,
      team_pending_shards,
      has_groups: self.has_groups,
      finished_queue,
      stores_results_externally: self.stores_results_externally,
      lease_ms: self
        .lease_ms
        .unwrap_or(firecrawl_nuq_fdb::queue::DEFAULT_LEASE_MS),
    })
  }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct GateInput {
  team_limit: Option<i64>,
  queue_cap: i64,
  key: Option<KeyGateInput>,
}

#[derive(serde::Deserialize)]
struct KeyGateInput {
  id: String,
  limit: i64,
}

impl GateInput {
  fn gate(&self) -> Gate {
    Gate {
      team_limit: self.team_limit,
      queue_cap: self.queue_cap,
      key: self.key.as_ref().map(|key| KeyGate {
        id: key.id.clone(),
        limit: key.limit,
      }),
    }
  }
}

#[derive(serde::Deserialize)]
struct AddJobsInput {
  queue: QueueInput,
  gate: GateInput,
  jobs: Vec<NewJob>,
}

#[derive(serde::Deserialize)]
struct ClaimJobInput {
  queue: QueueInput,
  lock: String,
  shard: Option<i64>,
}

#[derive(serde::Deserialize)]
struct FinishJobInput {
  queue: QueueInput,
  token: String,
  value: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct QueueOnlyInput {
  queue: QueueInput,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SlotInput {
  queue: QueueInput,
  team: String,
  holder: String,
  #[serde(default)]
  ttl_ms: Option<i64>,
  #[serde(default)]
  limit: Option<i64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SweepOnceInput {
  queues: Vec<QueueInput>,
  #[serde(default)]
  sweep_external_slots: bool,
  sweeper_id: String,
}

fn unix_ms() -> Result<i64, Box<dyn Error>> {
  let time = SystemTime::now().duration_since(UNIX_EPOCH)?;
  Ok(i64::try_from(time.as_millis())?)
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
        serde_json::json!({
          "readVersion": client.read_version().await?,
          "configured": is_fdb_configured(cluster.as_deref(), std::env::var("NUQ_BACKEND").ok().as_deref()),
        })
      );
    }
    [command, timeout_ms] if command == "health-check" => {
      let timeout = timeout_ms.parse::<u64>()?;
      let ok = client.health_check(Duration::from_millis(timeout)).await;
      println!("{}", serde_json::json!({ "ok": ok }));
    }
    [command, queue, id] if command == "inspect-job" => {
      println!(
        "{}",
        serde_json::to_string(&client.read_job(queue, id).await?)?
      );
    }
    [command, queue, id] if command == "get-job" => {
      let config = QueueConfig::new(queue, NonZeroU32::MIN, NonZeroU32::MIN);
      println!(
        "{}",
        serde_json::to_string(&client.get_job(&config, id).await?)?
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
    [command, queue, owner] if command == "list-groups" => {
      let groups = client.list_groups(queue, owner).await?;
      println!("{}", serde_json::to_string(&groups)?);
    }
    [command] if command == "add-jobs" => {
      let input: AddJobsInput = read_json()?;
      let config = input.queue.config()?;
      let jobs = client
        .add_jobs(&config, &input.jobs, &input.gate.gate())
        .await?;
      println!("{}", serde_json::to_string(&jobs)?);
    }
    [command] if command == "enqueue-unique" => {
      let input: AddJobsInput = read_json()?;
      let config = input.queue.config()?;
      let job = input.jobs.into_iter().next().ok_or("missing job")?;
      let inserted = client
        .enqueue_job_if_absent(&config, job, &input.gate.gate())
        .await?;
      println!("{}", serde_json::json!({ "inserted": inserted }));
    }
    [command] if command == "claim-job" => {
      let input: ClaimJobInput = read_json()?;
      let config = input.queue.config()?;
      let job = match input.shard {
        Some(shard) => client.claim_from_shard(&config, shard, &input.lock).await?,
        None => client.claim_job(&config, &input.lock).await?,
      };
      println!("{}", serde_json::to_string(&job)?);
    }
    [command, id, status] if command == "finish-job" => {
      let input: FinishJobInput = read_json()?;
      let config = input.queue.config()?;
      let finished = match status.as_str() {
        "completed" => {
          client
            .finish_job(&config, id, &input.token, input.value.as_ref())
            .await?
        }
        "failed" => {
          let reason = input
            .value
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .ok_or("missing failure reason")?;
          client.fail_job(&config, id, &input.token, reason).await?
        }
        _ => return Err("expected completed or failed".into()),
      };
      println!("{}", serde_json::json!({ "finished": finished }));
    }
    [command, id] if command == "remove-job" => {
      let input: QueueOnlyInput = read_json()?;
      let config = input.queue.config()?;
      let removed = client.remove_job(&config, id).await?;
      println!("{}", serde_json::json!({ "removed": removed }));
    }
    [command, queue, group] if command == "group-stats" => {
      let stats = client.group_numeric_stats(queue, group).await?;
      println!("{}", serde_json::to_string(&stats)?);
    }
    [command, queue, group, owner] if command == "group-any-job" => {
      let config = QueueConfig::new(queue, NonZeroU32::MIN, NonZeroU32::MIN);
      let job = client.group_any_job(&config, group, Some(owner)).await?;
      println!("{}", serde_json::to_string(&job)?);
    }
    [command, queue, group, status] if command == "group-jobs" => {
      let config = QueueConfig::new(queue, NonZeroU32::MIN, NonZeroU32::MIN);
      let jobs = client.group_jobs(&config, group, status, None, 0).await?;
      println!("{}", serde_json::to_string(&jobs)?);
    }
    [command, queue, group, status, limit, offset] if command == "group-jobs" => {
      let config = QueueConfig::new(queue, NonZeroU32::MIN, NonZeroU32::MIN);
      let jobs = client
        .group_jobs(
          &config,
          group,
          status,
          Some(limit.parse()?),
          offset.parse()?,
        )
        .await?;
      println!("{}", serde_json::to_string(&jobs)?);
    }
    [command, queue, owner] if command == "team-active" => {
      let active = client.team_active_count(queue, owner).await?;
      println!("{}", serde_json::json!({ "active": active }));
    }
    [command, queue] if command == "team-active-counts" => {
      let counts = client.team_active_counts(queue).await?;
      println!("{}", serde_json::to_string(&counts)?);
    }
    [command, queue, owner] if command == "team-pending" => {
      let pending = client.team_pending_count(queue, owner).await?;
      println!("{}", serde_json::json!({ "pending": pending }));
    }
    [command, queue] if command == "worker-load" => {
      let load = client.worker_load_count(queue).await?;
      println!("{}", serde_json::json!({ "load": load }));
    }
    [command, queue] if command == "metrics" => {
      let metrics = client.get_metrics(queue).await?;
      println!("{}", serde_json::json!({ "metrics": metrics }));
    }
    [command] if command == "slot-acquire" => {
      let input: SlotInput = read_json()?;
      let config = input.queue.config()?;
      let acquired = client
        .slot_acquire(
          &config,
          &input.team,
          &input.holder,
          input.ttl_ms.unwrap_or(90_000),
          input.limit,
        )
        .await?;
      println!("{}", serde_json::json!({ "acquired": acquired }));
    }
    [command] if command == "slot-release" => {
      let input: SlotInput = read_json()?;
      let config = input.queue.config()?;
      let released = client
        .slot_release(&config, &input.team, &input.holder)
        .await?;
      println!("{}", serde_json::json!({ "released": released }));
    }
    [command] if command == "sweep-queue" => {
      let input: QueueOnlyInput = read_json()?;
      let config = input.queue.config()?;
      let now = unix_ms()?;
      let stats = client.sweep_queue(&config, now).await?;
      println!("{}", serde_json::to_string(&stats)?);
    }
    [command, now] if command == "sweep-queue" => {
      let input: QueueOnlyInput = read_json()?;
      let config = input.queue.config()?;
      let stats = client.sweep_queue(&config, now.parse()?).await?;
      println!("{}", serde_json::to_string(&stats)?);
    }
    [command] if command == "sweep-slots" => {
      let input: QueueOnlyInput = read_json()?;
      let config = input.queue.config()?;
      let now = unix_ms()?;
      let released = client.sweep_slots(&config, now).await?;
      println!("{}", serde_json::json!({ "released": released }));
    }
    [command] if command == "sweep-once" => {
      let input: SweepOnceInput = read_json()?;
      let configs: Vec<QueueConfig> = input
        .queues
        .iter()
        .map(QueueInput::config)
        .collect::<Result<_, _>>()?;
      let now = unix_ms()?;
      let stats = client
        .sweep_once(&configs, input.sweep_external_slots, &input.sweeper_id, now)
        .await?;
      println!("{}", serde_json::to_string(&stats)?);
    }
    [command, queue, sweeper_id] if command == "try-sweep-lock" => {
      let now = unix_ms()?;
      let acquired = client
        .try_acquire_sweeper_lock(queue, sweeper_id, now)
        .await?;
      println!("{}", serde_json::json!({ "acquired": acquired }));
    }
    _ => {
      return Err(
        concat!(
          "usage: firecrawl-nuq-fdb health | health-check TIMEOUT_MS | ",
          "inspect-job QUEUE ID | get-job QUEUE ID | ",
          "enqueue-unique (queue, gate and one job JSON on stdin) | ",
          "renew-lease QUEUE ID TIME_BUCKETS TTL_MS (token on stdin) | ",
          "requeue-expired-standalone QUEUE ID TIME_BUCKETS EXPIRY_MS READY_SHARDS | ",
          "claim-standalone QUEUE SHARD READY_SHARDS TIME_BUCKETS TTL_MS (fresh token on stdin) | ",
          "enqueue-standalone QUEUE ID READY_SHARDS (job JSON on stdin) | ",
          "finish-standalone QUEUE ID TIME_BUCKETS STATUS (token and value JSON on stdin) | ",
          "create-group QUEUE ID (owner and optional limits JSON on stdin) | ",
          "inspect-group QUEUE ID | cancel-group QUEUE ID | list-groups QUEUE OWNER | ",
          "add-jobs (queue, gate and jobs JSON on stdin) | claim-job (JSON on stdin) | ",
          "finish-job ID STATUS (JSON on stdin) | remove-job ID (JSON on stdin) | ",
          "group-stats QUEUE GROUP | group-any-job QUEUE GROUP OWNER | ",
          "group-jobs QUEUE GROUP STATUS [LIMIT OFFSET] | team-active QUEUE OWNER | ",
          "team-active-counts QUEUE | team-pending QUEUE OWNER | worker-load QUEUE | metrics QUEUE | ",
          "slot-acquire (JSON on stdin) | slot-release (JSON on stdin) | ",
          "sweep-queue [NOW_MS] (JSON on stdin) | sweep-slots (JSON on stdin) | ",
          "sweep-once (JSON on stdin) | try-sweep-lock QUEUE SWEEPER_ID",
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
