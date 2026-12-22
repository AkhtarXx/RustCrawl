//! The scrape pipeline orchestrator, ported from
//! `apps/api/src/scraper/scrapeURL/index.ts`.
//!
//! `scrape_url` runs the engine waterfall: engines start one at a time, race
//! concurrently, and the first result that passes the success factors wins and
//! snipes the rest. Feature-toggle signals (`AddFeature`/`RemoveFeature`)
//! restart the waterfall with adjusted flags, bounded by a retry tracker.
//!
//! `/v2/parse` uploads (`internal.uploaded_file`) skip the waterfall
//! entirely: [`scrape_uploaded`] ports the `uploadedFile` handling of
//! `buildMetaObject` â€” the pdf/document/image/html classification behind the
//! prefetches it builds â€” plus the engines' prefetch paths, running the
//! bytes through the engine their classification mandates without any
//! network fetch.

mod browser;
mod browser_outputs;
pub mod browser_service;
mod document;
mod download;
pub mod engine_registry;
pub mod fetch;
pub mod formats;
mod guard_proxy;
pub mod hooks;
mod image;
mod image_details;
pub mod internal;
pub mod json_grounding;
pub mod markdown;
pub mod markdown_options;
mod md_html;
pub mod meta;
pub mod meta_context;
pub mod mock;
mod ocr;
mod pdf;
mod pdf_handoff;
mod playwright;
pub mod request_context;
pub mod robots;
pub mod structured;
pub mod transform;
pub mod transformers;
mod wikipedia;

pub use playwright::shutdown_browser;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use firecrawl_types::document::CacheState;
use firecrawl_types::{
  Config, Document, DocumentMetadata, ProxyUsed, ScrapeFailure, ScrapeOptions,
};
use meta::{
  Engine, FeatureFlag, ResolvedFallbackEntry, engine_max_reasonable_time, resolve_candidate_engines,
};
use tokio::task::JoinSet;

use crate::download::file_size_limit_reason;
use crate::formats::{
  document_content_type_from_extension, document_extension_from_content_type,
  document_extension_from_url_path, image_content_type_from_extension,
  image_extension_from_content_type,
};
use crate::internal::{InternalOptions, UploadedFile, UploadedFileKind};
use crate::meta::ScrapeMeta;
use crate::pdf::{PDF_DOWNLOAD_MAX_FILE_SIZE, is_pdf_buffer};

/// `MAX_HTML_SIZE_FOR_MARKDOWN_CHECK`: above this the success check skips
/// markdown conversion.
const MAX_HTML_SIZE_FOR_MARKDOWN_CHECK: usize = 300 * 1024;

/// The default scrape timeout, from the original's 5-minute fallback.
const DEFAULT_SCRAPE_TIMEOUT: Duration = Duration::from_secs(300);

/// What an engine produced, ported from `EngineScrapeResult`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EngineScrapeResult {
  pub url: String,
  pub html: String,
  pub raw_base64: Option<String>,
  pub network: Option<Vec<firecrawl_types::document::NetworkResponse>>,
  pub etag: Option<String>,
  pub markdown: Option<String>,
  pub status_code: i32,
  pub error: Option<String>,
  pub screenshot: Option<String>,
  pub actions: Option<firecrawl_types::document::ActionsResult>,
  pub content_type: Option<String>,
  pub proxy_used: ProxyUsed,
  pub pdf_metadata: Option<PdfMetadataSummary>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PdfMetadataSummary {
  pub num_pages: Option<i32>,
  pub total_pages: Option<i32>,
  pub title: Option<String>,
}

impl Default for EngineScrapeResult {
  fn default() -> Self {
    Self {
      url: String::new(),
      html: String::new(),
      raw_base64: None,
      network: None,
      etag: None,
      markdown: None,
      status_code: 200,
      error: None,
      screenshot: None,
      actions: None,
      content_type: None,
      proxy_used: ProxyUsed::Basic,
      pdf_metadata: None,
    }
  }
}

/// The winning engine plus its result and unsupported features.
struct WaterfallSuccess {
  unsupported_features: BTreeSet<FeatureFlag>,
  result: EngineScrapeResult,
  winner_engine: String,
  cache_info: Option<String>,
  cache_engine_attempted: bool,
}

/// Retry accounting, ported from `ScrapeRetryTracker`.
#[derive(Debug, Default)]
struct RetryTracker {
  stats: firecrawl_types::error::ScrapeRetryStats,
}

impl RetryTracker {
  fn record(
    &mut self,
    config: &Config,
    reason: firecrawl_types::error::ScrapeRetryLimitReason,
    last_error: &ScrapeFailure,
  ) -> Result<(), ScrapeFailure> {
    use firecrawl_types::error::ScrapeRetryLimitReason as Reason;

    self.stats.total_attempts = self.stats.total_attempts.saturating_add(1);
    if self.stats.total_attempts > config.scrape_max_attempts {
      return Err(ScrapeFailure::retry_limit(Reason::Global, self.stats));
    }

    let exceeded = match reason {
      Reason::FeatureToggle => {
        self.stats.add_feature_attempts = self.stats.add_feature_attempts.saturating_add(1);
        self.stats.add_feature_attempts > config.scrape_max_feature_toggles
      }
      Reason::FeatureRemoval => {
        self.stats.remove_feature_attempts = self.stats.remove_feature_attempts.saturating_add(1);
        self.stats.remove_feature_attempts > config.scrape_max_feature_removals
      }
      Reason::PdfAntibot | Reason::PdfFetchProxy => {
        if reason == Reason::PdfAntibot {
          self.stats.pdf_antibot_attempts = self.stats.pdf_antibot_attempts.saturating_add(1);
        } else {
          self.stats.pdf_fetch_proxy_attempts =
            self.stats.pdf_fetch_proxy_attempts.saturating_add(1);
        }
        // Antibot and proxy-failure retries share one prefetch budget.
        self
          .stats
          .pdf_antibot_attempts
          .saturating_add(self.stats.pdf_fetch_proxy_attempts)
          > config.scrape_max_pdf_prefetches
      }
      Reason::DocumentAntibot | Reason::DocumentFetchProxy => {
        if reason == Reason::DocumentAntibot {
          self.stats.document_antibot_attempts =
            self.stats.document_antibot_attempts.saturating_add(1);
        } else {
          self.stats.document_fetch_proxy_attempts =
            self.stats.document_fetch_proxy_attempts.saturating_add(1);
        }
        self
          .stats
          .document_antibot_attempts
          .saturating_add(self.stats.document_fetch_proxy_attempts)
          > config.scrape_max_document_prefetches
      }
      Reason::Global => false,
    };

    if exceeded {
      return Err(ScrapeFailure::retry_limit(reason, self.stats));
    }

    tracing::warn!(
      ?reason,
      ?last_error,
      "scrapeURL retrying after handled error"
    );
    Ok(())
  }
}

