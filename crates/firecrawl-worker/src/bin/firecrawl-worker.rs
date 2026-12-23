//! The `firecrawl-worker` binary — port of the worker entry points in
//! `apps/api/src/services/queue-worker.ts` and
//! `apps/api/src/services/worker/nuq-worker-runner.ts`: parse env config,
//! init telemetry, run the worker, exit non-zero on failure. Graceful
//! shutdown on Ctrl-C/SIGTERM is handled inside [`firecrawl_worker::run_worker`].
//!
//! Telemetry init is the port of `apps/api/src/otel.ts` being "imported for
//! its side effects by every entry point, before anything that starts spans":
//! with `OTEL_EXPORTER_OTLP_ENDPOINT` configured, `init_telemetry` installs
//! the full subscriber (fmt + tracing-opentelemetry + ZDR layers) and owns
//! the OTLP providers; without one it is a no-op and this binary falls back
//! to the plain fmt subscriber (the original leaves winston logging to the
//! logger module in that case).

use firecrawl_types::Config;
use firecrawl_worker::run_worker;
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
    port = config.worker_port,
    num_workers_per_queue = config.num_workers_per_queue,
    "Starting firecrawl-worker"
  );
  let result = run_worker(config).await;
  // Flush buffered spans/log records before exit; the bounded 5s shutdown
  // cannot hang on a stuck collector. Drop afterwards is a no-op.
  telemetry.shutdown().await;
  if let Err(err) = result {
    tracing::error!(?err, "Worker exited with an error");
    std::process::exit(1);
  }
  tracing::info!("Worker shut down cleanly");
}

/// `tracing_subscriber` with `EnvFilter`: `RUST_LOG` wins, then
/// `LOGGING_LEVEL`, then `info` — the original's winston default. Only used
/// when no OTLP endpoint is configured; `init_telemetry` owns the subscriber
/// otherwise.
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
