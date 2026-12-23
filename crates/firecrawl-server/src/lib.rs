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
  /// The selected upload driver was not registered or its configuration is
  /// invalid.
  #[error("{0}")]
  UploadStorage(String),
  /// The service's declared environment failed validation.
  #[error("environment validation failed: {0}")]
  Environment(String),
  /// The default service could not be composed.
  #[error("service setup failed: {0}")]
  Service(String),
  /// The selected process role was missing, disabled or failed.
  #[error("process role failed: {0}")]
  Role(String),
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
///
/// The API runs as the service role `"api"`. When a service was installed
/// before startup (for example by an embedding binary or a test), its role
/// registry is used; otherwise the default service is built and installed by
/// the service lifecycle.
pub async fn serve(config: Config) -> Result<(), ServerError> {
  if let Some(error) = parse::upload_storage_error(&config) {
    return Err(ServerError::UploadStorage(error));
  }
  let service = match service::installed_service() {
    Some(installed) => installed,
    None => service::default_service().map_err(|error| ServerError::Service(error.to_string()))?,
  };
  serve_with_service(config, service).await
}

/// Serves the API using an explicit service, selecting the `"api"` role from
/// its registry and running the service lifecycle (`process.start` hooks,
/// cooperative shutdown signal and `process.stop` hooks).
pub async fn serve_with_service(
  config: Config,
  service: Arc<service::Service>,
) -> Result<(), ServerError> {
  serve_with_service_and_options(config, service, service::RunOptions::new()).await
}

/// Like [`serve_with_service`], with caller-supplied [`service::RunOptions`]
/// (an external cancellation signal and/or process configuration).
pub async fn serve_with_service_and_options(
  config: Config,
  service: Arc<service::Service>,
  options: service::RunOptions,
) -> Result<(), ServerError> {
  if let Some(error) = parse::upload_storage_error(&config) {
    return Err(ServerError::UploadStorage(error));
  }
  run_role_in_service(service, "api", "serve", options.with_config(config)).await
}

/// Runs a named process role of the default service (or of a service already
/// installed in this process) until the role exits or the process receives
/// Ctrl-C/SIGTERM. Used by the `firecrawl-worker` and `firecrawl-reconciler`
/// binaries.
pub async fn run_process_role(role: &str, config: Config) -> Result<(), ServerError> {
  let service = match service::installed_service() {
    Some(installed) => installed,
    None => service::default_service().map_err(|error| ServerError::Service(error.to_string()))?,
  };
  run_process_role_with_service(service, role, config).await
}

/// Runs a named process role of an explicit service through the registry and
/// lifecycle, wiring Ctrl-C/SIGTERM to the role's cancellation signal and
/// running `process.stop` hooks when the role exits.
pub async fn run_process_role_with_service(
  service: Arc<service::Service>,
  role: &str,
  config: Config,
) -> Result<(), ServerError> {
  let entry = std::env::current_exe()
    .ok()
    .and_then(|path| path.to_str().map(str::to_string))
    .unwrap_or_else(|| "firecrawl-server".to_string());
  run_role_in_service(
    service,
    role,
    &entry,
    service::RunOptions::new().with_config(config),
  )
  .await
}

async fn run_role_in_service(
  service: Arc<service::Service>,
  role: &str,
  entry: &str,
  options: service::RunOptions,
) -> Result<(), ServerError> {
  let signal = options.signal.clone().unwrap_or_default();
  let options = if options.signal.is_some() {
    options
  } else {
    options.with_signal(signal.clone())
  };
  let os_signal = signal.clone();
  let signal_task = tokio::spawn(async move {
    let cancel = os_signal.clone();
    tokio::select! {
      _ = shutdown_signal() => cancel.cancel(),
      _ = os_signal.cancelled() => {}
    }
  });
  let result = match service::installed_service() {
    Some(installed) if Arc::ptr_eq(&installed, &service) => {
      let result = service::run_installed_role(role, entry, options).await;
      let should_stop = !matches!(
        &result,
        Err(service::ServiceError::UnknownRole { .. })
          | Err(service::ServiceError::Env(_))
          | Err(service::ServiceError::NoServiceInstalled)
      );
      if should_stop {
        if let Err(error) = service::shutdown_service(Some(role), Some(&signal)).await {
          tracing::error!(%error, role, "process.stop hook failed during shutdown");
        }
      }
      result
    }
    Some(_) => Err(service::ServiceError::AlreadyInstalled),
    None => service::run_and_shutdown(service, role, entry, options).await,
  };
  signal_task.abort();
  result.map_err(service_error_to_server)
}