/// Dispatch to a built-in or contributed engine implementation, then run the
/// success-factor check on its result, like `scrapeURLLoopIter`.
async fn run_engine(
  meta: Arc<ScrapeMeta>,
  config: &Config,
  entry: &ResolvedFallbackEntry,
  attempt: &engine_registry::AttemptContext,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  if let Some(contributed) = meta.contributed_engine(&entry.engine) {
    let result = contributed.scrape.as_ref()(meta.as_ref(), attempt).await?;
    check_success_factors_for(
      &meta,
      &entry.engine,
      entry.descriptor.allow_empty_content,
      &result,
    )?;
    return Ok(result);
  }

  let Some(engine) = entry.builtin.or_else(|| Engine::from_name(&entry.engine)) else {
    return Err(ScrapeFailure::Unknown {
      inner: format!(
        "Engine \"{}\" is not registered on the service",
        entry.engine
      ),
    });
  };
  let result = match engine {
    Engine::Fetch => {
      let page = fetch::scrape_url_with_fetch(&meta).await?;
      let markdown = transformers::is_markdown_content_type(page.content_type.as_deref())
        .then(|| page.html.clone());
      EngineScrapeResult {
        url: page.url,
        etag: page.etag,
        html: page.html,
        markdown,
        status_code: page.status_code,
        content_type: page.content_type,
        raw_base64: page
          .body
          .map(|body| base64::engine::general_purpose::STANDARD.encode(body)),
        proxy_used: ProxyUsed::Basic,
        ..EngineScrapeResult::default()
      }
    }
    Engine::Pdf => pdf::scrape_pdf(&meta).await?,
    Engine::Document => document::scrape_document(&meta).await?,
    Engine::Image => image::scrape_image(&meta).await?,
    Engine::Playwright => playwright::scrape_url_with_playwright(&meta, config).await?,
    Engine::Wikipedia => wikipedia::scrape_url_with_wikipedia(&meta, config).await?,
  };

  check_success_factors_for(
    &meta,
    engine.as_str(),
    entry.descriptor.allow_empty_content,
    &result,
  )?;
  Ok(result)
}

fn resolved_max_reasonable_time(entry: &ResolvedFallbackEntry, meta: &ScrapeMeta) -> u64 {
  if let Some(contributed) = meta.contributed_engine(&entry.engine) {
    return contributed.max_reasonable_time.as_ref()(meta);
  }
  entry
    .builtin
    .or_else(|| Engine::from_name(&entry.engine))
    .map(engine_max_reasonable_time)
    .unwrap_or(30_000)
}

/// `FIRECRAWL_LOCAL_BROWSER`: `always`/`auto` opt into the built-in CDP
/// browser engine when no Playwright microservice is configured; anything
/// else (including unset) keeps the original fetch-only behavior.
fn local_browser_enabled() -> bool {
  matches!(
    std::env::var("FIRECRAWL_LOCAL_BROWSER").as_deref(),
    Ok("always") | Ok("auto")
  )
}

/// `tokio::time::sleep_until(deadline)` for a checked `Instant + Duration`:
/// an unrepresentable sum has no wake-up point, so the sleep never fires.
async fn sleep_until_deadline(deadline: Option<tokio::time::Instant>) {
  match deadline {
    Some(deadline) => tokio::time::sleep_until(deadline).await,
    None => std::future::pending::<()>().await,
  }
}

/// The engine waterfall, ported from `scrapeURLLoop`.
async fn scrape_url_loop(
  meta: Arc<ScrapeMeta>,
  config: &Config,
) -> Result<WaterfallSuccess, ScrapeFailure> {
  let mut fallback_list = meta.fallback_list(config)?;

  if let Some(hooks) = hooks::get() {
    let existing: std::collections::HashMap<String, ResolvedFallbackEntry> = fallback_list
      .iter()
      .cloned()
      .map(|entry| (entry.engine.clone(), entry))
      .collect();
    let plan = hooks::EngineSelectPlan {
      candidates: fallback_list
        .iter()
        .map(|entry| entry.engine.clone())
        .collect(),
      suppress_unsupported_warnings: false,
      continue_waterfall: false,
    };
    let plan = hooks::call_engines_select(hooks.as_ref(), plan, &meta).await?;
    fallback_list = resolve_candidate_engines(
      &meta,
      config,
      &plan.candidates,
      &existing,
      plan.suppress_unsupported_warnings,
    );
  }

  if meta.options.has_format("rawBase64") {
    fallback_list.retain(|entry| meta::is_raw_base64_capable(&entry.descriptor));
  }
  tracing::info!(
    engines = %fallback_list
      .iter()
      .map(|entry| entry.engine.as_str())
      .collect::<Vec<_>>()
      .join(","),
    "Selected engines"
  );

  if meta.feature_flags.contains(&FeatureFlag::Actions)
    && (fallback_list.is_empty()
      || fallback_list
        .iter()
        .all(|entry| entry.unsupported_features.contains(&FeatureFlag::Actions)))
  {
    return Err(ScrapeFailure::ActionsNotSupported {
      message: if meta.playwright_url.is_some() {
        "Actions are not supported by any available engines. Actions require Fire Engine (fire-engine) to be enabled."
      } else {
        "Actions are not supported by any available engines. Actions require a browser engine to be enabled."
      }
      .to_string(),
    });
  }

  let timeout = meta
    .options
    .timeout
    .map(Duration::from_millis)
    .unwrap_or(DEFAULT_SCRAPE_TIMEOUT);
  // Checked adds: the workspace denies unchecked `Instant + Duration`, and
  // an unrepresentable sum (a timeout of roughly 584 million years or more)
  // has no wake-up point, so the timeout branch never fires — like the
  // original's plain `+`, only without the wrap.
  let deadline = tokio::time::Instant::now().checked_add(timeout);

  let mut all_entries: std::collections::HashMap<String, ResolvedFallbackEntry> = fallback_list
    .iter()
    .cloned()
    .map(|entry| (entry.engine.clone(), entry))
    .collect();
  let mut remaining: Vec<ResolvedFallbackEntry> = fallback_list;
  // Dropping the parent scrape must stop outstanding requests, including
  // cancellation after a worker loses its Redis concurrency lease.
  let mut in_flight = JoinSet::new();
  let mut engines_attempted: Vec<String> = Vec::new();
  let mut transport_failure = None;
  let mut cache_engine_attempted = false;

  // Start engines one at a time; after each start, wait for it (and any
  // earlier engines still racing) until the waterfall delay passes, then
  // start the next one too.
  while !remaining.is_empty() || !in_flight.is_empty() {
    if let Some(entry) = remaining.first().cloned() {
      let start = tokio::time::Instant::now();
      let wait_until_waterfall = Duration::from_millis(
        resolved_max_reasonable_time(&entry, &meta)
          .saturating_add(config.scrapeurl_engine_waterfall_delay_ms),
      );
      let attempt_index = engines_attempted.len().saturating_add(1);
      engines_attempted.push(entry.engine.clone());
      if entry.descriptor.cache {
        cache_engine_attempted = true;
      }
      tracing::info!(
        engine = entry.engine.as_str(),
        ?wait_until_waterfall,
        "Scraping via engine"
      );
      let task_meta = Arc::clone(&meta);
      let task_config = config.clone();
      let task_entry = entry.clone();
      let attempt = Arc::new(engine_registry::AttemptContext::new(
        entry.engine.clone(),
        attempt_index,
        meta.attempt_request_context(),
      ));
      in_flight.spawn(async move {
        let result = run_engine(task_meta, &task_config, &task_entry, &attempt).await;
        let cache_hit = attempt.cache_hit();
        (task_entry, cache_hit, result)
      });
      remaining.remove(0);

      let waterfall_at = start.checked_add(wait_until_waterfall);
      loop {
        if in_flight.is_empty() {
          break;
        }
        tokio::select! {
          biased;

          finished = in_flight.join_next() => {
            let Some(joined) = finished else { break };
            match joined {
              Ok((entry, cache_hit, Ok(mut result))) => {
                if let Some(hooks) = hooks::get() {
                  result = hooks::call_fetched(hooks.as_ref(), result, &meta).await?;
                }
                return Ok(WaterfallSuccess {
                  unsupported_features: entry.unsupported_features,
                  result,
                  winner_engine: entry.engine,
                  cache_info: cache_hit,
                  cache_engine_attempted: cache_engine_attempted || entry.descriptor.cache,
                });
              }
              Ok((entry, _, Err(failure))) => {
                let engine = entry.engine.clone();
                if matches!(failure, ScrapeFailure::JobCancelled) {
                  return Err(failure);
                }
                if failure.aborts_engine_race() {
                  return Err(ScrapeFailure::NoEnginesLeft {
                    engines: engines_attempted.join(", "),
                  });
                }
                let mut continue_waterfall = false;
                if let Some(hooks) = hooks::get() {
                  let plan = hooks::EngineSelectPlan {
                    candidates: remaining.iter().map(|entry| entry.engine.clone()).collect(),
                    suppress_unsupported_warnings: false,
                    continue_waterfall: false,
                  };
                  let info = hooks::EngineFallbackInfo {
                    failed: engine.clone(),
                    error: failure.clone(),
                  };
                  let plan = hooks::call_engine_fallback(hooks.as_ref(), plan, info, &meta).await?;
                  continue_waterfall = plan.continue_waterfall;
                  let attempted: BTreeSet<String> =
                    engines_attempted.iter().cloned().collect();
                  // Any engine already started (including one still racing)
                  // is not re-queued; the remaining plan is resolved against
                  // the existing entries.
                  let eligible: Vec<String> = plan
                    .candidates
                    .into_iter()
                    .filter(|name| !attempted.contains(name) && name != &engine)
                    .collect();
                  let resolved = resolve_candidate_engines(
                    &meta,
                    config,
                    &eligible,
                    &all_entries,
                    plan.suppress_unsupported_warnings,
                  );
                  for entry in &resolved {
                    all_entries.insert(entry.engine.clone(), entry.clone());
                  }
                  remaining = resolved;
                }
                if failure.ends_engine_loop()
                  && !matches!(failure, ScrapeFailure::EngineUnsuccessful { .. })
                  && !continue_waterfall
                {
                  return Err(failure);
                }
                if matches!(failure, ScrapeFailure::CapacityExceeded)
                  && engine == "playwright"
                  && (meta.feature_flags.contains(&FeatureFlag::WaitFor)
                    || meta.feature_flags.contains(&FeatureFlag::WaitForSelector)
                    || meta.feature_flags.contains(&FeatureFlag::Actions)
                    || meta.feature_flags.contains(&FeatureFlag::Screenshot)
                    || meta.feature_flags.contains(&FeatureFlag::ScreenshotFullScreen)
                    || meta.feature_flags.contains(&FeatureFlag::Viewport)
                    || meta.feature_flags.contains(&FeatureFlag::ColorScheme)
                    || meta.feature_flags.contains(&FeatureFlag::DismissOverlays)
                    || meta.feature_flags.contains(&FeatureFlag::IncludeFrames))
                {
                  return Err(failure);
                }
                tracing::warn!(engine = engine.as_str(), %failure, "Engine failed");
                if matches!(failure, ScrapeFailure::CapacityExceeded)
                  || (transport_failure.is_none()
                    && matches!(failure, ScrapeFailure::UpstreamConnection | ScrapeFailure::Timeout { .. }))
                {
                  transport_failure = Some(failure);
                }
                // Keep racing whatever is left; if nothing is and no engine
                // remains, the outer loop starts the next engine.
                if in_flight.is_empty() {
                  break;
                }
              }
              Err(join_error) => {
                // A panicked engine task is an engine failure.
                if join_error.is_panic() {
                  tracing::error!("Engine task panicked");
                }
                if in_flight.is_empty() {
                  break;
                }
              }
            }
          }

          _ = sleep_until_deadline(waterfall_at), if !remaining.is_empty() => {
            // Time to waterfall to the next engine.
            break;
          }

          _ = sleep_until_deadline(deadline) => {
            return Err(ScrapeFailure::Timeout { processing: None });
          }
        }
      }
    } else if in_flight.is_empty() {
      break;
    }
  }

  Err(
    transport_failure.unwrap_or_else(|| ScrapeFailure::NoEnginesLeft {
      engines: engines_attempted.join(", "),
    }),
  )
}

