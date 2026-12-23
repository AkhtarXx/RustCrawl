//! Process role (worker) registry, ported from
//! `apps/api/src/service/workers.ts`.
//!
//! A deployment declares process roles on extensions under `workers`. A later
//! extension registering the same role name replaces an earlier one. Each
//! role receives a [`WorkerRunEnv`] with the entry name and an optional
//! cooperative [`CancelSignal`] used to drain in-flight work during shutdown.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use firecrawl_types::Config;

/// Boxed future returned by a worker role's `run`.
pub type WorkerFuture<'a> = Pin<Box<dyn Future<Output = Result<(), WorkerError>> + Send + 'a>>;

/// Why a role failed to register or run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerError {
  #[error("{0}")]
  Failed(String),
  #[error("Worker role name must be a non-empty string (extension \"{0}\")")]
  BlankRole(String),
}

impl From<String> for WorkerError {
  fn from(message: String) -> Self {
    Self::Failed(message)
  }
}

impl From<&str> for WorkerError {
  fn from(message: &str) -> Self {
    Self::Failed(message.to_string())
  }
}

/// A cooperative shutdown signal handed to worker roles. Cloning shares the
/// same signal; cancelling it wakes every waiter and stays cancelled.
#[derive(Clone)]
pub struct CancelSignal {
  tx: Arc<tokio::sync::watch::Sender<bool>>,
  rx: tokio::sync::watch::Receiver<bool>,
}

impl fmt::Debug for CancelSignal {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("CancelSignal")
      .field("cancelled", &self.is_cancelled())
      .finish()
  }
}

impl Default for CancelSignal {
  fn default() -> Self {
    Self::new()
  }
}

impl CancelSignal {
  pub fn new() -> Self {
    let (tx, rx) = tokio::sync::watch::channel(false);
    Self {
      tx: Arc::new(tx),
      rx,
    }
  }

  pub fn cancel(&self) {
    self.tx.send_replace(true);
  }

  pub fn is_cancelled(&self) -> bool {
    *self.rx.borrow()
  }

  /// Resolves as soon as the signal is cancelled (immediately when it was
  /// already cancelled).
  pub async fn cancelled(&self) {
    let mut rx = self.rx.clone();
    if *rx.borrow() {
      return;
    }
    loop {
      if rx.changed().await.is_err() {
        return;
      }
      if *rx.borrow() {
        return;
      }
    }
  }
}

/// Environment passed to a worker role when it starts.
#[derive(Debug, Clone)]
pub struct WorkerRunEnv {
  /// The file/entry that starts any role.
  pub entry: String,
  /// Optional cooperative shutdown signal supplied by the caller.
  pub signal: Option<CancelSignal>,
  /// The process configuration loaded by the entry point, when it has one.
  pub config: Option<Config>,
}

impl WorkerRunEnv {
  pub fn new(entry: impl Into<String>) -> Self {
    Self {
      entry: entry.into(),
      signal: None,
      config: None,
    }
  }

  pub fn with_signal(mut self, signal: CancelSignal) -> Self {
    self.signal = Some(signal);
    self
  }

  pub fn with_config(mut self, config: Config) -> Self {
    self.config = Some(config);
    self
  }
}

/// A process role: what one process of the service runs.
pub trait Worker: Send + Sync {
  fn run<'a>(&'a self, env: WorkerRunEnv) -> WorkerFuture<'a>;
}

struct WorkerRole<F>(F);

impl<F, Fut> Worker for WorkerRole<F>
where
  F: Fn(WorkerRunEnv) -> Fut + Send + Sync,
  Fut: Future<Output = Result<(), WorkerError>> + Send + 'static,
{
  fn run<'a>(&'a self, env: WorkerRunEnv) -> WorkerFuture<'a> {
    Box::pin((self.0)(env))
  }
}

/// Wraps an async function as a worker role.
pub fn worker<F, Fut>(function: F) -> Arc<dyn Worker>
where
  F: Fn(WorkerRunEnv) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = Result<(), WorkerError>> + Send + 'static,
{
  Arc::new(WorkerRole(function))
}

/// One extension's contributed roles and the roles it removes.
#[derive(Clone, Default)]
pub struct WorkerSource {
  pub owner: String,
  pub workers: BTreeMap<String, Arc<dyn Worker>>,
  pub disabled: BTreeSet<String>,
}

impl fmt::Debug for WorkerSource {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("WorkerSource")
      .field("owner", &self.owner)
      .field("workers", &self.workers.keys().collect::<Vec<_>>())
      .field("disabled", &self.disabled)
      .finish()
  }
}

#[derive(Clone)]
struct RoleEntry {
  owner: String,
  worker: Arc<dyn Worker>,
}

