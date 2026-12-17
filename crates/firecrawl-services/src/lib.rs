//! What the two standalone services share: logging, the port, and serving
//! until the process is told to stop.

use axum::Router;
use tracing_subscriber::EnvFilter;

/// `RUST_LOG` wins, then `LOGGING_LEVEL`, then `info`.
pub fn init_tracing() {
  let level = std::env::var("LOGGING_LEVEL")
    .ok()
    .filter(|level| !level.trim().is_empty())
    .unwrap_or_else(|| "info".to_string());
  // chromiumoxide warns about every DevTools message newer than itself.
  let filter = EnvFilter::try_from_default_env()
    .or_else(|_| EnvFilter::try_new(format!("{level},chromiumoxide=error")))
    .unwrap_or_else(|_| EnvFilter::new("info"));
  tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// A number from the environment; unset and malformed values mean `default`.
pub fn env_number<T: std::str::FromStr>(key: &str, default: T) -> T {
  std::env::var(key)
    .ok()
    .and_then(|value| value.trim().parse().ok())
    .unwrap_or(default)
}

/// Serves on every interface, like the services these replace. They have no
/// authentication, so the port belongs on a private network.
pub async fn serve(router: Router, port: u16) -> std::io::Result<()> {
  let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
  tracing::info!(port, "Server is running");
  axum::serve(listener, router)
    .with_graceful_shutdown(shutdown_signal())
    .await
}

async fn shutdown_signal() {
  let interrupt = async {
    let _ = tokio::signal::ctrl_c().await;
  };
  #[cfg(unix)]
  let terminate = async {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
      Ok(mut signal) => {
        signal.recv().await;
      }
      Err(_) => std::future::pending().await,
    }
  };
  #[cfg(not(unix))]
  let terminate = std::future::pending::<()>();
  tokio::select! {
    () = interrupt => {}
    () = terminate => {}
  }
}