/// `scrapeURLLoopIterInner`'s success-factor check, raised as
/// `EngineUnsuccessfulError` / `AddFeatureError` by the original. Runs on the
/// engine result inside the engine task, before the result can win.
fn check_success_factors(
  meta: &ScrapeMeta,
  engine: Engine,
  result: &EngineScrapeResult,
) -> Result<(), ScrapeFailure> {
  check_success_factors_for(meta, engine.as_str(), false, result)
}

fn check_success_factors_for(
  meta: &ScrapeMeta,
  engine: &str,
  allow_empty_content: bool,
  result: &EngineScrapeResult,
) -> Result<(), ScrapeFailure> {
  let needs_markdown = meta.options.needs_markdown() || meta.needs_markdown;
  let raw_only = meta.options.only_raw_base64();

  // The markdown the quality check inspects, chosen exactly like the
  // original's cascade: rawBase64 presence, sitemap/robots-txt internals and
  // non-markdown requests check the HTML itself; large HTML skips conversion;
  // an engine-native markdown wins; everything else derives it.
  let check_markdown = if raw_only {
    result
      .raw_base64
      .as_deref()
      .map(|_| "rawBase64".to_string())
      .unwrap_or_default()
  } else if meta.internal.team_id == "sitemap"
    || meta.internal.team_id == "robots-txt"
    || !needs_markdown
  {
    result.html.trim().to_string()
  } else if result.html.len() > MAX_HTML_SIZE_FOR_MARKDOWN_CHECK {
    // Skip markdown conversion for large HTML to avoid slowdowns.
    result.html.trim().to_string()
  } else if result
    .markdown
    .as_deref()
    .is_some_and(|md| !md.trim().is_empty())
  {
    result
      .markdown
      .as_deref()
      .unwrap_or_default()
      .trim()
      .to_string()
  } else {
    // The original checks the main content and then the full page, whatever the
    // request asked for. A full-page request starts with the full page: that
    // is empty only when both are, and the transformers can reuse it.
    let page_url = if result.url.is_empty() {
      &meta.url
    } else {
      &result.url
    };
    let convert = |only_main_content: bool| {
      let options = ScrapeOptions {
        only_main_content,
        ..ScrapeOptions::default()
      };
      meta.cleaned_page(|page| {
        let mode = transform::MisfireFallbackMode::from_env();
        let cleaned = page
          .clean(&result.html, page_url, &options, mode)
          .unwrap_or_default();
        page.markdown(&cleaned)
      })
    };
    let markdown = convert(meta.options.only_main_content);
    if markdown.trim().is_empty() && meta.options.only_main_content {
      convert(false)
    } else {
      markdown
    }
  };

  let is_long_enough = !check_markdown.trim().is_empty();
  let is_good_status = (200..300).contains(&result.status_code) || result.status_code == 304;
  let has_no_page_error = result.error.is_none();
  let allows_empty_content = allow_empty_content && is_good_status && has_no_page_error;

  // A proxy-blocked response on `auto` asks for the stealth retry.
  if matches!(result.status_code, 401 | 403 | 429)
    && meta.options.proxy == firecrawl_types::options::ProxyMode::Auto
    && !meta.feature_flags.contains(&FeatureFlag::StealthProxy)
  {
    return Err(ScrapeFailure::AddFeature {
      feature_flags: vec![FeatureFlag::StealthProxy.as_str().to_string()],
    });
  }

  let is_network_only = meta.options.has_format("network")
    && !meta.needs_markdown
    && meta
      .options
      .formats
      .iter()
      .all(|format| format.kind() == "network");
  let has_required_output = if raw_only {
    result.raw_base64.is_some()
  } else if is_network_only {
    result.network.is_some()
  } else if meta.options.has_format("network") {
    result.network.is_some()
      && (meta.options.formats.len() == 1 || is_long_enough || !is_good_status)
  } else if meta.options.has_format("rawBase64") {
    result.raw_base64.is_some()
      && (allows_empty_content || is_long_enough || !is_good_status || result.status_code == 204)
  } else {
    allows_empty_content || is_long_enough || !is_good_status
  };

  if has_required_output {
    Ok(())
  } else {
    Err(ScrapeFailure::EngineUnsuccessful {
      engine: engine.to_string(),
    })
  }
}