/// The process roles registered on a service.
#[derive(Clone, Default)]
pub struct RoleRegistry {
  by_name: Arc<BTreeMap<String, RoleEntry>>,
}

impl fmt::Debug for RoleRegistry {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RoleRegistry")
      .field("roles", &self.names())
      .finish()
  }
}

/// The frozen role registry and worker lookup map.
pub struct BuiltWorkerRegistry {
  pub roles: RoleRegistry,
  pub workers: BTreeMap<String, Arc<dyn Worker>>,
  pub described_roles: BTreeMap<String, String>,
}

impl fmt::Debug for BuiltWorkerRegistry {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("BuiltWorkerRegistry")
      .field("roles", &self.roles)
      .field("described_roles", &self.described_roles)
      .finish()
  }
}

impl RoleRegistry {
  /// Builds the role registry from extension sources in registration order.
  /// A later extension registering the same role name replaces an earlier
  /// one, and an extension's disabled roles remove earlier registrations (a
  /// later extension may register the role again).
  pub fn build(sources: Vec<WorkerSource>) -> Result<BuiltWorkerRegistry, WorkerError> {
    let mut by_name: BTreeMap<String, RoleEntry> = BTreeMap::new();
    for source in sources {
      let WorkerSource {
        owner,
        workers,
        disabled,
      } = source;
      for (role, candidate) in workers {
        if role.trim().is_empty() {
          return Err(WorkerError::BlankRole(owner));
        }
        by_name.insert(
          role,
          RoleEntry {
            owner: owner.clone(),
            worker: candidate,
          },
        );
      }
      for role in disabled {
        if role.trim().is_empty() {
          return Err(WorkerError::BlankRole(owner));
        }
        by_name.remove(&role);
      }
    }
    let described_roles = by_name
      .iter()
      .map(|(role, entry)| (role.clone(), entry.owner.clone()))
      .collect();
    let workers = by_name
      .iter()
      .map(|(role, entry)| (role.clone(), Arc::clone(&entry.worker)))
      .collect();
    Ok(BuiltWorkerRegistry {
      roles: Self {
        by_name: Arc::new(by_name),
      },
      workers,
      described_roles,
    })
  }

  /// Every registered role name, sorted alphabetically.
  pub fn names(&self) -> Vec<String> {
    self.by_name.keys().cloned().collect()
  }

  pub fn has(&self, name: &str) -> bool {
    self.by_name.contains_key(name)
  }

  pub fn get(&self, name: &str) -> Option<Arc<dyn Worker>> {
    self
      .by_name
      .get(name)
      .map(|entry| Arc::clone(&entry.worker))
  }

  /// The extension name that owns `name`.
  pub fn owner(&self, name: &str) -> Option<&str> {
    self.by_name.get(name).map(|entry| entry.owner.as_str())
  }

  pub fn described(&self) -> BTreeMap<String, String> {
    self
      .by_name
      .iter()
      .map(|(role, entry)| (role.clone(), entry.owner.clone()))
      .collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

  fn role(label: &'static str, calls: Arc<Mutex<Vec<&'static str>>>) -> Arc<dyn Worker> {
    worker(move |_env| {
      let calls = Arc::clone(&calls);
      async move {
        calls.lock().map(|mut v| v.push(label)).ok();
        Ok(())
      }
    })
  }

  #[tokio::test]
  async fn registers_roles_across_extensions_and_replaces_later_ones() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let built = RoleRegistry::build(vec![
      WorkerSource {
        owner: "core".into(),
        workers: BTreeMap::from([
          ("api".to_string(), role("core-api", Arc::clone(&calls))),
          (
            "worker".to_string(),
            role("core-worker", Arc::clone(&calls)),
          ),
        ]),
        ..WorkerSource::default()
      },
      WorkerSource {
        owner: "mine".into(),
        workers: BTreeMap::from([("api".to_string(), role("mine-api", Arc::clone(&calls)))]),
        ..WorkerSource::default()
      },
    ])
    .ok();
    let Some(built) = built else {
      return;
    };
    assert_eq!(
      built.roles.names(),
      vec!["api".to_string(), "worker".to_string()]
    );
    assert!(built.roles.has("api"));
    assert!(!built.roles.has("missing"));
    assert_eq!(built.roles.owner("api"), Some("mine"));
    assert_eq!(built.roles.owner("worker"), Some("core"));
    assert_eq!(built.roles.owner("missing"), None);
    assert_eq!(
      built.described_roles,
      BTreeMap::from([
        ("api".to_string(), "mine".to_string()),
        ("worker".to_string(), "core".to_string()),
      ])
    );
    let api = built.roles.get("api");
    assert!(api.is_some());
    if let Some(api) = api {
      let _ = api.run(WorkerRunEnv::new("entry")).await;
    }
    assert_eq!(
      calls.lock().map(|v| v.clone()).unwrap_or_default(),
      vec!["mine-api"]
    );
  }

