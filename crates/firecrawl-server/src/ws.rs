//! The WebSocket live crawl status stream, ported from
//! `apps/api/src/controllers/v2/crawl-status-ws.ts` (`crawlStatusWS`) as
//! mounted in `routes/v2.ts` (`v2Router.ws("/crawl/:jobId", …)`).
//!
//! The socket speaks the original's four message shapes, each a JSON
//! object with a `type` field:
//!
//! * `{"type": "catchup", "data": CrawlStatusResponse}` — sent once on
//!   connect, carrying the same status body the REST route assembles;
//! * `{"type": "document", "data": Document}` — one per newly finished
//!   job, as the poll discovers it (crawl errors are skipped, like the
//!   original);
//! * `{"type": "done"}` — the close message once the crawl completes, is
//!   cancelled or every job is accounted for;
//! * `{"type": "error", "error": string}` — refusals, with the close codes
//!   of the original: 1008 job not found, 3003 forbidden, 1011 internal
//!   error / polling failure. Each close frame's reason carries the JSON
//!   message, like the original's `ws.close(code, JSON.stringify(msg))`.
//!
//! The poll loop reschedules on the original's `setTimeout(..., 1000)` — a
//! one-second interval. Auth is the shared route middleware (a refused
//! request never completes the upgrade, replacing the original's in-handler
//! `authenticate` + close 3000).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::http::HeaderMap;
use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};

use crate::controllers::{
  DEFAULT_CRAWL_STATUS_LIMIT, assemble_crawl_status, extract_document, job_json,
};
use crate::middleware::error_contact;
use crate::state::{AppState, TEAM_ID};

/// The loop's `setTimeout(..., 1000)` polling interval.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Close code 1008: the "Job not found" refusal.
const CLOSE_JOB_NOT_FOUND: u16 = 1008;
/// Close code 3003: the forbidden refusal.
const CLOSE_FORBIDDEN: u16 = 3003;
/// Close code 1000: normal completion (the `done` message).
const CLOSE_DONE: u16 = 1000;
/// Close code 1011: internal error — the catch-all and polling failure.
const CLOSE_INTERNAL_ERROR: u16 = 1011;

