//! Bridge between the service layer and the core scrape pipeline.
//!
//! Core `/v2/scrape` and `/v2/parse` run `firecrawl_scrape::scrape` in-process.
//! That pipeline reads its contributed engines and lifecycle hooks from
//! request-scoped carriers in `firecrawl-scrape` (`engine_registry::scope` and
//! `hooks::scope_hooks`). This module converts a [`Service`]'s engine registry
//! and hook dispatcher into those carriers and installs them for one core
//! scrape, so a deployment's extension engines and hooks affect core
//! requests without touching the process-wide fallback registries.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use firecrawl_scrape::EngineScrapeResult;
use firecrawl_scrape::engine_registry::{ContributedEngine, EngineScope, EngineScrapeFn};
use firecrawl_scrape::hooks::{
  EngineFallbackInfo, EngineSelectPlan, HookFuture, HtmlCleanPlan, ScrapeFinishedEvent,
  ScrapeHooks, ScrapeStartPlan,
};
use firecrawl_scrape::meta::{FeatureFlag, ScrapeMeta};
use firecrawl_types::{Config, Document, ScrapeFailure, ScrapeOptions};
use serde_json::{Value, json};

use crate::request_context::current;
use crate::responses::ErrorResponse;
use crate::service::engines::{Engine, EngineError, EngineRequest};
use crate::service::hooks::{HookPoint, Hooks};
use crate::service::service::Service;

/// Builds the request-scoped engine snapshot for `service`.
///
/// The core extension's built-in engines already exist in `firecrawl-scrape`
/// with the same implementations, so they are skipped (bridging them would
/// recurse through their wrapper callbacks). Every engine contributed or
/// overridden by another extension is converted into a
/// [`ContributedEngine`], together with the service's engine-feature
/// priorities.
pub fn engine_scope_for_service(service: &Service, config: &Config) -> EngineScope {
  let owners = service.engines.describe_engines();
  let mut engines = Vec::new();
  for engine in service.engines.all() {
    if owners.get(&engine.name).map(String::as_str) == Some("core") {
      continue;
    }
    engines.push(Arc::new(contributed_engine(engine, config)));
  }
  let feature_priorities = service
    .engines
    .features()
    .into_iter()
    .map(|(name, feature)| (name, feature.priority))
    .collect::<BTreeMap<_, _>>();
  EngineScope {
    engines,
    feature_priorities,
  }
}

fn contributed_engine(engine: Engine, config: &Config) -> ContributedEngine {
  let features = engine
    .features
    .iter()
    .filter(|(_, supported)| **supported)
    .filter_map(|(name, _)| FeatureFlag::from_name(name))
    .collect::<std::collections::BTreeSet<_>>();

  let service_scrape = Arc::clone(&engine.scrape);
  let scrape_config = config.clone();
  let scrape: EngineScrapeFn = Arc::new(move |meta: &ScrapeMeta, _attempt| {
    let request = EngineRequest {
      id: meta.id.clone(),
      url: meta.url.clone(),
      options: meta.options.clone(),
      config: scrape_config.clone(),
    };
    let future = service_scrape(request);
    Box::pin(async move {
      match future.await {
        Ok(result) => Ok(result),
        Err(EngineError::Failed(message)) => Err(ScrapeFailure::Unknown { inner: message }),
        Err(other) => Err(ScrapeFailure::Unknown {
          inner: other.to_string(),
        }),
      }
    })
  });

  let service_max_time = engine.max_reasonable_time.clone();
  let max_config = config.clone();
  let max_reasonable_time = Arc::new(move |meta: &ScrapeMeta| {
    let Some(max) = service_max_time.as_ref() else {
      return 30_000;
    };
    let request = EngineRequest {
      id: meta.id.clone(),
      url: meta.url.clone(),
      options: meta.options.clone(),
      config: max_config.clone(),
    };
    max(&request)
  });

  ContributedEngine {
    name: engine.name,
    quality: engine.quality,
    features,
    enabled: engine.enabled,
    scrape,
    max_reasonable_time,
    explicit_only: engine.explicit_only,
    cache: engine.cache,
    file_only: engine.file_only,
    supports_profile: engine.supports_profile,
    prefetches_files: engine.prefetches_files,
    allow_empty_content: engine.allow_empty_content,
    method: "scrape".to_string(),
  }
}

/// The scrape lifecycle hooks of a service, adapted to the scrape crate's
/// [`ScrapeHooks`] trait. Transform points round-trip the plan/document/result
/// as JSON; `scrape.finished` delivers the event payload as an awaited service
/// hook.
#[derive(Clone)]
pub struct ServiceScrapeHooks {
  hooks: Hooks,
}