fn forced_engine_count(internal: &InternalOptions) -> usize {
  internal
    .force_engine
    .len()
    .saturating_add(internal.extra_force_engines.len())
}

/// The full scrape pipeline: retry loop around the waterfall, then
/// transformers. Returns the finished document.
pub async fn scrape_url(meta: Arc<ScrapeMeta>, config: &Config) -> Result<Document, ScrapeFailure> {
  let mut meta = meta;
  let mut tracker = RetryTracker::default();
  meta_context::bind_scrape_meta(&meta);

  // `scrape.start`: a trusted hook may adjust the URL, options, feature flags
  // or robots override, or veto the scrape before any work happens.
  if let Some(hooks) = hooks::get() {
    let plan = hooks::ScrapeStartPlan {
      url: None,
      unnormalized_source_url: meta.internal.unnormalized_source_url.clone(),
      options: meta.options.clone(),
      features: meta.feature_flags.clone(),
      needs_markdown: meta.needs_markdown,
      check_robots: meta.internal.check_robots,
    };
    let plan = hooks::call_start(hooks.as_ref(), plan, &meta).await?;
    let meta_mut = Arc::make_mut(&mut meta);
    if let Some(url) = plan.url
      && url != meta_mut.url
    {
      meta_mut.rewritten_url = meta::rewrite_url(&url);
      meta_mut.url = url;
    }
    if let Some(source) = plan.unnormalized_source_url {
      meta_mut.internal.unnormalized_source_url = Some(source);
    }
    if let Some(check_robots) = plan.check_robots {
      meta_mut.internal.check_robots = Some(check_robots);
    }
    meta_mut.options = plan.options;
    meta_mut.feature_flags = plan.features;
    meta_mut.needs_markdown = plan.needs_markdown;
    if meta_mut.internal.zero_data_retention_active() {
      // Hooks cannot re-enable insecure TLS under ZDR (upstream index.ts
      // lines 1518-1530).
      meta_mut.options.skip_tls_verification = false;
      meta_mut
        .feature_flags
        .remove(&FeatureFlag::SkipTlsVerification);
    }
    meta_context::bind_scrape_meta(&meta);
  }

  // `/v2/parse` uploads run the in-memory pipeline instead of the URL
  // waterfall: the bytes a request already carried cannot hit robots.txt or
  // any network fetch, exactly like the original's prefetched meta.
  if let Some(file) = meta.internal.uploaded_file.clone() {
    return scrape_uploaded(&meta, file, config).await;
  }

  // The per-scrape robots.txt check runs before the engine waterfall, like
  // the `shouldCheckRobots` block of scrapeURL (index.ts lines ~1542-1645):
  // opt-in via `internal.check_robots`, `/robots.txt` itself exempt, fetch
  // failures fail open, and a disallow denies with `CrawlDenialError`.
  if robots::should_check_robots(&meta.internal) {
    robots::enforce_robots(&meta).await?;
  }

  loop {
    let winner = match scrape_url_loop(Arc::clone(&meta), config).await {
      Ok(success) => success,
      Err(failure) => {
        let scalar_pin = forced_engine_count(&meta.internal) == 1;
        // Feature toggles restart the waterfall with adjusted flags. A
        // scalar force-engine pin (`forceEngine: "pdf"`) blocks toggling,
        // while an unset or array-valued list allows it, like the original.
        match &failure {
          ScrapeFailure::AddFeature { feature_flags } if !scalar_pin => {
            tracker.record(
              config,
              firecrawl_types::error::ScrapeRetryLimitReason::FeatureToggle,
              &failure,
            )?;
            let meta_mut = Arc::make_mut(&mut meta);
            apply_handoff_flags(
              &mut meta_mut.feature_flags,
              feature_flags
                .iter()
                .filter_map(|name| parse_feature_flag(name)),
            );
            tracing::debug!(?feature_flags, "More feature flags requested by scraper");
            meta_context::bind_scrape_meta(&meta);
            continue;
          }
          ScrapeFailure::RemoveFeature { feature_flags } if !scalar_pin => {
            tracker.record(
              config,
              firecrawl_types::error::ScrapeRetryLimitReason::FeatureRemoval,
              &failure,
            )?;
            let meta_mut = Arc::make_mut(&mut meta);
            for flag in feature_flags {
              if let Some(flag) = parse_feature_flag(flag) {
                meta_mut.feature_flags.remove(&flag);
              }
            }
            meta_context::bind_scrape_meta(&meta);
            continue;
          }
          // The file engines found an anti-bot wall instead of the file:
          // clear the flag so the browser engine fetches the URL on the next
          // round, bounded by the shared prefetch budget.
          ScrapeFailure::PdfAntibot if meta.internal.force_engine.is_empty() => {
            tracker.record(
              config,
              firecrawl_types::error::ScrapeRetryLimitReason::PdfAntibot,
              &failure,
            )?;
            tracing::debug!("PDF was blocked by anti-bot, deferring to the browser engine");
            Arc::make_mut(&mut meta)
              .feature_flags
              .remove(&FeatureFlag::Pdf);
            meta_context::bind_scrape_meta(&meta);
            continue;
          }
          ScrapeFailure::PdfFetchProxy if meta.internal.force_engine.is_empty() => {
            tracker.record(
              config,
              firecrawl_types::error::ScrapeRetryLimitReason::PdfFetchProxy,
              &failure,
            )?;
            tracing::debug!(
              "PDF direct download failed at the proxy, deferring to the browser engine"
            );
            Arc::make_mut(&mut meta)
              .feature_flags
              .remove(&FeatureFlag::Pdf);
            meta_context::bind_scrape_meta(&meta);
            continue;
          }
          ScrapeFailure::DocumentAntibot if meta.internal.force_engine.is_empty() => {
            tracker.record(
              config,
              firecrawl_types::error::ScrapeRetryLimitReason::DocumentAntibot,
              &failure,
            )?;
            tracing::debug!("Document was blocked by anti-bot, deferring to the browser engine");
            Arc::make_mut(&mut meta)
              .feature_flags
              .remove(&FeatureFlag::Document);
            meta_context::bind_scrape_meta(&meta);
            continue;
          }
          ScrapeFailure::DocumentFetchProxy if meta.internal.force_engine.is_empty() => {
            tracker.record(
              config,
              firecrawl_types::error::ScrapeRetryLimitReason::DocumentFetchProxy,
              &failure,
            )?;
            tracing::debug!(
              "Document direct download failed at the proxy, deferring to the browser engine"
            );
            Arc::make_mut(&mut meta)
              .feature_flags
              .remove(&FeatureFlag::Document);
            meta_context::bind_scrape_meta(&meta);
            continue;
          }
          _ => return Err(failure),
        }
      }
    };

    return finish_with_winner(&meta, config, winner).await;
  }
}

