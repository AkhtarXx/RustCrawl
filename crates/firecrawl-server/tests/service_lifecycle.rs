//! Integration tests for service lifecycle, hooks and worker roles through
//! the public service API. Tests that touch the process-wide installed
//! service are serialized on `GLOBAL`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use firecrawl_server::service::{
  CoreParts, Extension, HookError, HookHandlers, HookOptions, HookPoint, Logger, RunOptions,
  ServiceConfig, ServiceError, ServiceLogMeta, WorkerError, WorkerRunEnv, create_service,
  installed_service, process_role, replace_service, run, run_process_stop, service,
  shutdown_service, worker,
};
use serde_json::{Value, json};

static GLOBAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn recorder() -> (Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<(String, String)>>>) {
  (
    Arc::new(Mutex::new(Vec::new())),
    Arc::new(Mutex::new(Vec::new())),
  )
}

#[tokio::test]
async fn service_lookup_before_startup_after_registration_and_during_shutdown()
-> Result<(), Box<dyn std::error::Error>> {
  let _guard = GLOBAL.lock().await;
  replace_service(None);

  // Before startup: nothing installed.
  assert!(installed_service().is_none());
  assert_eq!(service().err(), Some(ServiceError::NoServiceInstalled));
  assert_eq!(process_role(), None);

  let order = Arc::new(Mutex::new(Vec::<String>::new()));
  let start_order = Arc::clone(&order);
  let worker_order = Arc::clone(&order);
  let stop_order = Arc::clone(&order);
  let built = create_service(
    ServiceConfig::new().extension(
      Extension::new("lifecycle")
        .hooks(
          HookHandlers::new()
            .on_await(HookPoint::ProcessStart, move |payload| {
              let order = Arc::clone(&start_order);
              async move {
                // The service is already installed while process.start runs.
                let installed = installed_service().is_some();
                let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                order
                  .lock()
                  .map(|mut entries| {
                    entries.push(format!("start:{role}:{installed}"));
                  })
                  .ok();
                Ok(())
              }
            })
            .on_await(HookPoint::ProcessStop, move |payload| {
              let order = Arc::clone(&stop_order);
              async move {
                // During shutdown the service is still installed and the
                // started role is still readable.
                let installed = installed_service().is_some();
                let role = process_role().unwrap_or_default();
                let payload_role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                order
                  .lock()
                  .map(|mut entries| {
                    entries.push(format!("stop:{payload_role}:{role}:{installed}"));
                  })
                  .ok();
                Ok(())
              }
            }),
        )
        .worker(
          "api",
          worker(move |env: WorkerRunEnv| {
            let order = Arc::clone(&worker_order);
            async move {
              let role = process_role().unwrap_or_default();
              let service_ok = service().is_ok();
              let installed = installed_service().is_some();
              order
                .lock()
                .map(|mut entries| {
                  entries.push(format!(
                    "worker:{}:{role}:{service_ok}:{installed}",
                    env.entry
                  ));
                })
                .ok();
              Ok(())
            }
          }),
        ),
    ),
    CoreParts::new(Extension::new("core")),
  )?;
  let built = Arc::new(built);

  // Unknown role installs nothing.
  let unknown = run(
    Arc::clone(&built),
    "missing-role",
    "entry",
    RunOptions::default(),
  )
  .await;
  assert!(matches!(unknown, Err(ServiceError::UnknownRole { .. })));
  assert!(installed_service().is_none());

  // run installs the service, runs process.start hooks, then the role.
  run(Arc::clone(&built), "api", "entry", RunOptions::default()).await?;
  assert_eq!(
    order
      .lock()
      .map(|entries| entries.clone())
      .unwrap_or_default(),
    vec![
      "start:api:true".to_string(),
      "worker:entry:api:true:true".to_string()
    ]
  );
  assert!(installed_service().is_some());
  assert!(service().is_ok());
  assert_eq!(process_role().as_deref(), Some("api"));

  // A second install is refused.
  let second = run(Arc::clone(&built), "api", "entry", RunOptions::default()).await;
  assert_eq!(second.err(), Some(ServiceError::AlreadyInstalled));

  // Shutdown hooks run once; repeated triggers share the completion.
  run_process_stop(None).await?;
  run_process_stop(Some("other")).await?;
  let after_stop = order
    .lock()
    .map(|entries| entries.clone())
    .unwrap_or_default();
  assert_eq!(after_stop.len(), 3);
  assert_eq!(
    after_stop.get(2).map(String::as_str),
    Some("stop:api:api:true")
  );
  // The role is still remembered until the service is replaced.
  assert_eq!(process_role().as_deref(), Some("api"));

  // Replacing clears the installed service and role.
  let previous = replace_service(None);
  assert!(previous.is_some());
  assert!(installed_service().is_none());
  assert_eq!(process_role(), None);
  assert_eq!(service().err(), Some(ServiceError::NoServiceInstalled));
  Ok(())
}