impl std::fmt::Debug for ServiceScrapeHooks {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ServiceScrapeHooks")
      .field("hooks", &self.hooks)
      .finish()
  }
}

impl ServiceScrapeHooks {
  pub fn new(service: &Service) -> Self {
    Self {
      hooks: service.hooks.clone(),
    }
  }
}

fn scrape_meta_info(meta: &ScrapeMeta) -> Value {
  json!({
    "id": &meta.id,
    "url": &meta.url,
    "options": &meta.options,
    "state": meta.state.snapshot(),
    "ctx": current(),
  })
}

fn hook_failure(label: &str, error: impl std::fmt::Display) -> ScrapeFailure {
  ScrapeFailure::Unknown {
    inner: format!("service hook {label} failed: {error}"),
  }
}

fn plan_to_json(plan: &ScrapeStartPlan) -> Value {
  json!({
    "options": &plan.options,
    "features": plan.features.iter().map(|flag| flag.as_str()).collect::<Vec<_>>(),
    "needsMarkdown": plan.needs_markdown,
    "url": &plan.url,
    "unnormalizedSourceURL": &plan.unnormalized_source_url,
    "checkRobots": plan.check_robots,
  })
}

fn plan_from_json(value: Value, mut plan: ScrapeStartPlan) -> Result<ScrapeStartPlan, String> {
  let Some(object) = value.as_object() else {
    return Err("scrape.start hook must return an object".to_string());
  };
  if let Some(options) = object.get("options") {
    plan.options = serde_json::from_value::<ScrapeOptions>(options.clone())
      .map_err(|error| format!("invalid scrape.start options: {error}"))?;
  }
  if let Some(features) = object.get("features") {
    let names = features
      .as_array()
      .ok_or_else(|| "scrape.start features must be an array".to_string())?;
    let mut flags = std::collections::BTreeSet::new();
    for name in names {
      let name = name
        .as_str()
        .ok_or_else(|| "scrape.start features must contain strings".to_string())?;
      if let Some(flag) = FeatureFlag::from_name(name) {
        flags.insert(flag);
      }
    }
    plan.features = flags;
  }
  if let Some(needs_markdown) = object.get("needsMarkdown") {
    plan.needs_markdown = needs_markdown
      .as_bool()
      .ok_or_else(|| "scrape.start needsMarkdown must be a boolean".to_string())?;
  }
  if let Some(url) = object.get("url") {
    plan.url = match url {
      Value::Null => None,
      other => Some(
        other
          .as_str()
          .ok_or_else(|| "scrape.start url must be a string or null".to_string())?
          .to_string(),
      ),
    };
  }
  if let Some(source) = object.get("unnormalizedSourceURL") {
    plan.unnormalized_source_url = match source {
      Value::Null => None,
      other => Some(
        other
          .as_str()
          .ok_or_else(|| "scrape.start unnormalizedSourceURL must be a string or null".to_string())?
          .to_string(),
      ),
    };
  }
  if let Some(check_robots) = object.get("checkRobots") {
    plan.check_robots = match check_robots {
      Value::Null => None,
      other => Some(
        other
          .as_bool()
          .ok_or_else(|| "scrape.start checkRobots must be a boolean or null".to_string())?,
      ),
    };
  }
  Ok(plan)
}

fn engine_plan_to_json(plan: &EngineSelectPlan) -> Value {
  json!({
    "candidates": &plan.candidates,
    "suppressUnsupportedWarnings": plan.suppress_unsupported_warnings,
    "continueWaterfall": plan.continue_waterfall,
  })
}

fn engine_plan_from_json(
  value: Value,
  mut plan: EngineSelectPlan,
) -> Result<EngineSelectPlan, String> {
  let Some(object) = value.as_object() else {
    return Err("engine selection hook must return an object".to_string());
  };
  if let Some(candidates) = object.get("candidates") {
    let list = candidates
      .as_array()
      .ok_or_else(|| "candidates must be an array".to_string())?;
    let mut names = Vec::with_capacity(list.len());
    for candidate in list {
      names.push(
        candidate
          .as_str()
          .ok_or_else(|| "candidates must contain strings".to_string())?
          .to_string(),
      );
    }
    plan.candidates = names;
  }
  if let Some(suppress) = object.get("suppressUnsupportedWarnings") {
    plan.suppress_unsupported_warnings = suppress
      .as_bool()
      .ok_or_else(|| "suppressUnsupportedWarnings must be a boolean".to_string())?;
  }
  if let Some(continue_waterfall) = object.get("continueWaterfall") {
    plan.continue_waterfall = continue_waterfall
      .as_bool()
      .ok_or_else(|| "continueWaterfall must be a boolean".to_string())?;
  }
  Ok(plan)
}