/// Assembles the base document from the waterfall winner and runs the
/// transformer stack, like scrapeURLLoop's tail.
fn finish_with_winner<'a>(
  meta: &'a ScrapeMeta,
  config: &'a Config,
  winner: WaterfallSuccess,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Document, ScrapeFailure>> + Send + 'a>>
{
  Box::pin(async move {
    meta.set_winner_engine(winner.winner_engine.clone());
    // Assemble the base document, like scrapeURLLoop's tail.
    let mut metadata = DocumentMetadata::from_engine(
      meta
        .internal
        .unnormalized_source_url
        .as_deref()
        .unwrap_or(&meta.url),
      &winner.result.url,
      winner.result.status_code,
    );
    metadata.content_type = winner.result.content_type.clone();
    metadata.error = winner.result.error.clone();
    if winner.cache_engine_attempted {
      if let Some(created_at) = winner.cache_info.as_ref() {
        metadata.cache_state = Some(CacheState::Hit);
        metadata.cached_at = Some(created_at.clone());
      } else {
        metadata.cache_state = Some(CacheState::Miss);
      }
    }
    if let Some(etag) = winner.result.etag {
      metadata.etag = Some(etag);
    }
    if let Some(pdf) = winner.result.pdf_metadata.as_ref() {
      metadata.num_pages = pdf.num_pages.map(|p| p.max(0) as u32);
      metadata.total_pages = pdf.total_pages.map(|p| p.max(0) as u32);
      metadata.title = pdf.title.clone();
    }

    let mut document = Document {
      markdown: winner.result.markdown.clone(),
      raw_html: Some(winner.result.html.clone()),
      raw_base64: winner.result.raw_base64.clone(),
      network: winner.result.network,
      screenshot: winner.result.screenshot.clone(),
      actions: winner.result.actions.clone(),
      metadata,
      ..Document::default()
    };

    if !winner.unsupported_features.is_empty() {
      let warning = format!(
        "The engine used does not support the following features: {} -- your scrape may be partial.",
        winner
          .unsupported_features
          .iter()
          .map(|flag| flag.as_str())
          .collect::<Vec<_>>()
          .join(", ")
      );
      document.warning = Some(
        document
          .warning
          .as_ref()
          .map(|existing| format!("{existing} {warning}"))
          .unwrap_or(warning),
      );
    }

    transformers::execute_transformers(meta, config, document).await
  })
}

/// File engine handoffs supersede an extension-derived file type. Keep
/// unrelated rendering flags even when the origin mislabelled the file.
fn apply_handoff_flags(
  current: &mut std::collections::BTreeSet<FeatureFlag>,
  added: impl Iterator<Item = FeatureFlag>,
) {
  let flags: Vec<_> = added.collect();
  if flags.iter().any(|flag| flag.is_file_flag()) {
    current.retain(|flag| !flag.is_file_flag());
  }
  current.extend(flags);
}

fn parse_feature_flag(name: &str) -> Option<FeatureFlag> {
  FeatureFlag::ALL_FLAGS
    .iter()
    .copied()
    .find(|flag| flag.as_str() == name)
}

// ---------------------------------------------------------------------------
// Uploaded-file pipeline (/v2/parse), ported from the `uploadedFile` block of
// `buildMetaObject` in `apps/api/src/scraper/scrapeURL/index.ts` plus the
// prefetch branches of the pdf, document and fetch engines
// (`engines/{pdf,document,fetch}/index.ts`).
//
// The original writes the uploaded bytes to a temp file and hands the meta an
// engine-specific prefetch; the forced engine then parses the prefetch
// instead of downloading. This port runs the same classification and feeds
// the bytes straight into the matching engine path â€” pdf still goes through
// a temp file (the vendored pdf-inspector pipeline reads paths), while
// documents (whose engine reads the temp file back into a buffer anyway)
// and html (whose prefetch carries the body buffer) skip the round trip.
// ---------------------------------------------------------------------------

/// `path.extname` (POSIX): the extension of the final path segment,
/// including the dot; empty when the segment has no dot or only a leading
/// one (`path.extname(".bashrc") === ""`).
fn uploaded_extname(filename: &str) -> &str {
  let base_start = filename
    .rfind('/')
    .map(|index| index.saturating_add(1))
    .unwrap_or(0);
  let base = filename.get(base_start..).unwrap_or_default();
  match base.rfind('.') {
    Some(0) | None => "",
    Some(dot_index) => base.get(dot_index..).unwrap_or_default(),
  }
}

/// `isPdfUpload` from `scrapeURL/index.ts`.
fn is_pdf_upload(filename: &str, content_type: Option<&str>) -> bool {
  if uploaded_extname(filename) == ".pdf" {
    return true;
  }
  let normalized = content_type.unwrap_or_default().to_ascii_lowercase();
  normalized == "application/pdf" || normalized.starts_with("application/pdf;")
}

/// `isDocumentUpload`: a known document extension (set membership via the
/// content-type table's reverse mapping) or a document content type.
fn is_document_upload(filename: &str, content_type: Option<&str>) -> bool {
  let ext = uploaded_extname(filename);
  document_content_type_from_extension(ext).is_some()
    || document_extension_from_content_type(content_type).is_some()
}

/// `isImageUpload`: the image extension set (the content-type table's values
/// plus its aliases â€” exactly what the reverse mapping resolves) or an
/// image content type.
fn is_image_upload(filename: &str, content_type: Option<&str>) -> bool {
  let ext = uploaded_extname(filename);
  image_content_type_from_extension(ext).is_some()
    || image_extension_from_content_type(content_type).is_some()
}

/// `isHtmlUpload`: the `HTML_EXTENSIONS` set of `scrapeURL/index.ts` or a
/// content type containing `text/html` / `application/xhtml+xml`.
fn is_html_upload(filename: &str, content_type: Option<&str>) -> bool {
  const HTML_EXTENSIONS: [&str; 3] = [".html", ".htm", ".xhtml"];
  if HTML_EXTENSIONS.contains(&uploaded_extname(filename)) {
    return true;
  }
  let normalized = content_type.unwrap_or_default().to_ascii_lowercase();
  normalized.contains("text/html") || normalized.contains("application/xhtml+xml")
}

/// The `uploadedFile` classification of `buildMetaObject`, in its exact
/// pdf â†’ document â†’ image â†’ html precedence. `None` means the original threw
/// `UnsupportedFileError`.
fn classify_uploaded_file(filename: &str, content_type: Option<&str>) -> Option<UploadedFileKind> {
  let filename = filename.to_ascii_lowercase();
  let filename = filename.as_str();
  if is_pdf_upload(filename, content_type) {
    return Some(UploadedFileKind::Pdf);
  }
  if is_document_upload(filename, content_type) {
    return Some(UploadedFileKind::Document);
  }
  if is_image_upload(filename, content_type) {
    return Some(UploadedFileKind::Image);
  }
  if is_html_upload(filename, content_type) {
    return Some(UploadedFileKind::Html);
  }
  None
}

/// The `UnsupportedFileError` reason the original constructed:
/// `contentType || path.extname(filename) || "unknown"`.
fn unsupported_upload_reason(file: &UploadedFile) -> String {
  file
    .content_type
    .clone()
    .filter(|content_type| !content_type.is_empty())
    .unwrap_or_else(|| {
      let ext = uploaded_extname(&file.filename);
      if ext.is_empty() {
        "unknown".to_string()
      } else {
        ext.to_string()
      }
    })
}

/// The engine a classification maps to, mirroring how the parse controller's
/// `getParseForceEngine` pins exactly one engine and the prefetch decides
/// which engine can consume the bytes. Image uploads have no engine in this
/// port (image OCR is the cloud-only FirePDF capability; the parse endpoint
/// already refuses them), so they land on the `UnsupportedFileError` the
/// original's engine-less waterfall would effectively produce.
fn uploaded_file_engine(
  kind: UploadedFileKind,
  file: &UploadedFile,
  image_ocr_enabled: bool,
) -> Result<Engine, ScrapeFailure> {
  match kind {
    UploadedFileKind::Pdf => Ok(Engine::Pdf),
    UploadedFileKind::Document => Ok(Engine::Document),
    UploadedFileKind::Html => Ok(Engine::Fetch),
    UploadedFileKind::Image if image_ocr_enabled => Ok(Engine::Image),
    UploadedFileKind::Image => {
      tracing::warn!(
        filename = %file.filename,
        "Uploaded image has no OCR engine in this deployment; refusing like an unsupported file"
      );
      Err(ScrapeFailure::unsupported_file(&unsupported_upload_reason(
        file,
      )))
    }
  }
}