/// `crawlStatusWS`, run on the upgraded socket. Auth and the job-id check
/// already ran on the HTTP side; the stream does the crawl lookups, sends
/// the catchup, then polls for newly finished jobs each interval until the
/// crawl completes or the client disconnects.
pub async fn crawl_status_ws(
  socket: WebSocket,
  state: Arc<AppState>,
  headers: HeaderMap,
  job_id: String,
) {
  let (mut sender, mut receiver) = socket.split();

  // getCrawl: errors land in the controller-wide catch of the original —
  // close 1011 with the self-host contact message.
  let stored = match state.store.get_crawl(&job_id).await {
    Ok(stored) => stored,
    Err(error) => {
      tracing::error!(%error, jobId = %job_id, "Crawl status WS lookup failed");
      close_internal(&mut sender).await;
      return;
    }
  };
  match stored {
    None => {
      close_with(
        &mut sender,
        CLOSE_JOB_NOT_FOUND,
        &error_message("Job not found"),
      )
      .await;
      return;
    }
    Some(stored) if stored.team_id != TEAM_ID => {
      close_with(&mut sender, CLOSE_FORBIDDEN, &error_message("Forbidden")).await;
      return;
    }
    Some(_) => {}
  }

  // The catchup: the same CrawlStatusResponse body the REST route sends.
  let body = match assemble_crawl_status(
    &state,
    &headers,
    &job_id,
    0,
    DEFAULT_CRAWL_STATUS_LIMIT,
    None,
    false,
  )
  .await
  {
    Ok(body) => body,
    Err(error) => {
      tracing::error!(?error, jobId = %job_id, "Crawl status WS catchup failed");
      close_internal(&mut sender).await;
      return;
    }
  };
  let caught_up = match &body {
    crate::controllers::CrawlStatusBody::Success(body) => body.data.len(),
    crate::controllers::CrawlStatusBody::Failed(_) => 0,
  };
  let data = match &body {
    crate::controllers::CrawlStatusBody::Success(body) => serde_json::to_value(body),
    crate::controllers::CrawlStatusBody::Failed(body) => serde_json::to_value(body),
  }
  .unwrap_or(Value::Null);
  if !send_json(&mut sender, &catchup_message(data)).await {
    return;
  }

  // The catchup holds one page of documents. The done ids are ordered, so the
  // first of them are the ones it covered; the rest are sent one by one.
  let Ok(done_ids) = state.store.get_done_jobs_ordered(&job_id, 0, -1).await else {
    tracing::error!(jobId = %job_id, "Crawl status WS polling failed");
    close_with(
      &mut sender,
      CLOSE_INTERNAL_ERROR,
      &error_message("Polling failed"),
    )
    .await;
    return;
  };
  for done_id in done_ids.iter().skip(caught_up) {
    let document = match job_json(&state, done_id).await {
      Some(job) => extract_document(job.get("returnvalue")),
      None => None,
    };
    if let Some(document) = document {
      let data = serde_json::to_value(&document).unwrap_or(Value::Null);
      if !send_json(&mut sender, &document_message(data)).await {
        return;
      }
    }
  }

  // A finished, failed or cancelled crawl needs no loop.
  let status = body.status();
  if status != "scraping" {
    close_with(&mut sender, CLOSE_DONE, &done_message()).await;
    return;
  }
  let mut done: HashSet<String> = done_ids.into_iter().collect();

  loop {
    tokio::select! {
      _ = tokio::time::sleep(POLL_INTERVAL) => {
        match poll_once(&state, &job_id, &mut done, &mut sender).await {
          Ok(PollOutcome::Continue) => {}
          Ok(PollOutcome::Finished) => {
            close_with(&mut sender, CLOSE_DONE, &done_message()).await;
            return;
          }
          Ok(PollOutcome::ClientGone) => return,
          Err(()) => {
            tracing::error!(jobId = %job_id, "Crawl status WS polling failed");
            close_with(
              &mut sender,
              CLOSE_INTERNAL_ERROR,
              &error_message("Polling failed"),
            )
            .await;
            return;
          }
        }
      }
      frame = receiver.next() => {
        // The original never reads the socket; receiving only detects the
        // client going away. axum answers pings on its own.
        match frame {
          None | Some(Err(_)) => return,
          Some(Ok(_)) => {}
        }
      }
    }
  }
}

/// What one poll found.
enum PollOutcome {
  /// Keep polling after the interval.
  Continue,
  /// Every job is accounted for, or the crawl vanished or was cancelled —
  /// close with `done`.
  Finished,
  /// The client stopped reading; drop the stream without a close frame.
  ClientGone,
}

/// One iteration of the original's `loop`: re-read the crawl (missing or
/// cancelled finishes the stream), re-read the job ids, then send every
/// newly finished job's document. Queue/store errors answer the original's
/// `catch` — close 1011 "Polling failed" — via `Err(())`.
async fn poll_once(
  state: &AppState,
  job_id: &str,
  done: &mut HashSet<String>,
  sender: &mut SplitSink<WebSocket, Message>,
) -> Result<PollOutcome, ()> {
  let stored = state.store.get_crawl(job_id).await.map_err(|_| ())?;
  match stored {
    None => return Ok(PollOutcome::Finished),
    Some(stored) if stored.cancelled.unwrap_or(false) => return Ok(PollOutcome::Finished),
    Some(_) => {}
  }

  let job_ids = state.store.get_crawl_jobs(job_id).await.map_err(|_| ())?;
  if not_done_ids(&job_ids, done).is_empty() {
    return Ok(PollOutcome::Finished);
  }

  for job_id in not_done_ids(&job_ids, done) {
    // `getJobsWithStatuses(["completed", "failed"])` + `getJobs`: a job
    // with a returnvalue or a failure reason counts as done; only the
    // returnvalue is sent, since crawl errors are ignored.
    let Some(job) = job_json(state, &job_id).await else {
      continue;
    };
    let has_returnvalue = job.get("returnvalue").is_some_and(|value| !value.is_null());
    let has_failed_reason = job
      .get("failedReason")
      .is_some_and(|value| !value.is_null());
    if !has_returnvalue && !has_failed_reason {
      continue;
    }
    if let Some(document) = extract_document(job.get("returnvalue")) {
      let data = serde_json::to_value(&document).unwrap_or(Value::Null);
      if !send_json(sender, &document_message(data)).await {
        return Ok(PollOutcome::ClientGone);
      }
    }
    done.insert(job_id);
  }
  Ok(PollOutcome::Continue)
}