fn html_clean_to_json(plan: &HtmlCleanPlan) -> Value {
  json!({
    "url": &plan.url,
    "rawHtml": &plan.raw_html,
    "includeTags": &plan.include_tags,
    "excludeTags": &plan.exclude_tags,
    "onlyMainContent": plan.only_main_content,
    "html": &plan.html,
  })
}

fn html_clean_from_json(value: Value, mut plan: HtmlCleanPlan) -> Result<HtmlCleanPlan, String> {
  let Some(object) = value.as_object() else {
    return Err("scrape.html.clean hook must return an object".to_string());
  };
  // `rawHtml` is input-only upstream; keep the fetched raw HTML regardless.
  if let Some(include_tags) = object.get("includeTags") {
    plan.include_tags = serde_json::from_value(include_tags.clone())
      .map_err(|error| format!("invalid includeTags: {error}"))?;
  }
  if let Some(exclude_tags) = object.get("excludeTags") {
    plan.exclude_tags = serde_json::from_value(exclude_tags.clone())
      .map_err(|error| format!("invalid excludeTags: {error}"))?;
  }
  if let Some(only_main_content) = object.get("onlyMainContent") {
    plan.only_main_content = only_main_content
      .as_bool()
      .ok_or_else(|| "onlyMainContent must be a boolean".to_string())?;
  }
  if let Some(html) = object.get("html") {
    plan.html = match html {
      Value::Null => None,
      other => Some(
        other
          .as_str()
          .ok_or_else(|| "html must be a string or null".to_string())?
          .to_string(),
      ),
    };
  }
  Ok(plan)
}