/// `writeUploadedFileToTemp` from `scrapeURL/index.ts`: a uniquely named temp
/// file under the system temp dir, keeping the upload's extension (or the
/// fallback the calling branch chose).
async fn write_uploaded_file_to_temp(
  filename: &str,
  data: &[u8],
  fallback_extension: &str,
) -> Result<String, ScrapeFailure> {
  let ext = uploaded_extname(filename);
  let safe_ext = if ext.is_empty() {
    fallback_extension
  } else {
    ext
  };
  let path = std::env::temp_dir().join(format!("parse-upload-{}{safe_ext}", uuid::Uuid::new_v4()));
  tokio::fs::write(&path, data)
    .await
    .map_err(|error| ScrapeFailure::Unknown {
      inner: format!("Failed to write the uploaded file to a temporary file: {error}"),
    })?;
  path
    .into_os_string()
    .into_string()
    .map_err(|_| ScrapeFailure::Unknown {
      inner: "the temporary directory path is not valid UTF-8".to_string(),
    })
}

/// The pdf engine's prefetch branch (`scrapePDF` with `meta.pdfPrefetch`):
/// unparsed requests base64 the bytes; parsed requests sniff, detect and
/// extract them through the vendored pipeline via a temp file.
async fn scrape_uploaded_pdf(
  meta: &ScrapeMeta,
  file: &UploadedFile,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  let parsers = meta.options.parsers.as_deref();
  let should_parse = pdf::should_parse_pdf(parsers);
  let max_pages = pdf::pdf_max_pages(parsers);
  let mode = pdf::pdf_mode(parsers);

  if !should_parse {
    // The unparsed prefetch branch: the staged file comes back base64-
    // encoded in both html and markdown, capped at the download limit.
    if file.data.len() as u64 > PDF_DOWNLOAD_MAX_FILE_SIZE {
      return Err(ScrapeFailure::unsupported_file(&file_size_limit_reason(
        PDF_DOWNLOAD_MAX_FILE_SIZE,
      )));
    }
    let content = base64::engine::general_purpose::STANDARD.encode(&file.data);
    return Ok(EngineScrapeResult {
      url: meta.url.clone(),
      html: content.clone(),
      markdown: Some(content),
      status_code: 200,
      content_type: Some("application/pdf".to_string()),
      proxy_used: ProxyUsed::Basic,
      ..EngineScrapeResult::default()
    });
  }

  // Header sniff on the bytes (the original reads the first kilobyte of the
  // temp file â€” the same bytes). With a prefetch present, a body that is not
  // a PDF reports `PDFPrefetchFailed`, not the anti-bot classification.
  if !is_pdf_buffer(&file.data) {
    return Err(ScrapeFailure::PdfPrefetchFailed);
  }

  let temp = pdf::TempPdf(write_uploaded_file_to_temp(&file.filename, &file.data, ".pdf").await?);
  let (markdown, pdf_metadata, source_text) =
    pdf::extract_pdf_path(meta, &temp.0, max_pages, mode).await?;
  Ok(EngineScrapeResult {
    url: meta.url.clone(),
    html: pdf::pdf_html(markdown.as_deref(), source_text),
    markdown,
    status_code: 200,
    content_type: Some("application/pdf".to_string()),
    proxy_used: ProxyUsed::Basic,
    pdf_metadata: Some(pdf_metadata),
    ..EngineScrapeResult::default()
  })
}

/// The document engine's prefetch branch (`scrapeDocument` with
/// `meta.documentPrefetch`): the bytes convert via anydoc with the extension
/// hint the prefetch's content-type chain provides.
async fn scrape_uploaded_document(
  meta: &ScrapeMeta,
  file: &UploadedFile,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  // buildMetaObject's prefetch content-type chain: the declared type, else
  // the type of the filename's extension (when it is a known document
  // extension), else the docx default.
  let ext = uploaded_extname(&file.filename);
  let fallback_extension = if !ext.is_empty() && document_content_type_from_extension(ext).is_some()
  {
    ext
  } else {
    ".docx"
  };
  let content_type = file
    .content_type
    .clone()
    .or_else(|| document_content_type_from_extension(fallback_extension).map(str::to_string))
    .or_else(|| {
      Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document".to_string())
    });

  // The engine's hint: the prefetch content type, else the extension the
  // synthetic URL's path implies.
  let extension = document_extension_from_content_type(content_type.as_deref()).or_else(|| {
    let path = url::Url::parse(&meta.url)
      .ok()
      .map(|parsed| parsed.path().to_ascii_lowercase())
      .unwrap_or_default();
    document_extension_from_url_path(&path)
  });
  let hint = extension.map(str::to_string);

  let bytes = file.data.clone();
  let markdown = match tokio::task::spawn_blocking(move || {
    firecrawl_core::parsers::document::convert_document_bytes_to_markdown(&bytes, hint)
  })
  .await
  {
    Ok(Ok(markdown)) => markdown,
    Ok(Err(error)) => return Err(ScrapeFailure::Unknown { inner: error }),
    Err(join_error) => {
      return Err(ScrapeFailure::Unknown {
        inner: format!("document conversion task failed: {join_error}"),
      });
    }
  };

  Ok(EngineScrapeResult {
    url: meta.url.clone(),
    html: md_html::markdown_to_html(&markdown),
    markdown: Some(markdown),
    status_code: 200,
    content_type,
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  })
}

/// The fetch engine's prefetch branch (`scrapeURLWithFetch` with
/// `meta.fetchPrefetch`): decode the body buffer and report it as the
/// response, still running the specialty content-type classification.
async fn scrape_uploaded_html(
  meta: &ScrapeMeta,
  file: &UploadedFile,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  // buildMetaObject's fetchPrefetch content type: the declared type or the
  // utf-8 html default.
  let content_type = file
    .content_type
    .clone()
    .unwrap_or_else(|| "text/html; charset=utf-8".to_string());
  let decoded = fetch::decode_html_buffer(&file.data, Some(&content_type));
  fetch::specialty_scrape_check(Some(&content_type))?;
  Ok(EngineScrapeResult {
    url: meta.url.clone(),
    html: decoded.text,
    status_code: 200,
    content_type: Some(content_type),
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  })
}

/// Runs the engine one classification mandates on the uploaded bytes.
async fn run_uploaded_engine(
  meta: &ScrapeMeta,
  file: &UploadedFile,
  kind: UploadedFileKind,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  match kind {
    UploadedFileKind::Pdf => scrape_uploaded_pdf(meta, file).await,
    UploadedFileKind::Document => scrape_uploaded_document(meta, file).await,
    UploadedFileKind::Html => scrape_uploaded_html(meta, file).await,
    UploadedFileKind::Image => {
      image::recognize_image(meta, meta.url.clone(), 200, &file.data).await
    }
  }
}

/// The `/v2/parse` scrape: classify the uploaded bytes, run the matching
/// engine path under the request's timeout, then the success-factor check
/// and the shared document/transformer tail â€” the single-forced-engine
/// waterfall the original's prefetched meta effectively runs.
async fn scrape_uploaded(
  meta: &ScrapeMeta,
  file: UploadedFile,
  config: &Config,
) -> Result<Document, ScrapeFailure> {
  let kind = match classify_uploaded_file(&file.filename, file.content_type.as_deref()) {
    Some(kind) => kind,
    None => {
      return Err(ScrapeFailure::unsupported_file(&unsupported_upload_reason(
        &file,
      )));
    }
  };
  let engine = uploaded_file_engine(kind, &file, config.image_ocr_enabled)?;

  // The unsupported-feature warning the waterfall winner would carry: the
  // requested flags this engine cannot serve.
  let unsupported_features: BTreeSet<FeatureFlag> = meta
    .feature_flags
    .iter()
    .copied()
    .filter(|flag| !engine.supports(*flag))
    .collect();

  // The waterfall's deadline: the request timeout or the 5-minute default.
  let timeout = meta
    .options
    .timeout
    .map(Duration::from_millis)
    .unwrap_or(DEFAULT_SCRAPE_TIMEOUT);
  // This engine is the whole waterfall: when it finds nothing (a scanned PDF
  // has no text), every engine has failed.
  let nothing_found = |failure| match failure {
    ScrapeFailure::EngineUnsuccessful { engine } => {
      ScrapeFailure::NoEnginesLeft { engines: engine }
    }
    other => other,
  };
  let result = match tokio::time::timeout(timeout, run_uploaded_engine(meta, &file, kind)).await {
    Ok(result) => result.map_err(nothing_found)?,
    Err(_elapsed) => return Err(ScrapeFailure::Timeout { processing: None }),
  };

  check_success_factors(meta, engine, &result).map_err(nothing_found)?;
  let winner = WaterfallSuccess {
    unsupported_features,
    result,
    winner_engine: engine.as_str().to_string(),
    cache_info: None,
    cache_engine_attempted: false,
  };
  finish_with_winner(meta, config, winner).await
}

