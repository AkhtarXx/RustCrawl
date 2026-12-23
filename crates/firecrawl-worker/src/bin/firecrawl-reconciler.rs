//! The `firecrawl-reconciler` binary — port of the standalone
//! `nuq-reconciler-worker` role (`startRole("nuq-reconciler-worker")`):
//! parse env config, init telemetry, run the reconciliation loop and its
//! HTTP `/health`, `/ready` and `/metrics` endpoints until Ctrl-C/SIGTERM.

use firecrawl_types::Config;
use firecrawl_worker::reconciler::run_reconciler;
use tracing_subscriber::EnvFilter;

fn main() {
  let runtime = match tokio::runtime::Builder::new_multi_thread()
    .enable_all()
    .thread_stack_size(16 * 1024 * 1024)
    .build()
  {
    Ok(runtime) => runtime,
    Err(error) => {
      eprintln!("failed to start async runtime: {error}");
      std::process::exit(1);
    }
  };
  runtime.block_on(async_main());
}

async fn async_main() {
  let config = Config::from_env();
  let telemetry = firecrawl_telemetry::init_telemetry(&config);
  if !telemetry.otel_enabled() {
    init_tracing(&config);
  }
  tracing::info!(
    port = firecrawl_worker::reconciler::reconciler_port_from_env(),
    "Starting firecrawl-reconciler"
  );
  let result = run_reconciler(config).await;
  telemetry.shutdown().await;
  if let Err(err) = result {
    tracing::error!(?err, "NuQ reconciler exited with an error");
    std::process::exit(1);
  }
  tracing::info!("NuQ reconciler shut down cleanly");
}

fn init_tracing(config: &Config) {
  let default_level = config
    .logging_level
    .clone()
    .unwrap_or_else(|| "info".to_string());
  let filter = EnvFilter::try_from_default_env()
    .or_else(|_| EnvFilter::try_new(&default_level))
    .unwrap_or_else(|_| EnvFilter::new("info"));
  tracing_subscriber::fmt().with_env_filter(filter).init();
}