#[tokio::test]
async fn hooks_provide_async_transforms_observers_failures_cancellation_and_ordering()
-> Result<(), Box<dyn std::error::Error>> {
  let logged: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
  let log_sink = Arc::clone(&logged);
  let logger = Logger::new(move |message: &str, meta: ServiceLogMeta| {
    if let Ok(mut entries) = log_sink.lock() {
      entries.push((
        message.to_string(),
        format!(
          "{}|{}",
          meta.hook.unwrap_or_default(),
          meta.error.unwrap_or_default()
        ),
      ));
    }
  });

  let stop_order = Arc::new(Mutex::new(Vec::<String>::new()));
  let slow_order = Arc::clone(&stop_order);
  let a_stop_order = Arc::clone(&stop_order);
  let b_stop_order = Arc::clone(&stop_order);
  let observed = Arc::new(Mutex::new(Vec::<String>::new()));
  let obs_a = Arc::clone(&observed);
  let obs_b = Arc::clone(&observed);
  let scrape_start_later_ran = Arc::new(AtomicUsize::new(0));
  let later_counter = Arc::clone(&scrape_start_later_ran);

  let parts = CoreParts::new(Extension::new("core"))
    .with_logger(logger)
    .with_hook_options(HookOptions {
      process_stop_timeout: Duration::from_millis(30),
    });
  let service = Arc::new(create_service(
    ServiceConfig::new()
      .extension(
        Extension::new("a")
          .hooks(
            HookHandlers::new()
              .on_await(HookPoint::ProcessStop, move |_| {
                let order = Arc::clone(&slow_order);
                async move {
                  tokio::time::sleep(Duration::from_millis(200)).await;
                  order.lock().map(|mut v| v.push("slow".into())).ok();
                  Ok(())
                }
              })
              .on_await(HookPoint::ProcessStop, move |_| {
                let order = Arc::clone(&a_stop_order);
                async move {
                  order.lock().map(|mut v| v.push("a-stop".into())).ok();
                  Err(HookError::Message("a stop failed".into()))
                }
              })
              .transform(HookPoint::RequestResponding, |value, _info| async move {
                let mut next = value.as_str().unwrap_or_default().to_string();
                next.push_str("-a");
                Ok(Some(Value::from(next)))
              })
              .transform(HookPoint::ScrapeStart, |_value, _info| async move {
                Err(HookError::Message("transform failed".into()))
              })
              .observe(HookPoint::MapFinished, move |_| {
                let observed = Arc::clone(&obs_a);
                async move {
                  observed.lock().map(|mut v| v.push("obs-a".into())).ok();
                  Err(HookError::Message("observer failed".into()))
                }
              })
              .observe(HookPoint::MapFinished, move |_| {
                let observed = Arc::clone(&obs_b);
                async move {
                  tokio::task::yield_now().await;
                  observed.lock().map(|mut v| v.push("obs-b".into())).ok();
                  Ok(())
                }
              }),
          )
          .worker("unused", worker(|_| async { Ok(()) })),
      )
      .extension(
        Extension::new("b")
          .hooks(
            HookHandlers::new()
              .on_await(HookPoint::ProcessStop, move |_| {
                let order = Arc::clone(&b_stop_order);
                async move {
                  order.lock().map(|mut v| v.push("b-stop".into())).ok();
                  Ok(())
                }
              })
              .transform(HookPoint::RequestResponding, |_value, _info| async move {
                Ok(None)
              })
              .transform(HookPoint::RequestResponding, |value, _info| async move {
                let mut next = value.as_str().unwrap_or_default().to_string();
                next.push_str("-b");
                Ok(Some(Value::from(next)))
              })
              .transform(HookPoint::ScrapeStart, move |value, _info| {
                let counter = Arc::clone(&later_counter);
                async move {
                  counter.fetch_add(1, Ordering::SeqCst);
                  Ok(Some(value))
                }
              }),
          )
          .worker("unused", worker(|_| async { Ok(()) })),
      ),
    parts,
  )?);

  // Deterministic transform order across extensions; None keeps the current
  // value.
  let transformed = service
    .hooks
    .transform(HookPoint::RequestResponding, json!("start"), json!({}))
    .await?;
  assert_eq!(transformed, json!("start-a-b"));

  // Transform errors propagate and stop later handlers.
  let error = service
    .hooks
    .transform(HookPoint::ScrapeStart, json!(1), json!({}))
    .await
    .err()
    .map(|error| error.to_string())
    .unwrap_or_default();
  assert_eq!(error, "transform failed");
  assert_eq!(scrape_start_later_ran.load(Ordering::SeqCst), 0);

  // Observers run without waiting, isolate failures and report them.
  service
    .hooks
    .observe(HookPoint::MapFinished, json!({"id": "m1"}));
  for _ in 0..100 {
    let done = observed.lock().map(|v| v.len() >= 2).unwrap_or(false)
      && logged.lock().map(|v| !v.is_empty()).unwrap_or(false);
    if done {
      break;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  assert_eq!(
    observed.lock().map(|v| v.clone()).unwrap_or_default(),
    vec!["obs-a".to_string(), "obs-b".to_string()]
  );
  let logged_entries = logged.lock().map(|v| v.clone()).unwrap_or_default();
  assert!(logged_entries.iter().any(|(message, meta)| {
    message == "Hook handler failed"
      && meta.contains("map.finished")
      && meta.contains("observer failed")
  }));

  // process.stop runs in reverse extension order, isolates failures, times
  // out a hanging handler and keeps running the remaining handlers.
  service
    .hooks
    .run(HookPoint::ProcessStop, json!({"role": "api"}))
    .await?;
  assert_eq!(
    stop_order.lock().map(|v| v.clone()).unwrap_or_default(),
    vec!["b-stop".to_string(), "a-stop".to_string()]
  );
  let logged_entries = logged.lock().map(|v| v.clone()).unwrap_or_default();
  assert!(
    logged_entries
      .iter()
      .any(|(_, meta)| { meta.contains("process.stop") && meta.contains("a stop failed") })
  );
  assert!(
    logged_entries
      .iter()
      .any(|(_, meta)| { meta.contains("process.stop") && meta.contains("timed out") })
  );

  // Cancellation: aborting a pending transform stops later handlers and
  // leaves the registry usable.
  let (started_tx, started_rx) = tokio::sync::oneshot::channel();
  let started_tx = Arc::new(Mutex::new(Some(started_tx)));
  let later = Arc::new(AtomicUsize::new(0));
  let later_clone = Arc::clone(&later);
  let cancel_service = Arc::new(create_service(
    ServiceConfig::new().extension(
      Extension::new("cancel").hooks(
        HookHandlers::new()
          .transform(HookPoint::CrawlKickoff, move |_value, _info| {
            let sender = started_tx.lock().ok().and_then(|mut slot| slot.take());
            async move {
              if let Some(sender) = sender {
                let _ = sender.send(());
              }
              std::future::pending::<Result<Option<Value>, HookError>>().await
            }
          })
          .transform(HookPoint::CrawlKickoff, move |value, _info| {
            let later = Arc::clone(&later_clone);
            async move {
              later.fetch_add(1, Ordering::SeqCst);
              Ok(Some(value))
            }
          }),
      ),
    ),
    CoreParts::new(Extension::new("core")),
  )?);
  let task = {
    let hooks = cancel_service.hooks.clone();
    tokio::spawn(async move {
      hooks
        .transform(
          HookPoint::CrawlKickoff,
          json!(["https://a.test"]),
          json!({}),
        )
        .await
    })
  };
  started_rx.await?;
  task.abort();
  let _ = task.await;
  tokio::time::sleep(Duration::from_millis(10)).await;
  assert_eq!(later.load(Ordering::SeqCst), 0);
  // Unrelated transform points with no handlers still work.
  assert_eq!(
    cancel_service
      .hooks
      .transform(HookPoint::SearchPlan, json!({"query": "x"}), json!({}))
      .await?,
    json!({"query": "x"})
  );
  Ok(())
}

#[tokio::test]
async fn workers_run_enabled_and_disabled_roles_and_drain_during_active_job()
-> Result<(), Box<dyn std::error::Error>> {
  let _guard = GLOBAL.lock().await;
  replace_service(None);

  let completed = Arc::new(AtomicUsize::new(0));
  let drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let started = Arc::new(tokio::sync::Notify::new());
  let stop_calls = Arc::new(AtomicUsize::new(0));
  let (order, _) = recorder();

  let completed_flag = Arc::clone(&completed);
  let drained_flag = Arc::clone(&drained);
  let started_flag = Arc::clone(&started);
  let stop_counter = Arc::clone(&stop_calls);
  let stop_order = Arc::clone(&order);

  let service = Arc::new(create_service(
    ServiceConfig::new().extension(
      Extension::new("roles")
        .hooks(
          HookHandlers::new().on_await(HookPoint::ProcessStop, move |_| {
            let stop_counter = Arc::clone(&stop_counter);
            let order = Arc::clone(&stop_order);
            async move {
              stop_counter.fetch_add(1, Ordering::SeqCst);
              order.lock().map(|mut v| v.push("process.stop".into())).ok();
              Ok(())
            }
          }),
        )
        .worker(
          "enabled-role",
          worker(move |env: WorkerRunEnv| {
            let completed = Arc::clone(&completed_flag);
            let drained = Arc::clone(&drained_flag);
            let started = Arc::clone(&started_flag);
            async move {
              let signal = env.signal.unwrap_or_default();
              // Active job: completes even after shutdown is requested.
              started.notify_one();
              tokio::time::sleep(Duration::from_millis(40)).await;
              completed.fetch_add(1, Ordering::SeqCst);
              // Stop accepting new jobs and exit once the signal arrives.
              signal.cancelled().await;
              drained.store(signal.is_cancelled(), Ordering::SeqCst);
              Ok(())
            }
          }),
        )
        .worker(
          "disabled-role",
          worker(|_env| async { Err(WorkerError::Failed("role is disabled".into())) }),
        ),
    ),
    CoreParts::new(Extension::new("core")),
  )?);

  // Role registry exposes enabled and missing roles.
  assert!(service.roles.has("enabled-role"));
  assert!(service.roles.has("disabled-role"));
  assert!(!service.roles.has("missing-role"));
  assert_eq!(
    service.roles.owner("enabled-role").map(str::to_string),
    Some("roles".to_string())
  );

  // A disabled role's worker returns its error when run directly.
  let disabled = service
    .run_role("disabled-role", WorkerRunEnv::new("entry"))
    .await;
  assert!(matches!(disabled, Err(ServiceError::Workers(_))));
  // An unknown role is refused without installing the service.
  let unknown = run(
    Arc::clone(&service),
    "missing-role",
    "entry",
    RunOptions::default(),
  )
  .await;
  assert!(matches!(unknown, Err(ServiceError::UnknownRole { .. })));
  assert!(installed_service().is_none());

  // Run the enabled role with a cancellation signal; request shutdown while
  // its job is active and verify it drains before exiting.
  let signal = firecrawl_server::service::CancelSignal::new();
  let run_handle = {
    let service = Arc::clone(&service);
    let signal = signal.clone();
    tokio::spawn(async move {
      run(
        service,
        "enabled-role",
        "entry",
        RunOptions::default().with_signal(signal),
      )
      .await
    })
  };
  started.notified().await;
  tokio::time::sleep(Duration::from_millis(10)).await;
  shutdown_service(Some("enabled-role"), Some(&signal)).await?;
  // Shutdown again: process.stop hooks run at most once.
  shutdown_service(Some("enabled-role"), Some(&signal)).await?;
  let outcome = run_handle.await?;
  assert!(outcome.is_ok());
  assert_eq!(completed.load(Ordering::SeqCst), 1);
  assert!(drained.load(Ordering::SeqCst));
  assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
  assert_eq!(
    order.lock().map(|v| v.clone()).unwrap_or_default(),
    vec!["process.stop".to_string()]
  );

  replace_service(None);
  Ok(())
}