/// Runs one scrape end-to-end, building the meta internally — the library
/// entry point used by the server and the CLI.
pub async fn scrape(
  id: String,
  url: String,
  options: ScrapeOptions,
  internal: InternalOptions,
  config: &Config,
) -> Result<Document, ScrapeFailure> {
  let timeout = options.timeout;
  let meta = ScrapeMeta::new_with_config(id, url, options, internal, config);
  let meta = Arc::new(meta);
  meta_context::bind_scrape_meta(&meta);
  let scraping = Box::pin(scrape_url(Arc::clone(&meta), config));
  // The request's timeout covers the whole pipeline, retries and AI steps
  // included. The engines' own deadline fires first when they are to blame,
  // because it can say more about why.
  let result = match timeout {
    Some(timeout) => {
      let limit = Duration::from_millis(timeout).saturating_add(PIPELINE_TIMEOUT_GRACE);
      tokio::time::timeout(limit, scraping)
        .await
        .unwrap_or(Err(ScrapeFailure::Timeout { processing: None }))
    }
    None => scraping.await,
  };
  if let Some(hooks) = hooks::get() {
    hooks::notify(hooks.as_ref(), &meta, &result).await;
  }
  result
}

const PIPELINE_TIMEOUT_GRACE: Duration = Duration::from_millis(250);

#[cfg(test)]
mod tests {
  use super::*;
  use firecrawl_types::options::Format;

  fn meta(options: ScrapeOptions) -> ScrapeMeta {
    ScrapeMeta::new(
      "test".to_string(),
      "https://example.com".to_string(),
      options,
      InternalOptions::default(),
    )
  }

  #[test]
  fn file_handoff_replaces_only_conflicting_parser_flags() {
    use FeatureFlag::*;
    let mut flags = std::collections::BTreeSet::from([Pdf, WaitFor, Location]);
    super::apply_handoff_flags(&mut flags, [Document, Mobile].into_iter());
    assert_eq!(
      flags,
      [Document, WaitFor, Location, Mobile].into_iter().collect()
    );
    super::apply_handoff_flags(&mut flags, [Screenshot].into_iter());
    assert!(flags.contains(&Document));
    super::apply_handoff_flags(&mut flags, [Image, Pdf].into_iter());
    assert!(!flags.contains(&Document));
    assert!(flags.contains(&Image) && flags.contains(&Pdf));
  }

  #[test]
  fn native_markdown_passes_the_success_check() {
    // A PDF/document engine result with natively-set markdown and no HTML
    // must pass, like the original's checkMarkdown = engineResult.markdown.
    let meta = meta(ScrapeOptions::default());
    let result = EngineScrapeResult {
      markdown: Some("# Title\n\nContent".to_string()),
      html: String::new(),
      status_code: 200,
      ..EngineScrapeResult::default()
    };
    assert!(check_success_factors(&meta, Engine::Pdf, &result).is_ok());
  }

  #[test]
  fn empty_html_without_markdown_declines() {
    let meta = meta(ScrapeOptions::default());
    let result = EngineScrapeResult {
      html: String::new(),
      status_code: 200,
      ..EngineScrapeResult::default()
    };
    assert!(matches!(
      check_success_factors(&meta, Engine::Fetch, &result),
      Err(ScrapeFailure::EngineUnsuccessful { engine }) if engine == "fetch"
    ));
  }

  #[test]
  fn bad_status_or_raw_base64_pass_without_content() {
    let base_meta = meta(ScrapeOptions::default());
    let bad_status = EngineScrapeResult {
      html: String::new(),
      status_code: 404,
      ..EngineScrapeResult::default()
    };
    assert!(check_success_factors(&base_meta, Engine::Fetch, &bad_status).is_ok());

    let raw_meta = meta(ScrapeOptions {
      formats: vec![Format::RawBase64],
      ..ScrapeOptions::default()
    });
    let result = EngineScrapeResult {
      raw_base64: Some("aGVsbG8".to_string()),
      html: String::new(),
      status_code: 200,
      ..EngineScrapeResult::default()
    };
    assert!(check_success_factors(&raw_meta, Engine::Fetch, &result).is_ok());
  }

  #[test]
  fn combined_raw_requires_original_bytes_and_usable_content() {
    let request = meta(ScrapeOptions {
      formats: vec![Format::RawBase64, Format::markdown()],
      ..ScrapeOptions::default()
    });
    let mut page = EngineScrapeResult {
      markdown: Some("Text".into()),
      status_code: 200,
      ..EngineScrapeResult::default()
    };
    assert!(check_success_factors(&request, Engine::Playwright, &page).is_err());
    page.raw_base64 = Some("VGV4dA==".into());
    assert!(check_success_factors(&request, Engine::Fetch, &page).is_ok());
    page.markdown = None;
    assert!(check_success_factors(&request, Engine::Fetch, &page).is_err());
    page.status_code = 204;
    assert!(check_success_factors(&request, Engine::Fetch, &page).is_ok());
    page.raw_base64 = None;
    assert!(check_success_factors(&request, Engine::Fetch, &page).is_err());
  }

  #[test]
  fn proxy_blocked_statuses_ask_for_stealth() {
    // Proxy defaults to `auto`, so 401/403/429 request the stealth flag.
    let meta = meta(ScrapeOptions::default());
    let result = EngineScrapeResult {
      html: String::new(),
      status_code: 403,
      ..EngineScrapeResult::default()
    };
    assert!(matches!(
      check_success_factors(&meta, Engine::Fetch, &result),
      Err(ScrapeFailure::AddFeature { feature_flags }) if feature_flags == ["stealthProxy"]
    ));
  }

  #[test]
  fn derived_markdown_makes_the_check_pass() {
    let meta = meta(ScrapeOptions::default());
    let result = EngineScrapeResult {
      html: "<html><body><main><p>Real content here</p></main></body></html>".to_string(),
      status_code: 200,
      ..EngineScrapeResult::default()
    };
    assert!(check_success_factors(&meta, Engine::Fetch, &result).is_ok());
  }

  #[test]
  fn prefetch_limits_default_like_the_original() {
    let config = firecrawl_types::Config::from_env();
    assert_eq!(config.scrape_max_pdf_prefetches, 2);
    assert_eq!(config.scrape_max_document_prefetches, 2);
  }

  #[test]
  fn feature_toggle_budget_ends_the_retry_loop() {
    let config = Config {
      scrape_max_attempts: 6,
      scrape_max_feature_toggles: 2,
      ..Config::from_env()
    };
    let mut tracker = RetryTracker::default();
    let failure = ScrapeFailure::AddFeature {
      feature_flags: vec!["pdf".to_string()],
    };
    for _ in 0..config.scrape_max_feature_toggles {
      assert!(
        tracker
          .record(
            &config,
            firecrawl_types::error::ScrapeRetryLimitReason::FeatureToggle,
            &failure
          )
          .is_ok()
      );
    }
    assert!(matches!(
      tracker.record(
        &config,
        firecrawl_types::error::ScrapeRetryLimitReason::FeatureToggle,
        &failure
      ),
      Err(ScrapeFailure::ScrapeRetryLimit { .. })
    ));
  }

