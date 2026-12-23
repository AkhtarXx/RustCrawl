//! The service's own extension, applied first in every service, ported from
//! `apps/api/src/service/core-parts.ts`.
//!
//! It contributes the process roles, scrape engines and feature priorities,
//! search providers and LLM providers of the self-hosted deployment. Engine,
//! provider and worker implementations are wired from the Rust crates; the
//! metadata is static so creating a service never opens a queue, Redis or
//! database connection.

use std::collections::BTreeMap;
use std::sync::Arc;

use firecrawl_types::Config;

use crate::service::engines::{EngineFeature, core_engine_features, core_engines};
use crate::service::hooks::HookOptions;
use crate::service::llm_providers::core_llm_providers;
use crate::service::search_providers::core_search_providers;
use crate::service::workers::{Worker, WorkerError, WorkerRunEnv, worker};
use crate::service::{CoreParts, Extension, Logger, ServiceLogMeta};

/// Process role names contributed by the core extension.
pub const CORE_ROLE_NAMES: [&str; 7] = [
  "api",
  "harness",
  "nuq-fdb-worker",
  "nuq-prefetch-worker",
  "nuq-reconciler-worker",
  "nuq-worker",
  "queue-worker",
];

fn api_role() -> Arc<dyn Worker> {
  worker(|env: WorkerRunEnv| async move {
    let WorkerRunEnv { config, signal, .. } = env;
    let config = config.unwrap_or_else(Config::from_env);
    let service =
      crate::service::service().map_err(|error| WorkerError::Failed(error.to_string()))?;
    crate::serve_api(config, service, signal)
      .await
      .map_err(|error| WorkerError::Failed(error.to_string()))
  })
}

fn queue_worker_role() -> Arc<dyn Worker> {
  worker(|env: WorkerRunEnv| async move {
    let WorkerRunEnv { config, signal, .. } = env;
    let config = config.unwrap_or_else(Config::from_env);
    let service =
      crate::service::service().map_err(|error| WorkerError::Failed(error.to_string()))?;
    let webhooks = service.custom_worker_webhooks.then(|| {
      let service = Arc::clone(&service);
      let dispatch: Arc<firecrawl_worker::WebhookDispatch> =
        Arc::new(move |config, webhook, team_id, job_id, payload| {
          crate::service::spawn_webhook_event(
            Arc::clone(&service),
            config.clone(),
            webhook.cloned(),
            team_id.to_owned(),
            job_id.to_owned(),
            payload.event,
            payload.success,
            payload.data,
            payload.error,
          );
        });
      dispatch
    });
    let team_limit = service.custom_worker_limits.then(|| {
      let service = Arc::clone(&service);
      let limit: Arc<firecrawl_worker::TeamLimit> = Arc::new(move |team_id| {
        let service = Arc::clone(&service);
        Box::pin(async move { service.modules.limits.team_concurrency(&team_id).await })
      });
      limit
    });
    let record = service.custom_worker_job_store.then(|| {
      let record: Arc<firecrawl_worker::RecordJob> = Arc::new(move |terminal| {
        let service = Arc::clone(&service);
        Box::pin(async move {
          use crate::service::modules::JobOutcome;
          use crate::service::{JobKind, JobRecord};
          let outcome = match terminal.outcome {
            Ok(document) => JobOutcome::Completed { document },
            Err(error) => JobOutcome::Failed { error },
          };
          let job = JobRecord {
            id: terminal.id,
            kind: JobKind::Scrape,
            request_id: terminal.request.request_id.clone(),
            ctx: terminal.request,
            expires_at_ms: None,
            client_origin: None,
            estimated_jobs: None,
            job_access: None,
            url: terminal.url,
            credits_billed: None,
            time_taken_seconds: None,
            skip_nuq: false,
            is_parse: false,
          };
          service.modules.job_store.record(&job, &outcome).await
        })
      });
      record
    });
    firecrawl_worker::run_worker_with_modules(
      config,
      async move {
        match signal {
          Some(signal) => signal.cancelled().await,
          None => crate::shutdown_signal().await,
        }
      },
      firecrawl_worker::WorkerModules {
        webhooks,
        team_limit,
        record,
      },
    )
    .await
    .map_err(|error| WorkerError::Failed(error.to_string()))
  })
}

