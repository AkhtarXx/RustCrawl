//! The Firecrawl HTTP API server, ported from `apps/api/src/index.ts`,
//! `apps/api/src/routes/` and `apps/api/src/controllers/`.
//!
//! The binary target `firecrawl-api` loads [`firecrawl_types::Config`] from
//! the environment and calls [`serve`]; tests and the worker crate can embed
//! the same server via [`build_router`].

pub mod controllers;
mod country;
pub mod middleware;
pub mod parse;
pub mod prompt_options;
pub mod request_context;
pub mod responses;
pub mod routes;
mod search;
pub mod service;
pub mod state;
pub mod ws;

use std::sync::Arc;

use tokio::net::{TcpListener, TcpSocket};

use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_types::Config;

pub use routes::{build_router, build_router_with_service};
pub use state::AppState;

/// Everything that can stop the server from serving.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
  /// The BullMQ queue service could not connect to Redis.
  #[error("queue connection failed: {0}")]
  Queue(String),
  /// The Redis crawl store could not connect.
  #[error("crawl store connection failed: {0}")]
  Store(String),
  /// `RESTRICTED_COUNTRIES` is set but cannot be enforced.
  #[error("{0}")]
  CountryDb(String),
  /// The selected upload driver was not registered before serving.
  #[error("PARSE_UPLOAD_STORAGE_DRIVER selects an unregistered upload storage driver")]
  UploadStorage,
  /// The default service could not be composed.
  #[error("service setup failed: {0}")]
  Service(String),
  /// The configured address could not be bound.
  #[error("failed to bind on {host}:{port}: {source}")]
  Bind {
    host: String,
    port: u16,
    source: std::io::Error,
  },
  /// The listener failed while serving.
  #[error("server error: {0}")]
  Serve(String),
}

/// Builds the full application state and serves the API on
/// `config.host`/`config.port` until the process is asked to stop, as pinned
/// in `CONVENTIONS.md`: `pub async fn serve(config: Config) ->
/// Result<(), ServerError>`.
pub async fn serve(config: Config) -> Result<(), ServerError> {
  if !parse::upload_storage_configured(&config) {
    return Err(ServerError::UploadStorage);
  }
  let queue = connect_queue(&config).await?;
  let store = CrawlStore::connect(&config)
    .await
    .map_err(|error| ServerError::Store(error.to_string()))?;

  let country_db = country::load_country_db(&config).map_err(ServerError::CountryDb)?;

  let service =
    service::default_service().map_err(|error| ServerError::Service(error.to_string()))?;
  if service::installed_service().is_none() {
    let _ = service::install_service(Arc::clone(&service));
  }

  let app = build_router_with_service(
    AppState {
      config: config.clone(),
      country_db,
      queue,
      store,
      service: Some(Arc::clone(&service)),
    },
    &service,
  );

  let listener = bind_listener(&config.host, config.port, config.api_listen_backlog)
    .await
    .map_err(|source| ServerError::Bind {
      host: config.host.clone(),
      port: config.port,
      source,
    })?;

  // The original's startup log lines, coarsely.
  tracing::info!(
    "Worker {} listening on port {}",
    std::process::id(),
    config.port
  );

  let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
  let served = axum::serve(listener, app)
    .with_graceful_shutdown(shutdown_signal())
    .await;
  firecrawl_scrape::shutdown_browser().await;
  served.map_err(|error| ServerError::Serve(error.to_string()))
}

/// Selects the queue backend from `NUQ_BACKEND` / `FDB_CLUSTER_FILE`:
/// Redis BullMQ by default, or the FoundationDB NuQ queue through the
/// worker's native adapter when FDB is configured.
async fn connect_queue(config: &Config) -> Result<QueueService, ServerError> {
  connect_queue_for(firecrawl_queue::queue::QueueBackendKind::from_env(), config).await
}

async fn connect_queue_for(
  kind: firecrawl_queue::queue::QueueBackendKind,
  config: &Config,
) -> Result<QueueService, ServerError> {
  match kind {
    firecrawl_queue::queue::QueueBackendKind::Redis => QueueService::connect(config)
      .await
      .map_err(|error| ServerError::Queue(error.to_string())),
    firecrawl_queue::queue::QueueBackendKind::Fdb => {
      let runtime = firecrawl_worker::FdbRuntimeConfig::from_env();
      let client = firecrawl_worker::fdb_runtime::open_native_backend(config, &runtime)
        .await
        .map_err(|error| ServerError::Queue(error.to_string()))?;
      Ok(QueueService::connect_fdb(client, runtime.queue))
    }
  }
}

pub(crate) async fn bind_listener(
  host: &str,
  port: u16,
  backlog: u32,
) -> std::io::Result<TcpListener> {
  let mut last_error = std::io::Error::new(
    std::io::ErrorKind::AddrNotAvailable,
    "host resolved to no addresses",
  );
  for address in tokio::net::lookup_host((host, port)).await? {
    let bind = || {
      let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
      } else {
        TcpSocket::new_v6()?
      };
      #[cfg(unix)]
      socket.set_reuseaddr(true)?;
      socket.bind(address)?;
      socket.listen(backlog)
    };
    match bind() {
      Ok(listener) => return Ok(listener),
      Err(error) => last_error = error,
    }
  }
  Err(last_error)
}

/// Resolves on Ctrl-C or, on Unix, SIGTERM, like the original's shutdown
/// handler. Ported from `apps/local/src/serve.rs`.
pub(crate) async fn shutdown_signal() {
  #[cfg(unix)]
  {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
      Ok(mut term) => {
        tokio::select! {
          _ = tokio::signal::ctrl_c() => {}
          _ = term.recv() => {}
        }
      }
      Err(_) => {
        let _ = tokio::signal::ctrl_c().await;
      }
    }
  }
  #[cfg(not(unix))]
  {
    let _ = tokio::signal::ctrl_c().await;
  }
}

#[cfg(test)]
mod tests {
  #[tokio::test]
  async fn server_rejects_unregistered_upload_storage_at_startup() {
    let mut config = firecrawl_types::Config::from_env();
    config.parse_upload_storage_driver = Some("missing-driver".to_owned());
    assert!(matches!(
      super::serve(config).await,
      Err(super::ServerError::UploadStorage)
    ));
  }
  use super::*;

  #[test]
  fn server_error_renders_bind_details() {
    let error = ServerError::Bind {
      host: "localhost".to_string(),
      port: 3002,
      source: std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy"),
    };
    let rendered = error.to_string();
    assert!(rendered.contains("localhost:3002"));
    assert!(rendered.contains("busy"));
  }

  #[cfg(not(all(feature = "fdb-native", target_os = "linux")))]
  #[tokio::test]
  async fn selecting_fdb_backend_without_native_build_reports_queue_error() {
    let config = firecrawl_types::Config::from_env();
    let result =
      super::connect_queue_for(firecrawl_queue::queue::QueueBackendKind::Fdb, &config).await;
    match result {
      Err(super::ServerError::Queue(message)) => {
        assert!(
          message.contains("FoundationDB"),
          "unexpected message: {message}"
        );
      }
      other => panic!("expected queue error, got {other:?}"),
    }
  }
}