  // ---- uploaded-file classification (buildMetaObject) ---------------------

  fn uploaded(
    filename: &str,
    content_type: Option<&str>,
    kind: UploadedFileKind,
    data: &[u8],
  ) -> UploadedFile {
    UploadedFile {
      filename: filename.to_string(),
      content_type: content_type.map(str::to_string),
      kind,
      data: data.to_vec(),
    }
  }

  #[test]
  fn extname_matches_node_path_extname() {
    assert_eq!(uploaded_extname("a.pdf"), ".pdf");
    assert_eq!(uploaded_extname("archive.tar.gz"), ".gz");
    assert_eq!(uploaded_extname("dir/file.docx"), ".docx");
    assert_eq!(uploaded_extname("plainfile"), "");
    assert_eq!(uploaded_extname(".bashrc"), "");
    assert_eq!(uploaded_extname("a/.hidden"), "");
  }

  #[test]
  fn classification_follows_the_pdf_document_image_html_precedence() {
    // pdf by extension and by content type (with parameters)
    assert_eq!(
      classify_uploaded_file("doc.pdf", None),
      Some(UploadedFileKind::Pdf)
    );
    assert_eq!(
      classify_uploaded_file("doc.bin", Some("application/pdf; charset=utf-8")),
      Some(UploadedFileKind::Pdf)
    );
    // pdf outranks a document content type on the same file
    assert_eq!(
      classify_uploaded_file("doc.pdf", Some("application/msword")),
      Some(UploadedFileKind::Pdf)
    );

    // document by extension and by content type
    assert_eq!(
      classify_uploaded_file("notes.docx", None),
      Some(UploadedFileKind::Document)
    );
    assert_eq!(
      classify_uploaded_file("notes", Some("application/msword")),
      Some(UploadedFileKind::Document)
    );
    // document outranks html
    assert_eq!(
      classify_uploaded_file("notes.docx", Some("text/html")),
      Some(UploadedFileKind::Document)
    );

    // image by extension or content type
    assert_eq!(
      classify_uploaded_file("scan.jpeg", None),
      Some(UploadedFileKind::Image)
    );
    assert_eq!(
      classify_uploaded_file("scan", Some("image/png")),
      Some(UploadedFileKind::Image)
    );

    // html by extension or embedded content type
    assert_eq!(
      classify_uploaded_file("page.htm", None),
      Some(UploadedFileKind::Html)
    );
    assert_eq!(
      classify_uploaded_file("page", Some("application/xhtml+xml")),
      Some(UploadedFileKind::Html)
    );

    // everything else is unsupported
    assert_eq!(classify_uploaded_file("movie.mp4", None), None);
    assert_eq!(classify_uploaded_file("noext", None), None);
  }

  #[test]
  fn unsupported_reason_prefers_content_type_then_extension() {
    assert_eq!(
      unsupported_upload_reason(&uploaded(
        "a.zip",
        Some("application/zip"),
        UploadedFileKind::Html,
        b""
      )),
      "application/zip"
    );
    assert_eq!(
      unsupported_upload_reason(&uploaded("a.zip", None, UploadedFileKind::Html, b"")),
      ".zip"
    );
    assert_eq!(
      unsupported_upload_reason(&uploaded("noext", None, UploadedFileKind::Html, b"")),
      "unknown"
    );
    // An empty content type falls through like a falsy JS string.
    assert_eq!(
      unsupported_upload_reason(&uploaded("a.zip", Some(""), UploadedFileKind::Html, b"")),
      ".zip"
    );
  }

  #[test]
  fn image_uploads_have_no_engine_in_this_port() {
    let file = uploaded("scan.png", None, UploadedFileKind::Image, b"");
    assert_eq!(
      uploaded_file_engine(UploadedFileKind::Image, &file, true).ok(),
      Some(Engine::Image)
    );
    let failure = match uploaded_file_engine(UploadedFileKind::Image, &file, false) {
      Err(failure) => failure,
      Ok(_) => panic!("image uploads must be refused"),
    };
    assert!(matches!(failure, ScrapeFailure::UnsupportedFile { .. }));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_UNSUPPORTED_FILE_ERROR")
    );
  }

  #[tokio::test]
  async fn an_html_upload_scrapes_end_to_end_without_network() {
    let internal = InternalOptions {
      team_id: "bypass".to_string(),
      is_parse: true,
      unnormalized_source_url: Some("page.html".to_string()),
      uploaded_file: Some(uploaded(
        "page.html",
        Some("text/html; charset=utf-8"),
        UploadedFileKind::Html,
        b"<html><body><main><h1>Hello upload</h1><p>Content</p></main></body></html>",
      )),
      ..InternalOptions::default()
    };
    let config = Config::from_env();
    let document = scrape(
      "job-1".to_string(),
      "https://parse.firecrawl.dev/uploads/page.html".to_string(),
      ScrapeOptions::default(),
      internal,
      &config,
    )
    .await
    .expect("html upload scrape");
    let markdown = document.markdown.as_deref().unwrap_or_default();
    assert!(markdown.contains("Hello upload"), "markdown: {markdown}");
    // The metadata mirrors the prefetch: the synthetic URL as `url`, the
    // upload's file name as `sourceURL`, the declared content type.
    assert_eq!(
      document.metadata.url.as_deref(),
      Some("https://parse.firecrawl.dev/uploads/page.html")
    );
    assert_eq!(document.metadata.source_url.as_deref(), Some("page.html"));
    assert_eq!(document.metadata.status_code, 200);
    assert_eq!(
      document.metadata.content_type.as_deref(),
      Some("text/html; charset=utf-8")
    );
  }

  #[tokio::test]
  async fn a_non_pdf_body_with_a_pdf_name_reports_prefetch_failed() {
    let internal = InternalOptions {
      is_parse: true,
      force_engine: vec![Engine::Pdf],
      uploaded_file: Some(uploaded(
        "spoof.pdf",
        Some("application/pdf"),
        UploadedFileKind::Pdf,
        b"<html><body>not actually a pdf</body></html>",
      )),
      ..InternalOptions::default()
    };
    let config = Config::from_env();
    let failure = match scrape(
      "job-2".to_string(),
      "https://parse.firecrawl.dev/uploads/spoof.pdf".to_string(),
      ScrapeOptions::default(),
      internal,
      &config,
    )
    .await
    {
      Err(failure) => failure,
      Ok(_) => panic!("a non-PDF body must fail"),
    };
    // With a prefetch present, the original reports PDFPrefetchFailed (not
    // the anti-bot classification).
    assert!(matches!(failure, ScrapeFailure::PdfPrefetchFailed));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_PDF_PREFETCH_FAILED")
    );
  }

  #[tokio::test]
  async fn an_unknown_upload_reports_unsupported_file() {
    let internal = InternalOptions {
      is_parse: true,
      uploaded_file: Some(uploaded(
        "virus.exe",
        Some("application/octet-stream"),
        UploadedFileKind::Html,
        b"MZ",
      )),
      ..InternalOptions::default()
    };
    let config = Config::from_env();
    let failure = match scrape(
      "job-3".to_string(),
      "https://parse.firecrawl.dev/uploads/virus.exe".to_string(),
      ScrapeOptions::default(),
      internal,
      &config,
    )
    .await
    {
      Err(failure) => failure,
      Ok(_) => panic!("an unknown upload must fail"),
    };
    assert!(matches!(failure, ScrapeFailure::UnsupportedFile { .. }));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_UNSUPPORTED_FILE_ERROR")
    );
  }
}
