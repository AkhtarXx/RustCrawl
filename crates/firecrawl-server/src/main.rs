//! The `firecrawl-api` binary, ported from `apps/api/src/index.ts`: load the
//! environment configuration, install the tracing subscriber from
//! `LOGGING_LEVEL`, print the original's startup log lines, and serve the v2
//! API until shutdown.

use firecrawl_server::{ServerError, serve};
use firecrawl_types::Config;

/// Installs the plain log subscriber, used when no OTLP endpoint is configured
/// (`init_telemetry` owns the subscriber otherwise). `LOGGING_LEVEL` selects the default
/// filter exactly like the original's winston level; `RUST_LOG` overrides it
/// when set.
fn init_tracing(config: &Config) {
  use tracing_subscriber::EnvFilter;
  let default_level = config.logging_level.as_deref().unwrap_or("info");
  let filter = match EnvFilter::try_from_default_env() {
    Ok(filter) => filter,
    Err(_) => match EnvFilter::try_new(default_level) {
      Ok(filter) => filter,
      Err(_) => EnvFilter::new("info"),
    },
  };
  tracing_subscriber::fmt().with_env_filter(filter).init();
}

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

  // The original logs the CPU count at startup.
  let cpus = std::thread::available_parallelism()
    .map(std::num::NonZero::get)
    .unwrap_or(1);
  tracing::info!("Number of CPUs: {cpus} available");

  if config
    .bull_auth_key
    .as_deref()
    .unwrap_or("")
    .trim()
    .is_empty()
  {
    tracing::warn!("BULL_AUTH_KEY is not set; admin routes are disabled.");
  }

  tracing::info!("Worker {} started", std::process::id());

  let served = serve(config).await;
  // Bounded, so a stuck collector cannot hang the exit.
  telemetry.shutdown().await;
  match served {
    Ok(()) => {
      tracing::info!("Server closed.");
    }
    Err(ServerError::Bind { host, port, source }) => {
      tracing::error!(%source, host, port, "Failed to start HTTP server");
      std::process::exit(1);
    }
    Err(error) => {
      tracing::error!(%error, "Failed to start server");
      std::process::exit(1);
    }
  }
}
