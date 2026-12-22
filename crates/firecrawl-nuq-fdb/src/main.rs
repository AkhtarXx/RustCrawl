#![deny(unsafe_code)]

use firecrawl_nuq_fdb::Client;
use std::{error::Error, time::Duration};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
  let args: Vec<_> = std::env::args().skip(1).collect();
  let cluster = std::env::var("FDB_CLUSTER_FILE").ok();
  let builder = foundationdb::api::FdbApiBuilder::default()
    .set_runtime_version(720)
    .build()?;
  // SAFETY: the executable starts the network exactly once and drops the guard
  // at normal return. It outlives all databases and transactions in run().
  #[allow(unsafe_code)]
  let _network = unsafe { builder.boot()? };
  let client = Client::open(cluster.as_deref(), Duration::from_secs(2))?;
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
    _ => return Err("usage: firecrawl-nuq-fdb health | inspect-job QUEUE ID".into()),
  }
  Ok(())
}