impl ScrapeHooks for ServiceScrapeHooks {
  fn scrape_start<'a>(
    &'a self,
    plan: ScrapeStartPlan,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<ScrapeStartPlan, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeStart) {
        return Ok(plan);
      }
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeStart,
          plan_to_json(&plan),
          scrape_meta_info(meta),
        )
        .await
        .map_err(|error| hook_failure("scrape.start", error))?;
      plan_from_json(next, plan).map_err(|error| hook_failure("scrape.start", error))
    })
  }

  fn scrape_engines_select<'a>(
    &'a self,
    plan: EngineSelectPlan,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineSelectPlan, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeEnginesSelect) {
        return Ok(plan);
      }
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeEnginesSelect,
          engine_plan_to_json(&plan),
          scrape_meta_info(meta),
        )
        .await
        .map_err(|error| hook_failure("scrape.engines.select", error))?;
      engine_plan_from_json(next, plan)
        .map_err(|error| hook_failure("scrape.engines.select", error))
    })
  }

  fn scrape_engine_fallback<'a>(
    &'a self,
    plan: EngineSelectPlan,
    info: EngineFallbackInfo,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineSelectPlan, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeEngineFallback) {
        return Ok(plan);
      }
      let mut hook_info = scrape_meta_info(meta);
      if let Some(object) = hook_info.as_object_mut() {
        object.insert("failed".to_string(), json!(info.failed));
        object.insert(
          "error".to_string(),
          json!({
            "message": info.error.message(),
            "code": info.error.code().map(|code| code.as_str()),
          }),
        );
      }
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeEngineFallback,
          engine_plan_to_json(&plan),
          hook_info,
        )
        .await
        .map_err(|error| hook_failure("scrape.engine.fallback", error))?;
      engine_plan_from_json(next, plan)
        .map_err(|error| hook_failure("scrape.engine.fallback", error))
    })
  }

  fn scrape_fetched<'a>(
    &'a self,
    result: EngineScrapeResult,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineScrapeResult, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeFetched) {
        return Ok(result);
      }
      let value =
        serde_json::to_value(&result).map_err(|error| hook_failure("scrape.fetched", error))?;
      let next = self
        .hooks
        .transform(HookPoint::ScrapeFetched, value, scrape_meta_info(meta))
        .await
        .map_err(|error| hook_failure("scrape.fetched", error))?;
      serde_json::from_value::<EngineScrapeResult>(next)
        .map_err(|error| hook_failure("scrape.fetched", error))
    })
  }

  fn scrape_html_clean<'a>(
    &'a self,
    plan: HtmlCleanPlan,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<HtmlCleanPlan, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeHtmlClean) {
        return Ok(plan);
      }
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeHtmlClean,
          html_clean_to_json(&plan),
          scrape_meta_info(meta),
        )
        .await
        .map_err(|error| hook_failure("scrape.html.clean", error))?;
      html_clean_from_json(next, plan).map_err(|error| hook_failure("scrape.html.clean", error))
    })
  }

  fn scrape_document_markdown<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeDocumentMarkdown) {
        return Ok(document);
      }
      let value = serde_json::to_value(&document)
        .map_err(|error| hook_failure("scrape.document.markdown", error))?;
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeDocumentMarkdown,
          value,
          scrape_meta_info(meta),
        )
        .await
        .map_err(|error| hook_failure("scrape.document.markdown", error))?;
      serde_json::from_value::<Document>(next)
        .map_err(|error| hook_failure("scrape.document.markdown", error))
    })
  }

  fn scrape_document_derived<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeDocumentDerived) {
        return Ok(document);
      }
      let value = serde_json::to_value(&document)
        .map_err(|error| hook_failure("scrape.document.derived", error))?;
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeDocumentDerived,
          value,
          scrape_meta_info(meta),
        )
        .await
        .map_err(|error| hook_failure("scrape.document.derived", error))?;
      serde_json::from_value::<Document>(next)
        .map_err(|error| hook_failure("scrape.document.derived", error))
    })
  }

  fn scrape_document_extracted<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeDocumentExtracted) {
        return Ok(document);
      }
      let value = serde_json::to_value(&document)
        .map_err(|error| hook_failure("scrape.document.extracted", error))?;
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeDocumentExtracted,
          value,
          scrape_meta_info(meta),
        )
        .await
        .map_err(|error| hook_failure("scrape.document.extracted", error))?;
      serde_json::from_value::<Document>(next)
        .map_err(|error| hook_failure("scrape.document.extracted", error))
    })
  }

  fn scrape_document_final<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeDocumentFinal) {
        return Ok(document);
      }
      let value = serde_json::to_value(&document)
        .map_err(|error| hook_failure("scrape.document.final", error))?;
      let next = self
        .hooks
        .transform(
          HookPoint::ScrapeDocumentFinal,
          value,
          scrape_meta_info(meta),
        )
        .await
        .map_err(|error| hook_failure("scrape.document.final", error))?;
      serde_json::from_value::<Document>(next)
        .map_err(|error| hook_failure("scrape.document.final", error))
    })
  }

  fn scrape_finished_async<'a>(
    &'a self,
    meta: &'a ScrapeMeta,
    event: &'a ScrapeFinishedEvent,
  ) -> HookFuture<'a, ()> {
    Box::pin(async move {
      if !self.hooks.has(HookPoint::ScrapeFinished) {
        return;
      }
      let payload = json!({
        "jobId": &event.job_id,
        "kind": &event.kind,
        "ctx": current(),
        "url": &event.url,
        "options": &event.options,
        "state": &event.state,
        "document": event.result.as_ref().ok(),
        "error": event.result.as_ref().err().map(|failure| json!({
          "message": failure.message(),
          "code": failure.code().map(|code| code.as_str()),
        })),
        "charged": event.charged,
        "timeTakenMs": event.time_taken_ms,
        "isParse": event.kind == "parse",
      });
      if let Err(error) = self.hooks.run(HookPoint::ScrapeFinished, payload).await {
        tracing::warn!(%error, scrape_id = %meta.id, "scrape.finished service hook failed");
      }
    })
  }
}

/// Runs one core scrape with the service's contributed engines, feature
/// priorities and scrape lifecycle hooks installed for the duration of
/// `future`.
pub async fn scoped_scrape<F, T>(service: &Service, config: &Config, future: F) -> T
where
  F: Future<Output = T>,
{
  let scope = engine_scope_for_service(service, config);
  let hooks: Arc<dyn ScrapeHooks> = Arc::new(ServiceScrapeHooks::new(service));
  firecrawl_scrape::engine_registry::scope(
    scope,
    firecrawl_scrape::hooks::scope_hooks(hooks, future),
  )
  .await
}

/// Renders a scrape failure that has no HTTP status and no error code (an
/// internal control signal that escaped the pipeline) using the service's
/// messages module for the contact text, preserving the core error envelope.
/// Returns `None` for ordinary failures the middleware renders itself.
pub fn unexpected_scrape_response(
  service: &Service,
  failure: &ScrapeFailure,
  job_id: Option<String>,
) -> Option<Response> {
  if failure.http_status().is_some() || failure.code().is_some() {
    return None;
  }
  let error_id = uuid::Uuid::now_v7().to_string();
  tracing::error!(error_id, ?job_id, ?failure, "Scrape failed unexpectedly");
  let body = ErrorResponse {
    code: Some("UNKNOWN_ERROR".to_string()),
    error: service.error_contact(Some(&error_id)),
    job_id,
    ..ErrorResponse::plain(String::new())
  };
  Some((StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response())
}
