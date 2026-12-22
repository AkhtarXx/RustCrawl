//! Crawl-start and crawl-finish logic, ported from
//! `apps/api/src/services/worker/scrape-worker.ts`
//! (`processKickoffJob`, `processKickoffSitemapJob`, `addKickoffSitemapJob`,
//! `kickoffGetIndexLinks`) and
//! `apps/api/src/services/worker/crawl-logic.ts` (`finishCrawlSuper`).
//!
//! The original's separate `crawlFinishedQueue` worker role becomes one
//! background sweep per worker process: every second it looks at each active
//! crawl and finishes the ones whose jobs are all done. It holds no queue
//! slot, so running crawls never keep new ones from starting, and it picks
//! its work up from Redis after a restart. Self-host scope: no hooks (the
//! `crawl.kickoff` / `crawl.links` / `crawl.finished` extension hooks are
//! cloud-only, so index links are always empty and no hook events fire) and
//! no billing.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bullmq::types::JobState;
use serde_json::{Value, json};
use url::Url;

use crate::crawl_state::{
  crawl_scope_prefix, registrable_domain, stored_crawler_bool, stored_crawler_number,
};
use crate::scrape_job::{
  ScrapeJobInput, build_crawler, job_error, retryable_error, serialize_plain_error,
};
use crate::webhook::{WebhookEvent, WebhookPayload, spawn_webhook_event};

/// "TEMP: max 20 sitemaps per crawl" from scrape-worker.ts.
const MAX_SITEMAPS_PER_CRAWL: u64 = 20;

/// `resolveJobPriority(kickoffCtx, 15, ...)` — self-host has no limits module,
/// so the base priority is used verbatim.
const KICKOFF_SCRAPE_PRIORITY: i32 = 15;

/// Sitemap-discovered jobs run at priority 21, like the original's sitemap
/// and index-link jobs.
const SITEMAP_JOB_PRIORITY: i32 = 21;

/// How often active crawls are checked for completion.
const CRAWL_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// How many sweeps pass between searches for lost jobs.
const LOST_JOB_CHECK_SWEEPS: u64 = 30;

/// A crawl without progress for this long is abandoned: its jobs and state
/// have expired by then.
const CRAWL_ABANDONED_AFTER_MS: i64 = 24 * 60 * 60 * 1000;

/// `processKickoffJob` — the `crawl_kickoff` / `batch_scrape_kickoff` job
/// names: lock the start URL, enqueue its scrape, fire the started webhook,
/// and enqueue sitemap jobs.
pub(crate) fn process_kickoff_job(
  state: Arc<crate::WorkerState>,
  job_id: String,
  data: Value,
) -> Pin<Box<dyn Future<Output = Result<Value, bullmq::Error>> + Send>> {
  Box::pin(async move {
    let input = ScrapeJobInput::parse(&data)
      .map_err(|err| job_error(serialize_plain_error(&err.to_string())))?;
    let Some(crawl_id) = input.crawl_id.clone() else {
      return Err(job_error(serialize_plain_error(
        "kickoff job is missing crawl_id",
      )));
    };
    tracing::debug!(job_id, ?crawl_id, url = %input.url, "Processing crawl kickoff");

    let outcome = run_kickoff(&state, &input, &crawl_id).await;

    // Both the success and the error path mark the kickoff finished; errors
    // also persist the crawl error, exactly like the original.
    if let Err(message) = &outcome {
      tracing::error!(job_id, ?crawl_id, %message, "An error occurred during crawl setup");
      if let Err(err) = state.redis.set_crawl_error(&crawl_id, message).await {
        tracing::warn!(?err, ?crawl_id, "Failed to persist crawl error");
      }
    }
    if let Err(err) = state.redis.finish_crawl_kickoff(&crawl_id).await {
      tracing::warn!(?err, ?crawl_id, "Failed to mark kickoff finished");
    }

    outcome
      .map(|_| json!({ "success": true }))
      .map_err(|message| job_error(serialize_plain_error(&message)))
  })
}