/// `jobIDs.filter(x => !doneJobIDs.includes(x))` — computed once for the
/// all-done check and once for the walk, mirroring the original's single
/// `notDoneJobIDs` build.
fn not_done_ids(job_ids: &[String], done: &HashSet<String>) -> Vec<String> {
  job_ids
    .iter()
    .filter(|id| !done.contains(*id))
    .cloned()
    .collect()
}

fn error_message(error: &str) -> Value {
  json!({ "type": "error", "error": error })
}

fn done_message() -> Value {
  json!({ "type": "done" })
}

fn catchup_message(data: Value) -> Value {
  json!({ "type": "catchup", "data": data })
}

fn document_message(data: Value) -> Value {
  json!({ "type": "document", "data": data })
}

/// `send` when the socket is open; a failure means the client is gone.
async fn send_json(sender: &mut SplitSink<WebSocket, Message>, message: &Value) -> bool {
  let Ok(text) = serde_json::to_string(message) else {
    return false;
  };
  sender.send(Message::Text(text.into())).await.is_ok()
}

/// `close(ws, code, JSON.stringify(msg))`: the message rides the close
/// frame's reason.
async fn close_with(sender: &mut SplitSink<WebSocket, Message>, code: u16, message: &Value) {
  let reason = serde_json::to_string(message).unwrap_or_default();
  let frame = CloseFrame {
    code,
    reason: reason.into(),
  };
  let _ = sender.send(Message::Close(Some(frame))).await;
}

/// The original's catch-all: `logsMessages().errorContact(errorId)` with a
/// fresh uuidv7, closed as 1011.
async fn close_internal(sender: &mut SplitSink<WebSocket, Message>) {
  let error_id = uuid::Uuid::now_v7().to_string();
  close_with(
    sender,
    CLOSE_INTERNAL_ERROR,
    &error_message(&error_contact(&error_id)),
  )
  .await;
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn poll_interval_is_the_original_one_second() {
    assert_eq!(POLL_INTERVAL, Duration::from_secs(1));
  }

  #[test]
  fn messages_carry_the_original_shapes() {
    assert_eq!(
      error_message("Job not found"),
      json!({ "type": "error", "error": "Job not found" })
    );
    assert_eq!(done_message(), json!({ "type": "done" }));
    assert_eq!(
      catchup_message(json!({ "status": "scraping" })),
      json!({ "type": "catchup", "data": { "status": "scraping" } })
    );
    assert_eq!(
      document_message(json!({ "url": "https://example.com" })),
      json!({ "type": "document", "data": { "url": "https://example.com" } })
    );
  }

  #[test]
  fn close_codes_match_the_original() {
    assert_eq!(CLOSE_JOB_NOT_FOUND, 1008);
    assert_eq!(CLOSE_FORBIDDEN, 3003);
    assert_eq!(CLOSE_DONE, 1000);
    assert_eq!(CLOSE_INTERNAL_ERROR, 1011);
  }

  #[test]
  fn not_done_ids_skips_tracked_jobs() {
    let done: HashSet<String> = ["a".to_string(), "c".to_string()].into_iter().collect();
    let jobs = [
      "a".to_string(),
      "b".to_string(),
      "c".to_string(),
      "d".to_string(),
    ];
    assert_eq!(
      not_done_ids(&jobs, &done),
      vec!["b".to_string(), "d".to_string()]
    );
    assert!(
      not_done_ids(&jobs, &done)
        .iter()
        .all(|id| !done.contains(id))
    );
    assert!(not_done_ids(&[], &done).is_empty());
  }
}