fn reconciler_role() -> Arc<dyn Worker> {
  worker(|env: WorkerRunEnv| async move {
    let WorkerRunEnv { config, signal, .. } = env;
    let config = config.unwrap_or_else(Config::from_env);
    match signal {
      Some(signal) => {
        firecrawl_worker::reconciler::run_reconciler_until(config, async move {
          signal.cancelled().await
        })
        .await
      }
      None => firecrawl_worker::reconciler::run_reconciler(config).await,
    }
    .map_err(|error| WorkerError::Failed(error.to_string()))
  })
}

fn harness_role() -> Arc<dyn Worker> {
  worker(|_env: WorkerRunEnv| async move {
    Err(WorkerError::Failed(
      "the harness role is not part of the self-hosted Rust port".to_string(),
    ))
  })
}

/// The process roles registered by the core extension. The BullMQ worker
/// replaces the original's nuq workers, so the nuq queue role names resolve to
/// the same worker runner; the reconciler role runs the reconciliation loop.
pub fn core_workers() -> BTreeMap<String, Arc<dyn Worker>> {
  BTreeMap::from([
    ("api".to_string(), api_role()),
    ("harness".to_string(), harness_role()),
    ("nuq-fdb-worker".to_string(), queue_worker_role()),
    ("nuq-prefetch-worker".to_string(), queue_worker_role()),
    ("nuq-reconciler-worker".to_string(), reconciler_role()),
    ("nuq-worker".to_string(), queue_worker_role()),
    ("queue-worker".to_string(), queue_worker_role()),
  ])
}

fn default_logger() -> Logger {
  Logger::new(|message, meta| {
    let hook = meta.hook.as_deref().unwrap_or("-");
    let error = meta.error.as_deref().unwrap_or("-");
    tracing::error!(hook, error, "{message}");
  })
}

/// The core extension: engines, engine features, search providers, LLM
/// providers and process roles.
pub fn core_extension() -> Extension {
  let mut extension = Extension::new("core");
  for engine in core_engines() {
    extension = extension.engine(engine);
  }
  for (name, feature) in core_engine_features() {
    extension = extension.engine_feature(name.as_str(), feature.priority);
  }
  for provider in core_search_providers() {
    extension = extension.search_provider(provider);
  }
  for provider in core_llm_providers() {
    extension = extension.llm_provider(provider);
  }
  for (role, worker) in core_workers() {
    extension = extension.worker(role, worker);
  }
  extension
}

/// Builds the default core parts: the core extension plus the logger that
/// receives failures the service does not return to a caller.
pub fn core_parts() -> CoreParts {
  CoreParts {
    core: core_extension(),
    logger: default_logger(),
    hook_options: HookOptions::default(),
  }
}

/// The engine feature definitions contributed by the core extension, for
/// inspection in tests.
pub fn core_feature_map() -> BTreeMap<String, EngineFeature> {
  core_engine_features()
}

/// Re-exported helper for custom core parts loggers.
pub fn core_logger_from_fn<F>(logger: F) -> Logger
where
  F: Fn(&str, ServiceLogMeta) + Send + Sync + 'static,
{
  Logger::new(logger)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::service::core_parts::core_extension;

  #[test]
  fn core_parts_contribute_every_builtin_engine_feature_provider_and_role() {
    let parts = core_parts();
    let core = &parts.core;
    assert_eq!(core.name, "core");
    let engine_names: Vec<&str> = core
      .engines
      .iter()
      .map(|engine| engine.name.as_str())
      .collect();
    assert_eq!(
      engine_names,
      vec!["wikipedia", "playwright", "fetch", "pdf", "document"]
    );
    assert_eq!(core.engine_features.len(), 20);
    let search_names: Vec<&str> = core
      .search_providers
      .iter()
      .map(|provider| provider.name())
      .collect();
    assert_eq!(search_names, vec!["searxng", "duckduckgo"]);
    let llm_names: Vec<&str> = core
      .llm_providers
      .iter()
      .map(|provider| provider.name())
      .collect();
    assert_eq!(llm_names, vec!["openai", "ollama"]);
    let roles: Vec<&str> = core.workers.keys().map(String::as_str).collect();
    assert_eq!(roles, CORE_ROLE_NAMES.to_vec());
    let _ = core_feature_map();
    let _ = core_extension();
  }
}