async fn run_kickoff(
  state: &crate::WorkerState,
  input: &ScrapeJobInput,
  crawl_id: &str,
) -> Result<(), String> {
  let sc = state
    .store
    .get_crawl(crawl_id)
    .await
    .map_err(|err| err.to_string())?
    .ok_or_else(|| "Crawl not found".to_string())?;
  let stored = serde_json::to_value(&sc).map_err(|err| err.to_string())?;
  let ignore_sitemap = stored_crawler_bool(&stored, "ignoreSitemap");

  let team_id = stored
    .get("team_id")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let options_value = stored
    .get("scrapeOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  let internal_value = stored
    .get("internalOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  let is_crawl = stored
    .get("crawlerOptions")
    .map(|value| !value.is_null())
    .unwrap_or(false);

  // Locking the URL... then enqueue the start-URL scrape.
  if !state
    .store
    .lock_url(crawl_id, &sc, &input.url)
    .await
    .map_err(|err| err.to_string())?
  {
    tracing::debug!(?crawl_id, url = %input.url, "Start URL was already locked");
  }
  let kind = if is_crawl {
    "single_urls"
  } else {
    "batch_scrape"
  };
  crate::enqueue_scrape_job(
    state,
    crate::ScrapeJobSpec {
      kind,
      url: &input.url,
      options: &options_value,
      internal: &internal_value,
      team_id: &team_id,
      crawl_id,
      origin: input.origin.as_deref(),
      crawler_options: stored.get("crawlerOptions"),
      is_source: true,
      ctx: stored.get("ctx"),
    },
    KICKOFF_SCRAPE_PRIORITY,
  )
  .await
  .map_err(|err| err.to_string())?;

  // crawl.started — the original gates this on the request's own webhook, so
  // the self-host env-var webhook does not fire started events.
  let webhook = stored.get("webhook").filter(|value| !value.is_null());
  if webhook.is_some() {
    spawn_webhook_event(
      &state.config,
      webhook,
      &team_id,
      crawl_id,
      WebhookPayload {
        event: WebhookEvent::CrawlStarted,
        success: true,
        data: json!([]),
        error: None,
      },
    );
  }

  if !ignore_sitemap {
    let robots_sitemaps = build_crawler(&state.config, &stored, None)
      .map(|crawler| crawler.robots_sitemaps())
      .map_err(|err| err.to_string())?;
    for attempt in sitemap_attempts(&input.url, robots_sitemaps) {
      if let Err(message) =
        add_kickoff_sitemap_job(state, input, crawl_id, &team_id, &stored, &attempt).await
      {
        tracing::warn!(?crawl_id, sitemap = %attempt, %message, "Failed to enqueue sitemap job");
      }
    }
  }

  Ok(())
}

/// The sitemap URLs to try for a start URL, ported from `processKickoffJob`'s
/// attempts list: the ones robots.txt declares, then the scoped-directory,
/// site-root and registrable-domain `sitemap.xml` locations.
fn sitemap_attempts(start_url: &str, robots_sitemaps: Vec<String>) -> Vec<String> {
  if start_url.ends_with(".xml") || start_url.ends_with(".xml.gz") {
    return vec![start_url.to_string()];
  }
  let Ok(parsed) = Url::parse(start_url) else {
    return Vec::new();
  };
  let mut attempts = robots_sitemaps;

  // sitemap.xml in the directory the crawl is scoped to.
  let mut scoped = parsed.clone();
  let scope = crawl_scope_prefix(start_url);
  scoped.set_path(&format!("{scope}sitemap.xml"));
  scoped.set_query(None);
  scoped.set_fragment(None);
  attempts.push(scoped.to_string());

  // Base /sitemap.xml.
  let mut base = parsed.clone();
  base.set_path("/sitemap.xml");
  base.set_query(None);
  base.set_fragment(None);
  attempts.push(base.to_string());

  // Root-domain sitemap.xml, skipped when the host has no registrable domain
  // (IP literals, localhost) — matching the original's guard against
  // `https://null/sitemap.xml`.
  let hostname = parsed.host_str().unwrap_or_default();
  if let Some(domain) = registrable_domain(hostname)
    && domain != hostname
  {
    let mut root = parsed.clone();
    if root.set_host(Some(&domain)).is_ok() {
      root.set_path("/sitemap.xml");
      root.set_query(None);
      root.set_fragment(None);
      attempts.push(root.to_string());
    }
  }

  // `new Set(attempts)` — preserve first-seen order.
  let mut unique: Vec<String> = Vec::new();
  for attempt in attempts {
    if !unique.contains(&attempt) {
      unique.push(attempt);
    }
  }
  unique
}

/// `addKickoffSitemapJob`: caps sitemaps per crawl, locks each sitemap URL,
/// enqueues the `sitemap` job and records it in `sitemap_jobs`.
async fn add_kickoff_sitemap_job(
  state: &crate::WorkerState,
  input: &ScrapeJobInput,
  crawl_id: &str,
  team_id: &str,
  stored: &Value,
  sitemap_url: &str,
) -> Result<(), String> {
  let count = state
    .redis
    .sitemaps_count(crawl_id)
    .await
    .map_err(|err| err.to_string())?;
  if count >= MAX_SITEMAPS_PER_CRAWL {
    tracing::debug!(?crawl_id, sitemap = %sitemap_url, "Sitemap limit reached, skipping");
    return Ok(());
  }
  if !state
    .redis
    .sitemap_lock(crawl_id, sitemap_url)
    .await
    .map_err(|err| err.to_string())?
  {
    tracing::debug!(?crawl_id, sitemap = %sitemap_url, "Sitemap already hit, skipping");
    return Ok(());
  }

  let options_value = stored
    .get("scrapeOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  let internal_value = stored
    .get("internalOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  crate::enqueue_scrape_job(
    state,
    crate::ScrapeJobSpec {
      kind: "sitemap",
      url: sitemap_url,
      options: &options_value,
      internal: &internal_value,
      team_id,
      crawl_id,
      origin: input.origin.as_deref(),
      crawler_options: stored.get("crawlerOptions"),
      is_source: false,
      ctx: stored.get("ctx"),
    },
    SITEMAP_JOB_PRIORITY,
  )
  .await
  .map_err(|err| err.to_string())?;
  Ok(())
}

/// `processKickoffSitemapJob` — the `sitemap` job name: fetch the sitemap,
/// filter its URLs, lock and enqueue scrape jobs for them.
pub(crate) fn process_sitemap_job(
  state: Arc<crate::WorkerState>,
  job_id: String,
  data: Value,
) -> Pin<Box<dyn Future<Output = Result<Value, bullmq::Error>> + Send>> {
  Box::pin(async move {
    let input = ScrapeJobInput::parse(&data)
      .map_err(|err| job_error(serialize_plain_error(&err.to_string())))?;
    let Some(crawl_id) = input.crawl_id.clone() else {
      return Err(job_error(serialize_plain_error(
        "sitemap job is missing crawl_id",
      )));
    };
    let Some(sitemap_url) = input.sitemap_url.clone() else {
      return Err(job_error(serialize_plain_error(
        "sitemap job is missing sitemapUrl",
      )));
    };
    tracing::debug!(job_id, ?crawl_id, sitemap = %sitemap_url, "Processing sitemap job");

    let outcome = run_sitemap_job(&state, &input, &crawl_id, &sitemap_url).await;

    // The original marks the job done in a `finally` block, whatever happened.
    if let Err(err) = state.store.add_sitemap_job_done(&crawl_id, &job_id).await {
      tracing::warn!(?err, ?crawl_id, job_id, "Failed to mark sitemap job done");
    }

    outcome
  })
}

async fn run_sitemap_job(
  state: &crate::WorkerState,
  input: &ScrapeJobInput,
  crawl_id: &str,
  sitemap_url: &str,
) -> Result<Value, bullmq::Error> {
  let sc = match state
    .store
    .get_crawl(crawl_id)
    .await
    .map_err(|err| retryable_error(format!("{err}")))?
  {
    Some(sc) => sc,
    None => return Err(job_error(serialize_plain_error("Crawl not found"))),
  };
  let stored = serde_json::to_value(&sc).map_err(|err| retryable_error(format!("{err}")))?;
  if stored
    .get("cancelled")
    .and_then(Value::as_bool)
    .unwrap_or(false)
  {
    tracing::debug!(?crawl_id, sitemap = %sitemap_url, "Crawl cancelled, skipping sitemap fetch");
    return Ok(json!({ "success": true }));
  }

  let crawl_limit = stored_crawler_number(&stored, "limit");
  if let Some(limit) = crawl_limit {
    let visited = state
      .redis
      .visited_unique_count(crawl_id)
      .await
      .map_err(|err| retryable_error(format!("{err}")))?;
    if visited as f64 >= limit {
      tracing::debug!(?crawl_id, sitemap = %sitemap_url, "Crawl limit reached, skipping sitemap fetch");
      return Ok(json!({ "success": true }));
    }
  }

  let crawler = build_crawler(&state.config, &stored, None)?;
  let urls = crawler.get_links_from_sitemap_url(sitemap_url).await;
  tracing::debug!(?crawl_id, sitemap = %sitemap_url, urls = urls.len(), "Fetched sitemap URLs");

  // Re-read the crawl: it may have been cancelled while the sitemap fetched.
  let latest = state
    .store
    .get_crawl(crawl_id)
    .await
    .map_err(|err| retryable_error(format!("{err}")))?;
  let Some(latest) = latest else {
    tracing::debug!(
      ?crawl_id,
      "Crawl disappeared during sitemap fetch, skipping enqueue"
    );
    return Ok(json!({ "success": true }));
  };
  let stored = serde_json::to_value(&latest).map_err(|err| retryable_error(format!("{err}")))?;
  if stored
    .get("cancelled")
    .and_then(Value::as_bool)
    .unwrap_or(false)
  {
    tracing::debug!(
      ?crawl_id,
      "Crawl cancelled during sitemap fetch, skipping enqueue"
    );
    return Ok(json!({ "success": true }));
  }

  let max_depth = stored_crawler_number(&stored, "maxDepth").unwrap_or(10.0) as usize;
  let max_depth = u32::try_from(max_depth).unwrap_or(u32::MAX);
  let filtered = crawler.filter_links_detailed(urls, usize::MAX, max_depth, false, false, false);
  if let Err(err) = state
    .store
    .record_robots_blocked(crawl_id, &filtered.robots_blocked)
    .await
  {
    tracing::warn!(
      ?err,
      ?crawl_id,
      "Failed to record robots-blocked sitemap URLs"
    );
  }
  let links = filtered.links;
  let options_value = stored
    .get("scrapeOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  let internal_value = stored
    .get("internalOptions")
    .cloned()
    .unwrap_or_else(|| json!({}));
  let team_id = stored
    .get("team_id")
    .and_then(Value::as_str)
    .unwrap_or_default()
    .to_string();
  let is_crawl = stored
    .get("crawlerOptions")
    .map(|value| !value.is_null())
    .unwrap_or(false);
  let kind = if is_crawl {
    "single_urls"
  } else {
    "batch_scrape"
  };

  let mut remaining = match crawl_limit {
    Some(limit) => (limit as i64).saturating_sub(
      state
        .redis
        .visited_unique_count(crawl_id)
        .await
        .map_err(|err| retryable_error(format!("{err}")))? as i64,
    ),
    None => i64::MAX,
  };

  for link in links {
    if remaining <= 0 {
      break;
    }
    let locked = state
      .store
      .lock_url(crawl_id, &latest, &link)
      .await
      .map_err(|err| retryable_error(format!("{err}")))?;
    if !locked {
      continue;
    }
    remaining = remaining.saturating_sub(1);
    crate::enqueue_scrape_job(
      state,
      crate::ScrapeJobSpec {
        kind,
        url: &link,
        options: &options_value,
        internal: &internal_value,
        team_id: &team_id,
        crawl_id,
        origin: input.origin.as_deref(),
        crawler_options: stored.get("crawlerOptions"),
        is_source: false,
        ctx: stored.get("ctx"),
      },
      SITEMAP_JOB_PRIORITY,
    )
    .await
    .map_err(|err| retryable_error(format!("{err}")))?;
  }

  tracing::debug!(?crawl_id, sitemap = %sitemap_url, "Done queueing sitemap jobs");
  Ok(json!({ "success": true }))
}

/// Finishes a crawl by id from the stored crawl document. Used by the FDB
/// worker's `crawl_finished` queue loop, the FDB counterpart of
/// `processFinishCrawlJobInternal` resolving the group's crawl.
pub(crate) async fn finish_crawl_by_id(
  state: &crate::WorkerState,
  crawl_id: &str,
) -> Result<(), crate::WorkerError> {
  let Some(sc) = state
    .store
    .get_crawl(crawl_id)
    .await
    .map_err(crate::queue_error)?
  else {
    return Err(crate::WorkerError::InvalidJob(format!(
      "crawl_finished job references missing crawl {crawl_id}"
    )));
  };
  let stored =
    serde_json::to_value(&sc).map_err(|err| crate::WorkerError::InvalidJob(err.to_string()))?;
  finish_crawl_super(state, crawl_id, &stored).await
}

/// `finishCrawlSuper` from crawl-logic.ts, reduced to the self-host v1
/// (v2 API) path: mark the crawl finished, then fire the completion webhook
/// with empty data. Sitemap-only crawls finish here too — their completion
/// is exactly this event.
async fn finish_crawl_super(
  state: &crate::WorkerState,
  crawl_id: &str,
  stored: &Value,
) -> Result<(), crate::WorkerError> {
  if !state
    .store
    .finish_crawl(crawl_id)
    .await
    .map_err(crate::queue_error)?
  {
    tracing::debug!(
      crawl_id,
      "Crawl already finished, skipping duplicate finish"
    );
    return Ok(());
  }
  let completed = state
    .redis
    .done_jobs_ordered_count(crawl_id)
    .await
    .unwrap_or(0);
  tracing::info!(crawl_id, completed, "Crawl finished");

  let team_id = stored
    .get("team_id")
    .and_then(Value::as_str)
    .unwrap_or_default();
  let is_crawl = stored
    .get("crawlerOptions")
    .map(|value| !value.is_null())
    .unwrap_or(false);
  let event = if is_crawl {
    WebhookEvent::CrawlCompleted
  } else {
    WebhookEvent::BatchScrapeCompleted
  };
  spawn_webhook_event(
    &state.config,
    stored.get("webhook"),
    team_id,
    crawl_id,
    WebhookPayload {
      event,
      success: true,
      data: json!([]),
      error: None,
    },
  );

  Ok(())
}

/// Jobs each stalled crawl was waiting for at the last check, by crawl id.
type Suspects = HashSet<String>;

/// Finishes crawls as their last job lands. Runs for the worker's lifetime;
/// a failing crawl or Redis hiccup is logged and looked at again next time.
pub(crate) async fn run_crawl_sweeper(state: Arc<crate::WorkerState>) {
  let mut suspects = Suspects::new();
  let mut sweeps: u64 = 0;
  loop {
    tokio::time::sleep(CRAWL_SWEEP_INTERVAL).await;
    sweeps = sweeps.wrapping_add(1);
    let check_lost = sweeps.checked_rem(LOST_JOB_CHECK_SWEEPS) == Some(0);
    let crawl_ids = match state.store.active_crawls().await {
      Ok(crawl_ids) => crawl_ids,
      Err(err) => {
        tracing::warn!(?err, "Failed to list active crawls");
        continue;
      }
    };
    let mut still_suspect = Suspects::new();
    for crawl_id in crawl_ids {
      let swept = sweep_crawl(&state, &crawl_id, check_lost, &suspects, &mut still_suspect).await;
      if let Err(err) = swept {
        tracing::warn!(?err, crawl_id, "Failed to check crawl for completion");
      }
    }
    if check_lost {
      suspects = still_suspect;
    }
  }
}

pub(crate) async fn sweep_crawl(
  state: &crate::WorkerState,
  crawl_id: &str,
  check_lost: bool,
  suspects: &Suspects,
  still_suspect: &mut Suspects,
) -> Result<(), crate::WorkerError> {
  let store = &state.store;
  let Some(sc) = store
    .get_crawl(crawl_id)
    .await
    .map_err(crate::queue_error)?
  else {
    // The stored crawl expired while the crawl was still tracked: the
    // finalizer records the missing document (crawl-state-metrics.ts) before
    // dropping it from the sweep.
    firecrawl_telemetry::record_crawl_state_missing(
      firecrawl_telemetry::CrawlStateSite::Finalizer,
      crawl_id,
    );
    return store
      .untrack_active_crawl(crawl_id)
      .await
      .map_err(crate::queue_error);
  };
  let cancelled = sc.cancelled.unwrap_or(false);
  if cancelled
    || store
      .is_crawl_complete(crawl_id)
      .await
      .map_err(crate::queue_error)?
  {
    let stored =
      serde_json::to_value(&sc).map_err(|err| crate::WorkerError::InvalidJob(err.to_string()))?;
    finish_crawl_super(state, crawl_id, &stored).await?;
    return store
      .untrack_active_crawl(crawl_id)
      .await
      .map_err(crate::queue_error);
  }
  if !check_lost {
    return Ok(());
  }

  let last_progress = store
    .get_last_done_job_timestamp(crawl_id)
    .await
    .map_err(crate::queue_error)?
    .max(sc.created_at)
    .unwrap_or(0);
  let now = now_ms();
  if now.saturating_sub(last_progress) > CRAWL_ABANDONED_AFTER_MS {
    tracing::warn!(crawl_id, "Crawl made no progress for a day; giving up");
    return store
      .untrack_active_crawl(crawl_id)
      .await
      .map_err(crate::queue_error);
  }
  release_lost_jobs(state, crawl_id, suspects, still_suspect).await
}

/// Marks jobs done that ended without reporting it, e.g. because every worker
/// that picked them up died. A job counts as lost once two checks in a row
/// find it ended or missing, which leaves room for one being queued right now.
async fn release_lost_jobs(
  state: &crate::WorkerState,
  crawl_id: &str,
  suspects: &Suspects,
  still_suspect: &mut Suspects,
) -> Result<(), crate::WorkerError> {
  let store = &state.store;
  let pages = store
    .unfinished_job_ids(crawl_id)
    .await
    .map_err(crate::queue_error)?;
  let sitemaps = store
    .unfinished_sitemap_job_ids(crawl_id)
    .await
    .map_err(crate::queue_error)?;
  let jobs = pages
    .into_iter()
    .map(|id| (id, false))
    .chain(sitemaps.into_iter().map(|id| (id, true)));
  for (job_id, is_sitemap) in jobs {
    let job_state = state
      .queue
      .scrape_queue()
      .get_job_state(&job_id)
      .await
      .map_err(crate::queue_error)?;
    if !matches!(
      job_state,
      JobState::Completed | JobState::Failed | JobState::Unknown
    ) {
      continue;
    }
    if !suspects.contains(&job_id) {
      still_suspect.insert(job_id);
      continue;
    }
    tracing::warn!(
      crawl_id,
      job_id,
      ?job_state,
      "Releasing a crawl job that never reported done"
    );
    if is_sitemap {
      store.add_sitemap_job_done(crawl_id, &job_id).await
    } else {
      // A scrape can finish successfully in BullMQ even if its Redis crawl
      // marker failed. Preserve its document and qualification during repair.
      let success = if job_state == JobState::Completed {
        state
          .queue
          .scrape_queue()
          .get_job(&job_id)
          .await
          .map_err(crate::queue_error)?
          .is_some_and(|job| {
            serde_json::from_str::<firecrawl_types::Document>(job.returnvalue()).is_ok()
          })
      } else {
        false
      };
      if !success {
        state.redis.jobs_qualified_remove(crawl_id, &job_id).await?;
      }
      store.add_crawl_job_done(crawl_id, &job_id, success).await
    }
    .map_err(crate::queue_error)?;
  }
  Ok(())
}

/// `Date.now()`.
fn now_ms() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .ok()
    .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
    .unwrap_or(0)
}

/// Puts a crawl whose sweep job was queued by an earlier build on the shared
/// sweep instead.
pub(crate) fn adopt_legacy_sweep_job(
  state: Arc<crate::WorkerState>,
  data: Value,
) -> Pin<Box<dyn Future<Output = Result<Value, bullmq::Error>> + Send>> {
  Box::pin(async move {
    if let Some(crawl_id) = data.get("crawl_id").and_then(Value::as_str) {
      state
        .store
        .track_active_crawl(crawl_id)
        .await
        .map_err(|err| retryable_error(format!("{err}")))?;
    }
    Ok(json!({ "success": true }))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn sitemap_attempts_start_with_the_ones_robots_declares() {
    let attempts = sitemap_attempts(
      "https://example.com",
      vec!["https://example.com/declared.xml".to_string()],
    );
    assert_eq!(
      attempts,
      vec![
        "https://example.com/declared.xml".to_string(),
        "https://example.com/sitemap.xml".to_string(),
      ]
    );
  }

  #[test]
  fn sitemap_attempts_cover_scope_base_and_root_domain() {
    let attempts = sitemap_attempts("https://docs.example.com/guides/", Vec::new());
    assert_eq!(
      attempts,
      vec![
        "https://docs.example.com/guides/sitemap.xml".to_string(),
        "https://docs.example.com/sitemap.xml".to_string(),
        "https://example.com/sitemap.xml".to_string(),
      ]
    );
  }

  #[test]
  fn sitemap_attempts_deduplicate_and_respect_xml_start_urls() {
    // Root URL: scoped and base attempts coincide into one /sitemap.xml.
    let attempts = sitemap_attempts("https://example.com", Vec::new());
    assert_eq!(
      attempts,
      vec!["https://example.com/sitemap.xml".to_string()]
    );

    // A start URL that is already a sitemap is fetched directly.
    let attempts = sitemap_attempts("https://example.com/sitemap-index.xml.gz", Vec::new());
    assert_eq!(
      attempts,
      vec!["https://example.com/sitemap-index.xml.gz".to_string()]
    );

    // No registrable domain: no root-domain attempt.
    let attempts = sitemap_attempts("http://localhost:3000/app/", Vec::new());
    assert_eq!(
      attempts,
      vec![
        "http://localhost:3000/app/sitemap.xml".to_string(),
        "http://localhost:3000/sitemap.xml".to_string(),
      ]
    );
  }
}