fn service_error_to_server(error: service::ServiceError) -> ServerError {
  match &error {
    service::ServiceError::Env(env_error) => ServerError::Environment(env_error.to_string()),
    service::ServiceError::UnknownRole { .. } | service::ServiceError::Workers(_) => {
      ServerError::Role(error.to_string())
    }
    _ => ServerError::Service(error.to_string()),
  }
}

/// Serves the API as the core `"api"` role: connects the queue/store, builds
/// the router with the installed service and serves until the role's
/// cancellation signal (or Ctrl-C/SIGTERM when called without one).
pub(crate) async fn serve_api(
  config: Config,
  service: Arc<service::Service>,
  signal: Option<service::CancelSignal>,
) -> Result<(), ServerError> {
  let queue = connect_queue(&config).await?;
  let store = CrawlStore::connect(&config)
    .await
    .map_err(|error| ServerError::Store(error.to_string()))?;

  let country_db = country::load_country_db(&config).map_err(ServerError::CountryDb)?;
  // Same contract as `service::run`: extensions/modules that declare env
  // schemas get validation before the standalone server accepts traffic.
  validate_service_env()?;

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
  let shutdown = async move {
    match signal {
      Some(signal) => signal.cancelled().await,
      None => shutdown_signal().await,
    }
  };
  let served = axum::serve(listener, app)
    .with_graceful_shutdown(shutdown)
    .await;
  let _ = finish_api_shutdown().await;
  served.map_err(|error| ServerError::Serve(error.to_string()))
}

/// Runs the service environment registry check used by [`serve`].
fn validate_service_env() -> Result<(), ServerError> {
  service::env::assert_env().map_err(|error| ServerError::Environment(error.to_string()))
}

/// Runs the service's `process.stop` hooks and stops the shared browser after
/// the HTTP server has drained.
async fn finish_api_shutdown() -> Result<(), service::HookError> {
  let stop = service::run_process_stop(Some("api")).await;
  if let Err(error) = &stop {
    tracing::error!(%error, "process.stop hook failed during API shutdown");
  }
  firecrawl_scrape::shutdown_browser().await;
  stop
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
    match super::serve(config).await {
      Err(super::ServerError::UploadStorage(message)) => {
        assert!(message.contains("missing-driver"), "{message}");
      }
      other => panic!("expected upload storage error, got {other:?}"),
    }
  }

  #[test]
  fn server_validates_declared_service_environment() {
    assert!(super::validate_service_env().is_ok());
  }

  #[tokio::test]
  async fn api_shutdown_runs_process_stop_hooks() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let stopped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stopped);
    let built = service::create_service(
      service::ServiceConfig::new().extension(service::Extension::new("security-misc-test").hooks(
        service::HookHandlers::new().on_await(service::HookPoint::ProcessStop, move |_payload| {
          let flag = Arc::clone(&flag);
          async move {
            flag.store(true, Ordering::SeqCst);
            Ok(())
          }
        }),
      )),
      service::CoreParts::new(service::Extension::new("core")),
    );
    let Ok(built) = built else {
      panic!("service construction failed");
    };
    service::replace_service(Some(Arc::new(built)));
    let result = super::finish_api_shutdown().await;
    service::replace_service(None);
    assert!(result.is_ok(), "stop hooks failed: {result:?}");
    assert!(
      stopped.load(Ordering::SeqCst),
      "process.stop hook did not run"
    );
  }

  #[test]
  fn upload_storage_error_renders_specific_configuration_problem() {
    let error = ServerError::UploadStorage(
      "PARSE_UPLOAD_S3_ENDPOINT must use https for non-loopback hosts".to_string(),
    );
    assert!(error.to_string().contains("PARSE_UPLOAD_S3_ENDPOINT"));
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