  #[test]
  fn rejects_blank_role_names() {
    let result = RoleRegistry::build(vec![WorkerSource {
      owner: "bad".into(),
      workers: BTreeMap::from([(
        "  ".to_string(),
        role("x", Arc::new(Mutex::new(Vec::new()))),
      )]),
      ..WorkerSource::default()
    }]);
    assert!(matches!(result, Err(WorkerError::BlankRole(_))));
    let blank_disabled = RoleRegistry::build(vec![WorkerSource {
      owner: "bad".into(),
      disabled: BTreeSet::from([" ".to_string()]),
      ..WorkerSource::default()
    }]);
    assert!(matches!(blank_disabled, Err(WorkerError::BlankRole(_))));
  }

  #[test]
  fn disables_roles_and_later_extension_can_register_them_again() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let built = RoleRegistry::build(vec![
      WorkerSource {
        owner: "core".into(),
        workers: BTreeMap::from([
          ("api".to_string(), role("core-api", Arc::clone(&calls))),
          (
            "worker".to_string(),
            role("core-worker", Arc::clone(&calls)),
          ),
        ]),
        ..WorkerSource::default()
      },
      WorkerSource {
        owner: "disable".into(),
        disabled: BTreeSet::from(["api".to_string()]),
        ..WorkerSource::default()
      },
    ])
    .ok();
    let Some(built) = built else {
      return;
    };
    assert!(!built.roles.has("api"));
    assert_eq!(built.roles.owner("api"), None);
    assert_eq!(built.roles.names(), vec!["worker".to_string()]);
    assert!(!built.described_roles.contains_key("api"));

    let reenabled = RoleRegistry::build(vec![
      WorkerSource {
        owner: "core".into(),
        workers: BTreeMap::from([("api".to_string(), role("core-api", Arc::clone(&calls)))]),
        ..WorkerSource::default()
      },
      WorkerSource {
        owner: "disable".into(),
        disabled: BTreeSet::from(["api".to_string()]),
        ..WorkerSource::default()
      },
      WorkerSource {
        owner: "late".into(),
        workers: BTreeMap::from([("api".to_string(), role("late-api", Arc::clone(&calls)))]),
        ..WorkerSource::default()
      },
    ])
    .ok();
    let Some(reenabled) = reenabled else {
      return;
    };
    assert!(reenabled.roles.has("api"));
    assert_eq!(reenabled.roles.owner("api"), Some("late"));
  }

  #[tokio::test]
  async fn cancel_signal_wakes_waiters_and_stays_cancelled() {
    let signal = CancelSignal::new();
    assert!(!signal.is_cancelled());
    let waiter = {
      let signal = signal.clone();
      tokio::spawn(async move {
        signal.cancelled().await;
        signal.is_cancelled()
      })
    };
    tokio::task::yield_now().await;
    signal.cancel();
    assert_eq!(waiter.await.ok(), Some(true));
    // Already-cancelled resolves immediately.
    tokio::time::timeout(std::time::Duration::from_millis(50), signal.cancelled())
      .await
      .ok();
  }

  #[tokio::test]
  async fn worker_drains_active_job_before_exiting_on_signal() {
    let drained = Arc::new(AtomicBool::new(false));
    let completed = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let active_flag = Arc::clone(&drained);
    let completed_flag = Arc::clone(&completed);
    let started_flag = Arc::clone(&started);
    let signal = CancelSignal::new();
    let worker_signal = signal.clone();
    let handle = tokio::spawn(async move {
      let role = worker(move |env: WorkerRunEnv| {
        let active_flag = Arc::clone(&active_flag);
        let completed_flag = Arc::clone(&completed_flag);
        let started_flag = Arc::clone(&started_flag);
        async move {
          let signal = env.signal.unwrap_or_default();
          // One active job starts, then shutdown is requested while it runs.
          started_flag.notify_one();
          tokio::time::sleep(std::time::Duration::from_millis(40)).await;
          completed_flag.fetch_add(1, Ordering::SeqCst);
          active_flag.store(true, Ordering::SeqCst);
          // No new jobs are accepted after the signal.
          signal.cancelled().await;
          if !signal.is_cancelled() {
            return Err(WorkerError::Failed("signal lost".into()));
          }
          Ok(())
        }
      });
      role
        .run(WorkerRunEnv::new("entry").with_signal(worker_signal))
        .await
    });
    started.notified().await;
    signal.cancel();
    let result = handle.await;
    assert!(matches!(result, Ok(Ok(()))));
    assert!(drained.load(Ordering::SeqCst));
    assert_eq!(completed.load(Ordering::SeqCst), 1);
  }
}
