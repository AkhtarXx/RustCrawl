//! End-to-end tests for the scrape-pipeline gap-closure rows. Every test runs
//! through the public `scrape` entry point with contributed engines and a
//! local mock LLM server; a process-wide async lock serializes registry and
//! hook installation inside this test binary.

#![allow(clippy::expect_used, clippy::panic, clippy::type_complexity)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use firecrawl_scrape::engine_registry::{self, AttemptContext, ContributedEngine, EngineFuture};
use firecrawl_scrape::hooks::{
  self, EngineFallbackInfo, EngineSelectPlan, HookFuture, HtmlCleanPlan, ScrapeFinishedEvent,
  ScrapeHooks, ScrapeStartPlan,
};
use firecrawl_scrape::internal::InternalOptions;
use firecrawl_scrape::json_grounding::{JSON_GROUNDING_SYSTEM_PROMPT, JsonGroundingConfig};
use firecrawl_scrape::meta::{FeatureFlag, ScrapeMeta};
use firecrawl_scrape::{EngineScrapeResult, scrape};
use firecrawl_types::document::CacheState;
use firecrawl_types::options::{
  AttributeSelector, Format, MarkdownOptions, MarkdownSource, ScrapeOptions, TimeoutBehavior,
  WaitFor,
};
use firecrawl_types::{Config, Document, ScrapeFailure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn base_config() -> Config {
  let mut config = Config::from_env();
  config.playwright_microservice_url = None;
  config.image_ocr_enabled = false;
  config.wikipedia_enterprise_username = None;
  config.wikipedia_enterprise_password = None;
  config.forced_engine_domains = None;
  config.scrapeurl_engine_waterfall_delay_ms = 0;
  config.ollama_base_url = None;
  config.model_name = None;
  config.openai_api_key = None;
  config.openai_base_url = None;
  config
}

fn scrape_fn<F>(f: F) -> engine_registry::EngineScrapeFn
where
  F: for<'a> Fn(&'a ScrapeMeta, &'a AttemptContext) -> EngineFuture<'a> + Send + Sync + 'static,
{
  Arc::new(f)
}

fn html_result(url: &str, html: &str) -> EngineScrapeResult {
  EngineScrapeResult {
    url: url.to_string(),
    html: html.to_string(),
    status_code: 200,
    ..EngineScrapeResult::default()
  }
}

fn ok_html_engine(
  name: &str,
  quality: i32,
  features: &[FeatureFlag],
  html: &'static str,
  calls: Arc<AtomicUsize>,
) -> ContributedEngine {
  ContributedEngine::new(
    name,
    quality,
    features.iter().copied(),
    scrape_fn(move |meta, _attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      let result = html_result(&meta.url, html);
      Box::pin(async move { Ok(result) })
    }),
  )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordedHook {
  Success,
  ObserverPanic,
  ObserverSlow,
  StartVeto,
}

struct RecordingHooks {
  mode: RecordedHook,
  trace: Arc<Mutex<Vec<String>>>,
  finished: Arc<Mutex<Vec<ScrapeFinishedEvent>>>,
  state_trace: Arc<Mutex<Vec<String>>>,
}

impl RecordingHooks {
  fn new(
    mode: RecordedHook,
  ) -> (
    Self,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<ScrapeFinishedEvent>>>,
  ) {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let finished = Arc::new(Mutex::new(Vec::new()));
    let state_trace = Arc::new(Mutex::new(Vec::new()));
    (
      Self {
        mode,
        trace: Arc::clone(&trace),
        finished: Arc::clone(&finished),
        state_trace,
      },
      trace,
      finished,
    )
  }

  fn record(&self, meta: &ScrapeMeta, label: &str) {
    if let Ok(mut trace) = self.trace.lock() {
      trace.push(label.to_string());
    }
    if let Ok(mut state_trace) = self.state_trace.lock() {
      state_trace.push(label.to_string());
    }
    meta.state.push("trace", label);
  }
}

impl ScrapeHooks for RecordingHooks {
  fn scrape_start<'a>(
    &'a self,
    plan: ScrapeStartPlan,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<ScrapeStartPlan, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.start");
      if self.mode == RecordedHook::StartVeto {
        return Err(ScrapeFailure::BadRequest {
          message: "vetoed at start".to_string(),
        });
      }
      Ok(plan)
    })
  }

  fn scrape_engines_select<'a>(
    &'a self,
    plan: EngineSelectPlan,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineSelectPlan, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.engines.select");
      Ok(plan)
    })
  }

  fn scrape_fetched<'a>(
    &'a self,
    result: EngineScrapeResult,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<EngineScrapeResult, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.fetched");
      Ok(result)
    })
  }

  fn scrape_html_clean<'a>(
    &'a self,
    plan: HtmlCleanPlan,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<HtmlCleanPlan, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.html.clean");
      Ok(plan)
    })
  }

  fn scrape_document_markdown<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.document.markdown");
      Ok(document)
    })
  }

  fn scrape_document_derived<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.document.derived");
      Ok(document)
    })
  }

  fn scrape_document_extracted<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.document.extracted");
      Ok(document)
    })
  }

  fn scrape_document_final<'a>(
    &'a self,
    document: Document,
    meta: &'a ScrapeMeta,
  ) -> HookFuture<'a, Result<Document, ScrapeFailure>> {
    Box::pin(async move {
      self.record(meta, "scrape.document.final");
      Ok(document)
    })
  }

  fn scrape_finished_async<'a>(
    &'a self,
    meta: &'a ScrapeMeta,
    event: &'a ScrapeFinishedEvent,
  ) -> HookFuture<'a, ()> {
    Box::pin(async move {
      self.record(meta, "scrape.finished");
      if let Ok(mut finished) = self.finished.lock() {
        finished.push(event.clone());
      }
      match self.mode {
        RecordedHook::ObserverPanic => panic!("observer boom"),
        RecordedHook::ObserverSlow => {
          tokio::time::sleep(Duration::from_millis(900)).await;
        }
        _ => {}
      }
    })
  }
}

fn clear_globals() {
  engine_registry::clear();
  hooks::clear();
}

struct MockLlm {
  base_url: String,
  requests: Arc<Mutex<Vec<serde_json::Value>>>,
}

async fn start_mock_llm(delay_ms: u64, content: &'static str) -> MockLlm {
  let listener = TcpListener::bind("127.0.0.1:0")
    .await
    .expect("bind mock llm");
  let addr = listener.local_addr().expect("mock llm addr");
  let requests = Arc::new(Mutex::new(Vec::new()));
  let requests_clone = Arc::clone(&requests);
  tokio::spawn(async move {
    loop {
      let Ok((mut socket, _)) = listener.accept().await else {
        break;
      };
      let requests = Arc::clone(&requests_clone);
      tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
          let n = match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
          };
          buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
          if let Some(pos) = buf
            .windows(4)
            .position(|window| window == b"\r\n\r\n".as_slice())
          {
            break pos.saturating_add(4);
          }
        };
        let headers =
          String::from_utf8_lossy(buf.get(..header_end).unwrap_or_default()).to_string();
        let content_length = headers
          .lines()
          .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
              value.trim().parse::<usize>().ok()
            } else {
              None
            }
          })
          .unwrap_or(0);
        while buf.len() < header_end.saturating_add(content_length) {
          let n = match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
          };
          buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
        }
        let body_end = header_end.saturating_add(content_length).min(buf.len());
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(
          buf.get(header_end..body_end).unwrap_or_default(),
        ) && let Ok(mut requests) = requests.lock()
        {
          requests.push(value);
        }
        if delay_ms > 0 {
          tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        let response_body = serde_json::json!({
          "choices": [{ "message": { "content": content } }],
          "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
        })
        .to_string();
        let response = format!(
          "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
          response_body.len(),
          response_body
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
      });
    }
  });
  MockLlm {
    base_url: format!("http://{addr}"),
    requests,
  }
}

fn json_format() -> Format {
  Format::Json {
    schema: Some(serde_json::json!({
      "type": "object",
      "properties": { "name": { "type": "string" } },
      "required": ["name"]
    })),
    prompt: Some("Extract the name".to_string()),
    check_prompt_injection: None,
  }
}

#[tokio::test]
async fn failure_before_primary_output_waterfalls_and_reports_no_engines() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let config = base_config();
  let fail_calls = Arc::new(AtomicUsize::new(0));
  let ok_calls = Arc::new(AtomicUsize::new(0));
  let order = Arc::new(Mutex::new(Vec::new()));
  let order_clone = Arc::clone(&order);
  let fail_calls_for_engine = Arc::clone(&fail_calls);
  engine_registry::register(ContributedEngine::new(
    "custom;fail",
    50,
    Vec::<FeatureFlag>::new(),
    scrape_fn(move |_meta, _attempt| {
      fail_calls_for_engine.fetch_add(1, Ordering::SeqCst);
      order_clone.lock().expect("order").push("custom;fail");
      Box::pin(async move {
        Err(ScrapeFailure::Unknown {
          inner: "boom".to_string(),
        })
      })
    }),
  ));
  let order_clone = Arc::clone(&order);
  let ok_calls_for_engine = Arc::clone(&ok_calls);
  engine_registry::register(ContributedEngine::new(
    "custom;ok",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(move |meta, _attempt| {
      ok_calls_for_engine.fetch_add(1, Ordering::SeqCst);
      order_clone.lock().expect("order").push("custom;ok");
      let result = html_result(
        &meta.url,
        "<html><body><main><p>Recovered content</p></main></body></html>",
      );
      Box::pin(async move { Ok(result) })
    }),
  ));
  let document = scrape(
    "waterfall-failure".to_string(),
    "https://example.com/page".to_string(),
    ScrapeOptions {
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("second engine succeeds after first fails before primary output");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Recovered content"))
  );
  assert_eq!(fail_calls.load(Ordering::SeqCst), 1);
  assert_eq!(ok_calls.load(Ordering::SeqCst), 1);
  assert_eq!(
    *order.lock().expect("order"),
    vec!["custom;fail", "custom;ok"]
  );

  // All engines declining the page surfaces NoEnginesLeft naming them.
  clear_globals();
  engine_registry::register(ContributedEngine::new(
    "custom;empty",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(|meta, _attempt| {
      let result = html_result(&meta.url, "<html><body></body></html>");
      Box::pin(async move { Ok(result) })
    }),
  ));
  let failure = scrape(
    "waterfall-empty".to_string(),
    "https://example.com/page".to_string(),
    ScrapeOptions {
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions {
      extra_force_engines: vec!["custom;empty".to_string()],
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect_err("empty content declines");
  match failure {
    ScrapeFailure::NoEnginesLeft { engines } => assert!(engines.contains("custom;empty")),
    other => panic!("expected NoEnginesLeft, got {other:?}"),
  }
  clear_globals();
}

#[tokio::test]
async fn pdf_fetch_proxy_retries_and_meta_context_tracks_retry_and_handoff() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let config = base_config();
  let pdf_calls = Arc::new(AtomicUsize::new(0));
  let fetch_calls = Arc::new(AtomicUsize::new(0));
  let engine_snapshots = Arc::new(Mutex::new(Vec::new()));
  let select_snapshots = Arc::new(Mutex::new(Vec::new()));

  let snapshots = Arc::clone(&engine_snapshots);
  let calls = Arc::clone(&pdf_calls);
  engine_registry::register(
    ContributedEngine::new(
      "pdf",
      -20,
      [
        FeatureFlag::Pdf,
        FeatureFlag::SkipTlsVerification,
        FeatureFlag::UseFastMode,
        FeatureFlag::StealthProxy,
        FeatureFlag::DisableAdblock,
      ],
      scrape_fn(move |meta, _attempt| {
        calls.fetch_add(1, Ordering::SeqCst);
        snapshots
          .lock()
          .expect("snapshots")
          .push(("pdf", firecrawl_scrape::meta_context::snapshot(meta)));
        Box::pin(async move { Err(ScrapeFailure::PdfFetchProxy) })
      }),
    )
    .file_only(true),
  );
  let snapshots = Arc::clone(&engine_snapshots);
  let calls = Arc::clone(&fetch_calls);
  engine_registry::register(ContributedEngine::new(
    "fetch",
    5,
    [FeatureFlag::SkipTlsVerification, FeatureFlag::UseFastMode],
    scrape_fn(move |meta, _attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      snapshots
        .lock()
        .expect("snapshots")
        .push(("fetch", firecrawl_scrape::meta_context::snapshot(meta)));
      let result = html_result(
        &meta.url,
        "<html><body><main><p>PDF retried through browser fetch</p></main></body></html>",
      );
      Box::pin(async move { Ok(result) })
    }),
  ));

  struct ContextHook {
    selects: Arc<Mutex<Vec<(firecrawl_scrape::meta_context::MetaContextSnapshot, bool)>>>,
  }
  impl ScrapeHooks for ContextHook {
    fn scrape_engines_select<'a>(
      &'a self,
      plan: EngineSelectPlan,
      meta: &'a ScrapeMeta,
    ) -> HookFuture<'a, Result<EngineSelectPlan, ScrapeFailure>> {
      Box::pin(async move {
        let resolved = firecrawl_scrape::meta_context::get_scrape_meta(meta);
        let live_matches = resolved.as_ref().is_some_and(|live| {
          firecrawl_scrape::meta_context::snapshot(live)
            == firecrawl_scrape::meta_context::snapshot(meta)
        });
        self
          .selects
          .lock()
          .expect("selects")
          .push((firecrawl_scrape::meta_context::snapshot(meta), live_matches));
        Ok(plan)
      })
    }

    fn scrape_engine_fallback<'a>(
      &'a self,
      plan: EngineSelectPlan,
      info: EngineFallbackInfo,
      meta: &'a ScrapeMeta,
    ) -> HookFuture<'a, Result<EngineSelectPlan, ScrapeFailure>> {
      Box::pin(async move {
        assert_eq!(info.failed, "pdf");
        assert!(matches!(info.error, ScrapeFailure::PdfFetchProxy));
        let resolved = firecrawl_scrape::meta_context::get_scrape_meta(meta);
        assert!(resolved.is_some());
        Ok(plan)
      })
    }
  }
  hooks::replace(Arc::new(ContextHook {
    selects: Arc::clone(&select_snapshots),
  }));

  let document = scrape(
    "pdf-handoff".to_string(),
    "https://example.com/report.pdf".to_string(),
    ScrapeOptions {
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("PDF handoff retry succeeds");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("PDF retried"))
  );
  assert_eq!(pdf_calls.load(Ordering::SeqCst), 1);
  assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);

  let engine_snapshots = engine_snapshots.lock().expect("snapshots");
  assert_eq!(engine_snapshots.len(), 2);
  let (first_name, first) = &engine_snapshots[0];
  let (second_name, second) = &engine_snapshots[1];
  assert_eq!((*first_name, *second_name), ("pdf", "fetch"));
  assert_eq!(first.state_id, second.state_id);
  assert_eq!(first.id, "pdf-handoff");
  assert_eq!(second.id, "pdf-handoff");
  assert_eq!(first.url, second.url);
  assert_eq!(first.formats, second.formats);
  assert!(first.feature_flags.contains(&FeatureFlag::Pdf));
  assert!(!second.feature_flags.contains(&FeatureFlag::Pdf));

  let selects = select_snapshots.lock().expect("selects");
  assert_eq!(selects.len(), 2);
  assert!(selects.iter().all(|(_, live_matches)| *live_matches));
  assert!(selects[0].0.feature_flags.contains(&FeatureFlag::Pdf));
  assert!(!selects[1].0.feature_flags.contains(&FeatureFlag::Pdf));
  assert_eq!(selects[0].0.state_id, selects[1].0.state_id);
  assert_eq!(selects[0].0.state_id, first.state_id);
  clear_globals();
}

#[tokio::test]
async fn hooks_record_success_order_cancellation_timeout_and_observer_failure() {
  let _guard = TEST_LOCK.lock().await;
  let config = base_config();

  // Success: all lifecycle hook points in upstream order.
  clear_globals();
  let calls = Arc::new(AtomicUsize::new(0));
  engine_registry::register(ok_html_engine(
    "custom;hook",
    10,
    &[],
    "<html><body><main><p>Hook page content</p></main></body></html>",
    Arc::clone(&calls),
  ));
  let (hook, trace, finished) = RecordingHooks::new(RecordedHook::Success);
  hooks::replace(Arc::new(hook));
  let document = scrape(
    "hooks-success".to_string(),
    "https://example.com/hooks".to_string(),
    ScrapeOptions {
      formats: vec![Format::markdown(), Format::Html],
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("successful scrape with hooks");
  assert!(document.markdown.is_some());
  let expected: Vec<String> = [
    "scrape.start",
    "scrape.engines.select",
    "scrape.fetched",
    "scrape.html.clean",
    "scrape.document.markdown",
    "scrape.document.derived",
    "scrape.document.extracted",
    "scrape.document.final",
    "scrape.finished",
  ]
  .into_iter()
  .map(str::to_string)
  .collect();
  assert_eq!(*trace.lock().expect("trace"), expected);
  let events = finished.lock().expect("finished").clone();
  assert_eq!(events.len(), 1);
  let event = &events[0];
  assert_eq!(event.job_id, "hooks-success");
  assert_eq!(event.kind, "scrape");
  assert!(event.document().is_some());
  assert!(event.error().is_none());
  let state_trace = event
    .state
    .get("trace")
    .and_then(|value| value.as_array())
    .expect("state trace");
  let state_labels: Vec<&str> = state_trace.iter().filter_map(|v| v.as_str()).collect();
  assert_eq!(
    state_labels,
    expected[..expected.len() - 1]
      .iter()
      .map(String::as_str)
      .collect::<Vec<_>>()
  );

  // Cancellation: an engine reporting JobCancelled emits a failure finished event.
  clear_globals();
  engine_registry::register(ContributedEngine::new(
    "custom;cancel",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(|_meta, _attempt| Box::pin(async move { Err(ScrapeFailure::JobCancelled) })),
  ));
  let (hook, _trace, finished) = RecordingHooks::new(RecordedHook::Success);
  hooks::replace(Arc::new(hook));
  let failure = scrape(
    "hooks-cancel".to_string(),
    "https://example.com/cancel".to_string(),
    ScrapeOptions::default(),
    InternalOptions {
      extra_force_engines: vec!["custom;cancel".to_string()],
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect_err("cancellation is a failure");
  assert!(matches!(failure, ScrapeFailure::JobCancelled));
  let events = finished.lock().expect("finished").clone();
  assert_eq!(events.len(), 1);
  assert!(events[0].document().is_none());
  assert!(matches!(
    events[0].error(),
    Some(ScrapeFailure::JobCancelled)
  ));

  // Timeout: total deadline failure emits a Timeout finished event.
  clear_globals();
  engine_registry::register(ContributedEngine::new(
    "custom;slow",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(|_meta, _attempt| {
      Box::pin(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Err(ScrapeFailure::Unknown {
          inner: "never".to_string(),
        })
      })
    }),
  ));
  let (hook, _trace, finished) = RecordingHooks::new(RecordedHook::Success);
  hooks::replace(Arc::new(hook));
  let started = Instant::now();
  let failure = scrape(
    "hooks-timeout".to_string(),
    "https://example.com/slow".to_string(),
    ScrapeOptions {
      timeout: Some(60),
      ..ScrapeOptions::default()
    },
    InternalOptions {
      extra_force_engines: vec!["custom;slow".to_string()],
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect_err("deadline timeout");
  assert!(matches!(
    failure,
    ScrapeFailure::Timeout { processing: None }
  ));
  assert!(started.elapsed() < Duration::from_secs(2));
  let events = finished.lock().expect("finished").clone();
  assert_eq!(events.len(), 1);
  assert!(matches!(
    events[0].error(),
    Some(ScrapeFailure::Timeout { processing: None })
  ));

  // Observer panic and observer timeout must not fail a successful scrape.
  for mode in [RecordedHook::ObserverPanic, RecordedHook::ObserverSlow] {
    clear_globals();
    let calls = Arc::new(AtomicUsize::new(0));
    engine_registry::register(ok_html_engine(
      "custom;observer",
      10,
      &[],
      "<html><body><main><p>Observer safe</p></main></body></html>",
      Arc::clone(&calls),
    ));
    let (hook, _trace, _finished) = RecordingHooks::new(mode);
    hooks::replace(Arc::new(hook));
    let started = Instant::now();
    let document = scrape(
      "hooks-observer".to_string(),
      "https://example.com/observer".to_string(),
      ScrapeOptions {
        timeout: Some(5_000),
        ..ScrapeOptions::default()
      },
      InternalOptions::default(),
      &config,
    )
    .await
    .expect("observer failure must not fail the scrape");
    assert!(document.markdown.is_some());
    assert!(started.elapsed() < Duration::from_secs(1));
  }

  // Transform hook veto: scrape.start error short-circuits and finished sees it.
  clear_globals();
  let calls = Arc::new(AtomicUsize::new(0));
  engine_registry::register(ok_html_engine(
    "custom;veto",
    10,
    &[],
    "<html><body><p>Never</p></body></html>",
    Arc::clone(&calls),
  ));
  let (hook, _trace, finished) = RecordingHooks::new(RecordedHook::StartVeto);
  hooks::replace(Arc::new(hook));
  let failure = scrape(
    "hooks-veto".to_string(),
    "https://example.com/veto".to_string(),
    ScrapeOptions::default(),
    InternalOptions::default(),
    &config,
  )
  .await
  .expect_err("veto aborts scrape");
  assert!(matches!(failure, ScrapeFailure::BadRequest { .. }));
  assert_eq!(calls.load(Ordering::SeqCst), 0);
  let events = finished.lock().expect("finished").clone();
  assert_eq!(events.len(), 1);
  assert!(matches!(
    events[0].error(),
    Some(ScrapeFailure::BadRequest { .. })
  ));
  clear_globals();
}

#[tokio::test]
async fn cache_engine_selection_respects_profile_headers_and_cache_state() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let config = base_config();
  let cache_mode = Arc::new(AtomicU8::new(0)); // 0 hit, 1 miss
  let cache_calls = Arc::new(AtomicUsize::new(0));
  let fallback_calls = Arc::new(AtomicUsize::new(0));
  let attempts = Arc::new(Mutex::new(Vec::new()));

  let mode = Arc::clone(&cache_mode);
  let calls = Arc::clone(&cache_calls);
  let recorded = Arc::clone(&attempts);
  engine_registry::register(
    ContributedEngine::new(
      "custom;cache",
      1000,
      [FeatureFlag::UseFastMode],
      scrape_fn(move |meta, attempt| {
        calls.fetch_add(1, Ordering::SeqCst);
        recorded
          .lock()
          .expect("attempts")
          .push(("cache", attempt.request.clone()));
        let mode = mode.load(Ordering::SeqCst);
        let hit = mode == 0;
        if hit {
          attempt.record_cache_hit("2026-01-02T03:04:05.000Z");
        }
        let result = html_result(
          &meta.url,
          "<html><body><main><p>Cached content</p></main></body></html>",
        );
        Box::pin(async move {
          if hit {
            Ok(result)
          } else {
            Err(ScrapeFailure::EngineUnsuccessful {
              engine: "custom;cache".to_string(),
            })
          }
        })
      }),
    )
    .cache(true),
  );
  let calls = Arc::clone(&fallback_calls);
  let recorded = Arc::clone(&attempts);
  engine_registry::register(ContributedEngine::new(
    "custom;fallback",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(move |meta, attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      recorded
        .lock()
        .expect("attempts")
        .push(("fallback", attempt.request.clone()));
      let result = html_result(
        &meta.url,
        "<html><body><main><p>Fresh content</p></main></body></html>",
      );
      Box::pin(async move { Ok(result) })
    }),
  ));

  // Cache hit: cache engine first, metadata cacheState=hit + cachedAt.
  let document = scrape(
    "cache-hit".to_string(),
    "https://example.com/cache".to_string(),
    ScrapeOptions::default(),
    InternalOptions {
      max_age: Some(60_000),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("cache hit");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Cached content"))
  );
  assert_eq!(document.metadata.cache_state, Some(CacheState::Hit));
  assert_eq!(
    document.metadata.cached_at.as_deref(),
    Some("2026-01-02T03:04:05.000Z")
  );
  assert_eq!(cache_calls.load(Ordering::SeqCst), 1);
  assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
  {
    let attempts = attempts.lock().expect("attempts");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].0, "cache");
    assert!(attempts[0].1.cache_eligible);
    assert_eq!(attempts[0].1.profile, None);
  }

  // Cache miss/error: falls through to fallback, metadata cacheState=miss.
  cache_mode.store(1, Ordering::SeqCst);
  attempts.lock().expect("attempts").clear();
  let document = scrape(
    "cache-miss".to_string(),
    "https://example.com/cache".to_string(),
    ScrapeOptions::default(),
    InternalOptions {
      max_age: Some(60_000),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("cache miss falls back");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Fresh content"))
  );
  assert_eq!(document.metadata.cache_state, Some(CacheState::Miss));
  assert_eq!(document.metadata.cached_at, None);
  assert_eq!(cache_calls.load(Ordering::SeqCst), 2);
  assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);

  // Custom headers exclude cache engines and are visible in the attempt context.
  attempts.lock().expect("attempts").clear();
  let mut headers = BTreeMap::new();
  headers.insert("X-Api-Key".to_string(), "secret".to_string());
  let document = scrape(
    "cache-headers".to_string(),
    "https://example.com/cache".to_string(),
    ScrapeOptions {
      headers: Some(headers),
      ..ScrapeOptions::default()
    },
    InternalOptions {
      max_age: Some(60_000),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("custom headers bypass cache");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Fresh content"))
  );
  assert_eq!(cache_calls.load(Ordering::SeqCst), 2);
  assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);
  {
    let attempts = attempts.lock().expect("attempts");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].0, "fallback");
    assert!(!attempts[0].1.cache_eligible);
    assert!(attempts[0].1.custom_request_context);
  }

  // maxAge 0 excludes cache engines.
  attempts.lock().expect("attempts").clear();
  let _ = scrape(
    "cache-fresh".to_string(),
    "https://example.com/cache".to_string(),
    ScrapeOptions::default(),
    InternalOptions {
      max_age: Some(0),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("fresh scrape bypasses cache");
  assert_eq!(cache_calls.load(Ordering::SeqCst), 2);
  assert_eq!(fallback_calls.load(Ordering::SeqCst), 3);

  // Incompatible profile: neither plain engine supports the profile, so the
  // scrape fails until a profile-capable engine is registered.
  let failure = scrape(
    "cache-profile-fail".to_string(),
    "https://example.com/profile".to_string(),
    ScrapeOptions::default(),
    InternalOptions {
      profile: Some("user-profile".to_string()),
      max_age: Some(60_000),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect_err("profile excludes anonymous engines");
  assert!(matches!(failure, ScrapeFailure::NoEnginesLeft { .. }));

  let profile_calls = Arc::new(AtomicUsize::new(0));
  let profile_recorded = Arc::clone(&attempts);
  let calls = Arc::clone(&profile_calls);
  engine_registry::register(
    ContributedEngine::new(
      "custom;profile",
      50,
      Vec::<FeatureFlag>::new(),
      scrape_fn(move |meta, attempt| {
        calls.fetch_add(1, Ordering::SeqCst);
        profile_recorded
          .lock()
          .expect("attempts")
          .push(("profile", attempt.request.clone()));
        let result = html_result(
          &meta.url,
          "<html><body><main><p>Authenticated content</p></main></body></html>",
        );
        Box::pin(async move { Ok(result) })
      }),
    )
    .supports_profile(true),
  );
  attempts.lock().expect("attempts").clear();
  let document = scrape(
    "cache-profile-ok".to_string(),
    "https://example.com/profile".to_string(),
    ScrapeOptions::default(),
    InternalOptions {
      profile: Some("user-profile".to_string()),
      max_age: Some(60_000),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("profile-capable engine selected");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Authenticated content"))
  );
  assert_eq!(profile_calls.load(Ordering::SeqCst), 1);
  assert_eq!(cache_calls.load(Ordering::SeqCst), 2);
  {
    let attempts = attempts.lock().expect("attempts");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].0, "profile");
    assert_eq!(attempts[0].1.profile.as_deref(), Some("user-profile"));
    assert!(!attempts[0].1.cache_eligible);
  }
  clear_globals();
}

#[tokio::test]
async fn contributed_overlapping_engines_order_hit_miss_error_and_overrides() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let config = base_config();
  let mode = Arc::new(AtomicU8::new(0)); // 0 hit, 1 miss, 2 error
  let order = Arc::new(Mutex::new(Vec::new()));
  let alpha_calls = Arc::new(AtomicUsize::new(0));
  let beta_calls = Arc::new(AtomicUsize::new(0));

  let mode_clone = Arc::clone(&mode);
  let order_clone = Arc::clone(&order);
  let calls = Arc::clone(&alpha_calls);
  engine_registry::register(ContributedEngine::new(
    "custom;alpha",
    30,
    [FeatureFlag::UseFastMode],
    scrape_fn(move |meta, _attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      order_clone.lock().expect("order").push("alpha");
      let mode = mode_clone.load(Ordering::SeqCst);
      let result = html_result(
        &meta.url,
        "<html><body><main><p>Alpha content</p></main></body></html>",
      );
      Box::pin(async move {
        match mode {
          0 => Ok(result),
          1 => Err(ScrapeFailure::EngineUnsuccessful {
            engine: "custom;alpha".to_string(),
          }),
          _ => Err(ScrapeFailure::UpstreamConnection),
        }
      })
    }),
  ));
  let order_clone = Arc::clone(&order);
  let calls = Arc::clone(&beta_calls);
  engine_registry::register(ContributedEngine::new(
    "custom;beta",
    20,
    [FeatureFlag::UseFastMode],
    scrape_fn(move |meta, _attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      order_clone.lock().expect("order").push("beta");
      let result = html_result(
        &meta.url,
        "<html><body><main><p>Beta content</p></main></body></html>",
      );
      Box::pin(async move { Ok(result) })
    }),
  ));
  let fast_options = ScrapeOptions {
    fast_mode: true,
    timeout: Some(5_000),
    ..ScrapeOptions::default()
  };

  // Hit: higher-quality overlapping engine wins and beta is never called.
  let document = scrape(
    "overlap-hit".to_string(),
    "https://example.com/overlap".to_string(),
    fast_options.clone(),
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("alpha hit");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Alpha content"))
  );
  assert_eq!(alpha_calls.load(Ordering::SeqCst), 1);
  assert_eq!(beta_calls.load(Ordering::SeqCst), 0);
  assert_eq!(*order.lock().expect("order"), vec!["alpha"]);

  // Miss: alpha declines, beta runs next and wins.
  mode.store(1, Ordering::SeqCst);
  order.lock().expect("order").clear();
  let document = scrape(
    "overlap-miss".to_string(),
    "https://example.com/overlap".to_string(),
    fast_options.clone(),
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("beta wins after alpha miss");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Beta content"))
  );
  assert_eq!(*order.lock().expect("order"), vec!["alpha", "beta"]);

  // Error: alpha errors, beta runs next and wins.
  mode.store(2, Ordering::SeqCst);
  order.lock().expect("order").clear();
  let document = scrape(
    "overlap-error".to_string(),
    "https://example.com/overlap".to_string(),
    fast_options.clone(),
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("beta wins after alpha error");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Beta content"))
  );
  assert_eq!(*order.lock().expect("order"), vec!["alpha", "beta"]);

  // Last-wins replacement: re-registering custom;alpha replaces its handler.
  let replacement_calls = Arc::new(AtomicUsize::new(0));
  let calls = Arc::clone(&replacement_calls);
  engine_registry::register(ContributedEngine::new(
    "custom;alpha",
    60,
    [FeatureFlag::UseFastMode],
    scrape_fn(move |meta, _attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      let result = html_result(
        &meta.url,
        "<html><body><main><p>Alpha replacement</p></main></body></html>",
      );
      Box::pin(async move { Ok(result) })
    }),
  ));
  mode.store(0, Ordering::SeqCst);
  let document = scrape(
    "overlap-replace".to_string(),
    "https://example.com/overlap".to_string(),
    fast_options.clone(),
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("replacement wins");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Alpha replacement"))
  );
  assert_eq!(replacement_calls.load(Ordering::SeqCst), 1);
  assert_eq!(alpha_calls.load(Ordering::SeqCst), 3);

  // Explicit-only engine stays out of the normal waterfall but honors forcing.
  let explicit_calls = Arc::new(AtomicUsize::new(0));
  let calls = Arc::clone(&explicit_calls);
  engine_registry::register(
    ContributedEngine::new(
      "custom;explicit",
      2000,
      Vec::<FeatureFlag>::new(),
      scrape_fn(move |meta, _attempt| {
        calls.fetch_add(1, Ordering::SeqCst);
        let result = html_result(
          &meta.url,
          "<html><body><main><p>Explicit content</p></main></body></html>",
        );
        Box::pin(async move { Ok(result) })
      }),
    )
    .explicit_only(true),
  );
  let _ = scrape(
    "overlap-normal".to_string(),
    "https://example.com/overlap".to_string(),
    ScrapeOptions {
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("normal scrape ignores explicit-only");
  assert_eq!(explicit_calls.load(Ordering::SeqCst), 0);

  let document = scrape(
    "overlap-forced".to_string(),
    "https://example.com/overlap".to_string(),
    ScrapeOptions {
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions {
      extra_force_engines: vec!["custom;explicit".to_string()],
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("forced explicit-only engine");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Explicit content"))
  );
  assert_eq!(explicit_calls.load(Ordering::SeqCst), 1);

  // Disabled provider never enters selection.
  let disabled_calls = Arc::new(AtomicUsize::new(0));
  let calls = Arc::clone(&disabled_calls);
  engine_registry::register(
    ContributedEngine::new(
      "custom;disabled",
      5000,
      Vec::<FeatureFlag>::new(),
      scrape_fn(move |meta, _attempt| {
        calls.fetch_add(1, Ordering::SeqCst);
        let result = html_result(&meta.url, "<html><body><p>Disabled</p></body></html>");
        Box::pin(async move { Ok(result) })
      }),
    )
    .enabled(|| false),
  );
  let _ = scrape(
    "overlap-disabled".to_string(),
    "https://example.com/overlap".to_string(),
    ScrapeOptions {
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("disabled provider skipped");
  assert_eq!(disabled_calls.load(Ordering::SeqCst), 0);
  clear_globals();
}

#[tokio::test]
async fn engine_metadata_exposes_capabilities_enablement_and_cache() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let mut config = base_config();
  engine_registry::register(
    ContributedEngine::new(
      "custom;off",
      100,
      [FeatureFlag::UseFastMode],
      scrape_fn(|_, _| Box::pin(async { Ok(EngineScrapeResult::default()) })),
    )
    .enabled(|| false),
  );
  engine_registry::register(
    ContributedEngine::new(
      "custom;cache",
      100,
      [FeatureFlag::WaitForSelector],
      scrape_fn(|_, _| Box::pin(async { Ok(EngineScrapeResult::default()) })),
    )
    .cache(true)
    .supports_profile(true),
  );
  engine_registry::register(ContributedEngine::new(
    "custom;fast",
    40,
    [FeatureFlag::UseFastMode],
    scrape_fn(|_, _| Box::pin(async { Ok(EngineScrapeResult::default()) })),
  ));
  engine_registry::register(ContributedEngine::new(
    "custom;browser",
    30,
    [FeatureFlag::WaitFor, FeatureFlag::WaitForSelector],
    scrape_fn(|_, _| Box::pin(async { Ok(EngineScrapeResult::default()) })),
  ));

  let meta = ScrapeMeta::new(
    "meta-job".to_string(),
    "https://example.com".to_string(),
    ScrapeOptions::default(),
    InternalOptions::default(),
  )
  .with_config(&config);
  let metadata = meta.engine_metadata(&config);
  let find = |name: &str| {
    metadata
      .iter()
      .find(|entry| entry.name == name)
      .unwrap_or_else(|| panic!("metadata for {name}"))
  };
  let fetch = find("fetch");
  assert!(fetch.enabled);
  assert!(!fetch.cache);
  assert!(!fetch.file_only);
  assert!(fetch.features.contains(&FeatureFlag::UseFastMode));
  assert!(fetch.features.contains(&FeatureFlag::SkipTlsVerification));
  assert_eq!(fetch.method, "scrapeURLWithFetch");
  let pdf = find("pdf");
  assert!(pdf.enabled);
  assert!(pdf.file_only);
  assert!(pdf.features.contains(&FeatureFlag::Pdf));
  assert_eq!(pdf.method, "scrapePDF");
  let playwright = find("playwright");
  assert!(!playwright.enabled);
  assert_eq!(playwright.quality, 20);
  let image = find("image");
  assert!(!image.enabled);
  assert!(image.file_only);
  assert!(!find("custom;off").enabled);
  let cache = find("custom;cache");
  assert!(cache.cache);
  assert!(cache.supports_profile);
  assert!(cache.contributed);
  assert!(cache.enabled);
  assert!(cache.features.contains(&FeatureFlag::WaitForSelector));
  let fast = find("custom;fast");
  assert!(fast.enabled);
  assert_eq!(fast.quality, 40);

  // Feature toggled: fastMode selects the overlapping contributed engine
  // ahead of fetch by support score then quality.
  let fast_meta = ScrapeMeta::new(
    "fast".to_string(),
    "https://example.com".to_string(),
    ScrapeOptions {
      fast_mode: true,
      ..ScrapeOptions::default()
    },
    InternalOptions {
      max_age: Some(0),
      ..InternalOptions::default()
    },
  )
  .with_config(&config);
  let list: Vec<String> = fast_meta
    .fallback_list(&config)
    .expect("fallback list")
    .into_iter()
    .map(|entry| entry.engine)
    .collect();
  assert_eq!(list.first().map(String::as_str), Some("custom;fast"));
  assert!(list.contains(&"fetch".to_string()));
  assert!(!list.contains(&"custom;off".to_string()));
  assert!(!list.contains(&"custom;cache".to_string()));

  // Feature toggled: waitForSelector selects only the capable browser engine
  // when one is registered.
  let selector_meta = ScrapeMeta::new(
    "selector".to_string(),
    "https://example.com".to_string(),
    ScrapeOptions {
      wait_for: WaitFor::Selector("#ready".to_string()),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
  )
  .with_config(&config);
  let list: Vec<String> = selector_meta
    .fallback_list(&config)
    .expect("selector fallback list")
    .into_iter()
    .map(|entry| entry.engine)
    .collect();
  assert_eq!(list, vec!["custom;browser"]);

  // Enablement toggles: image OCR, playwright URL and wikipedia credentials.
  config.image_ocr_enabled = true;
  config.playwright_microservice_url = Some("http://localhost:3003/scrape".to_string());
  config.wikipedia_enterprise_username = Some("user".to_string());
  config.wikipedia_enterprise_password = Some("pass".to_string());
  let wiki_meta = ScrapeMeta::new(
    "wiki".to_string(),
    "https://en.wikipedia.org/wiki/Rust".to_string(),
    ScrapeOptions::default(),
    InternalOptions::default(),
  )
  .with_config(&config);
  let metadata = wiki_meta.engine_metadata(&config);
  let find = |name: &str| {
    metadata
      .iter()
      .find(|entry| entry.name == name)
      .unwrap_or_else(|| panic!("metadata for {name}"))
  };
  assert!(find("image").enabled);
  assert!(find("playwright").enabled);
  assert!(find("wikipedia").enabled);

  let non_wiki_meta = ScrapeMeta::new(
    "non-wiki".to_string(),
    "https://example.com".to_string(),
    ScrapeOptions::default(),
    InternalOptions::default(),
  )
  .with_config(&config);
  let metadata = non_wiki_meta.engine_metadata(&config);
  assert!(
    !metadata
      .iter()
      .find(|entry| entry.name == "wikipedia")
      .expect("wikipedia metadata")
      .enabled
  );
  clear_globals();
}

#[tokio::test]
async fn combined_formats_and_observer_ordering() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let config = base_config();
  let calls = Arc::new(AtomicUsize::new(0));
  let html = "<html><head><title>Combo</title><link rel=\"canonical\" href=\"/combo\"><meta name=\"description\" content=\"Desc\"></head><body><main><h1>Combo Page</h1><p>Hello <a href=\"/docs\">docs</a> <img src=\"/pic.png\"> mail@example.com +1 (415) 555-0199</p><div class=\"item\" data-price=\"42\"><span class=\"name\">Widget</span><span class=\"price\" data-price=\"42\">42</span></div></main></body></html>";
  engine_registry::register(ok_html_engine(
    "custom;combo",
    10,
    &[],
    html,
    Arc::clone(&calls),
  ));
  let (hook, trace, finished) = RecordingHooks::new(RecordedHook::Success);
  hooks::replace(Arc::new(hook));
  let options = ScrapeOptions {
    formats: vec![
      Format::markdown(),
      Format::Html,
      Format::RawHtml,
      Format::Links {
        include_text: false,
      },
      Format::images(),
      Format::Emails,
      Format::PhoneNumbers,
      Format::Parse {
        rules: serde_json::json!({
          "items": {
            "selector": "div.item",
            "type": "list",
            "output": { "name": "span.name", "price": "span.price@data-price" }
          }
        }),
      },
      Format::Attributes {
        selectors: vec![AttributeSelector {
          selector: "div.item".to_string(),
          attribute: "price".to_string(),
        }],
      },
    ],
    timeout: Some(5_000),
    ..ScrapeOptions::default()
  };
  let document = scrape(
    "combo-job".to_string(),
    "https://example.com/combo".to_string(),
    options,
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("combined formats scrape");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Combo Page"))
  );
  assert!(
    document
      .html
      .as_deref()
      .is_some_and(|html| html.contains("Combo Page"))
  );
  assert!(document.raw_html.is_some());
  assert_eq!(
    document.links,
    Some(vec!["https://example.com/docs".to_string()])
  );
  assert_eq!(
    document.images,
    Some(vec!["https://example.com/pic.png".to_string()])
  );
  assert_eq!(document.emails, Some(vec!["mail@example.com".to_string()]));
  assert!(
    document
      .phone_numbers
      .as_deref()
      .is_some_and(|phones| phones.contains(&"+14155550199".to_string()))
  );
  assert_eq!(
    document.parsed,
    Some(serde_json::json!({
      "items": [{"name": "Widget", "price": "42"}]
    }))
  );
  assert!(document.attributes.as_deref().is_some_and(|attributes| {
    attributes
      .iter()
      .any(|attribute| attribute.values.contains(&"42".to_string()))
  }));
  assert_eq!(document.metadata.scrape_id.as_deref(), Some("combo-job"));
  assert_eq!(document.metadata.title.as_deref(), Some("Combo"));
  assert_eq!(document.metadata.description.as_deref(), Some("Desc"));
  assert_eq!(
    document.metadata.markdown_source,
    Some(MarkdownSource::HtmlConversion)
  );
  let expected_order: Vec<String> = [
    "scrape.start",
    "scrape.engines.select",
    "scrape.fetched",
    "scrape.html.clean",
    "scrape.document.markdown",
    "scrape.document.derived",
    "scrape.document.extracted",
    "scrape.document.final",
    "scrape.finished",
  ]
  .into_iter()
  .map(str::to_string)
  .collect();
  assert_eq!(*trace.lock().expect("trace"), expected_order);
  assert_eq!(finished.lock().expect("finished").len(), 1);
  clear_globals();
}

#[tokio::test]
async fn markdown_negotiation_source_availability_and_filters() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let config = base_config();
  let captured = Arc::new(Mutex::new(Vec::<BTreeMap<String, String>>::new()));
  let content_type = Arc::new(Mutex::new("text/html; charset=utf-8".to_string()));
  let body = Arc::new(Mutex::new(String::new()));
  let captured_clone = Arc::clone(&captured);
  let content_type_clone = Arc::clone(&content_type);
  let body_clone = Arc::clone(&body);
  engine_registry::register(ContributedEngine::new(
    "custom;content",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(move |meta, _attempt| {
      captured_clone
        .lock()
        .expect("captured")
        .push(meta.options.headers.clone().unwrap_or_default());
      let mut result = html_result(&meta.url, &body_clone.lock().expect("body"));
      result.content_type = Some(content_type_clone.lock().expect("content type").clone());
      Box::pin(async move { Ok(result) })
    }),
  ));

  let markdown_filtered = MarkdownOptions {
    include_links: Some(false),
    include_images: Some(false),
    source_preference: Some(vec![
      MarkdownSource::MarkdownDirect,
      MarkdownSource::HtmlConversion,
    ]),
  };
  let raw_md = "# Direct Doc\n\nSee [API Reference](https://example.com/api) ![diagram](https://example.com/d.png) and `[keep](https://example.com)`.";
  *body.lock().expect("body") = raw_md.to_string();
  *content_type.lock().expect("content type") = "text/markdown; charset=utf-8".to_string();
  let document = scrape(
    "md-direct".to_string(),
    "https://example.com/docs.md".to_string(),
    ScrapeOptions {
      formats: vec![
        Format::Markdown(markdown_filtered.clone()),
        Format::Links {
          include_text: false,
        },
      ],
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("direct markdown");
  assert_eq!(
    document.metadata.markdown_source,
    Some(MarkdownSource::MarkdownDirect)
  );
  let markdown = document.markdown.as_deref().unwrap_or_default();
  assert!(markdown.contains("API Reference"), "{markdown}");
  assert!(!markdown.contains("https://example.com/api"), "{markdown}");
  assert!(!markdown.contains("d.png"), "{markdown}");
  assert!(
    markdown.contains("`[keep](https://example.com)`"),
    "{markdown}"
  );
  assert_eq!(
    document.links,
    Some(vec!["https://example.com/api".to_string()])
  );
  assert_eq!(
    captured.lock().expect("captured")[0]
      .get("Accept")
      .map(String::as_str),
    Some("text/markdown, text/x-markdown;q=0.9, text/html;q=0.8, */*;q=0.5")
  );

  // HTML page with markdown-direct preferred falls back to HTML conversion,
  // preserves the links format and emits the negotiated Accept header.
  let html_body = "<html><body><main><p>Read <a href=\"/docs\">the docs</a> and see <img src=\"/hero.png\" alt=\"Hero\">.</p></main></body></html>";
  *body.lock().expect("body") = html_body.to_string();
  *content_type.lock().expect("content type") = "text/html; charset=utf-8".to_string();
  captured.lock().expect("captured").clear();
  let document = scrape(
    "md-html".to_string(),
    "https://example.com/article".to_string(),
    ScrapeOptions {
      formats: vec![
        Format::Markdown(markdown_filtered.clone()),
        Format::Links {
          include_text: false,
        },
      ],
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("html conversion fallback");
  assert_eq!(
    document.metadata.markdown_source,
    Some(MarkdownSource::HtmlConversion)
  );
  let markdown = document.markdown.as_deref().unwrap_or_default();
  assert!(markdown.contains("the docs"), "{markdown}");
  assert!(!markdown.contains("https://example.com/docs"), "{markdown}");
  assert!(!markdown.contains("hero.png"), "{markdown}");
  assert_eq!(
    document.links,
    Some(vec!["https://example.com/docs".to_string()])
  );
  assert_eq!(
    captured.lock().expect("captured")[0]
      .get("Accept")
      .map(String::as_str),
    Some("text/markdown, text/x-markdown;q=0.9, text/html;q=0.8, */*;q=0.5")
  );

  // Caller-provided Accept header wins case-insensitively.
  captured.lock().expect("captured").clear();
  let mut headers = BTreeMap::new();
  headers.insert("accept".to_string(), "application/octet-stream".to_string());
  let _ = scrape(
    "md-accept".to_string(),
    "https://example.com/article".to_string(),
    ScrapeOptions {
      headers: Some(headers),
      formats: vec![Format::Markdown(MarkdownOptions {
        source_preference: Some(vec![MarkdownSource::MarkdownDirect]),
        ..Default::default()
      })],
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect_err("strict markdown-direct rejects HTML");
  {
    let captured_headers = captured.lock().expect("captured");
    assert_eq!(
      captured_headers[0].get("accept").map(String::as_str),
      Some("application/octet-stream")
    );
    assert!(!captured_headers[0].keys().any(|key| key == "Accept"));
  }

  // Strict markdown-direct preference rejects an HTML page.
  let failure = scrape(
    "md-unavailable".to_string(),
    "https://example.com/article".to_string(),
    ScrapeOptions {
      formats: vec![Format::Markdown(MarkdownOptions {
        source_preference: Some(vec![MarkdownSource::MarkdownDirect]),
        ..Default::default()
      })],
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect_err("HTML cannot satisfy markdown-direct-only");
  assert!(matches!(
    failure,
    ScrapeFailure::MarkdownNotAvailable { .. }
  ));
  assert_eq!(
    failure.code().map(|code| code.as_str()),
    Some("SCRAPE_MARKDOWN_NOT_AVAILABLE")
  );
  clear_globals();
}

fn messages_for_markdown<'a>(
  request: &'a serde_json::Value,
  needle: &str,
) -> Option<&'a Vec<serde_json::Value>> {
  let messages = request.get("messages")?.as_array()?;
  let matches = messages.iter().any(|message| {
    message
      .get("content")
      .and_then(|content| content.as_str())
      .is_some_and(|content| content.contains(needle))
  });
  matches.then_some(messages)
}

fn system_prompt(request: &serde_json::Value) -> Option<&str> {
  request
    .get("messages")?
    .as_array()?
    .iter()
    .find(|message| message.get("role").and_then(|role| role.as_str()) == Some("system"))
    .and_then(|message| message.get("content"))
    .and_then(|content| content.as_str())
}

#[tokio::test]
async fn json_grounding_scoped_two_owners_and_deterministic_prompt_capture() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let mock = start_mock_llm(0, "{\"name\":\"ok\"}").await;
  let mut config = base_config();
  config.openai_api_key = Some("test-key".to_string());
  config.openai_base_url = Some(mock.base_url.clone());
  let calls = Arc::new(AtomicUsize::new(0));
  engine_registry::register(ContributedEngine::new(
    "custom;llm",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(move |meta, _attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      let result = html_result(
        &meta.url,
        &format!(
          "<html><body><main><p>Unique page body for {}</p></main></body></html>",
          meta.url
        ),
      );
      Box::pin(async move { Ok(result) })
    }),
  ));

  // Two owners share one configuration with conflicting scoping: global off,
  // team-a explicitly listed, team-b unlisted.
  let shared_config = JsonGroundingConfig {
    global: Some(false),
    team_ids: Some(vec!["team-a".to_string()]),
    rollout_percent: 0.0,
  };
  let options = ScrapeOptions {
    formats: vec![json_format()],
    timeout: Some(10_000),
    ..ScrapeOptions::default()
  };
  let internal_for = |team: &str, function_id: Option<&str>| InternalOptions {
    team_id: team.to_string(),
    llm_function_id: function_id.map(str::to_string),
    json_grounding: Some(shared_config.clone()),
    ..InternalOptions::default()
  };
  let team_a = scrape(
    "ground-a".to_string(),
    "https://a.example/page-a".to_string(),
    options.clone(),
    internal_for("team-a", None),
    &config,
  );
  let team_b = scrape(
    "ground-b".to_string(),
    "https://b.example/page-b".to_string(),
    options.clone(),
    internal_for("team-b", None),
    &config,
  );
  let (a, b) = tokio::join!(team_a, team_b);
  assert_eq!(
    a.expect("team a json").json,
    Some(serde_json::json!({"name": "ok"}))
  );
  assert_eq!(
    b.expect("team b json").json,
    Some(serde_json::json!({"name": "ok"}))
  );

  let requests = mock.requests.lock().expect("requests").clone();
  assert_eq!(requests.len(), 2);
  let request_a = requests
    .iter()
    .find(|request| messages_for_markdown(request, "page-a").is_some())
    .expect("request for page-a");
  let request_b = requests
    .iter()
    .find(|request| messages_for_markdown(request, "page-b").is_some())
    .expect("request for page-b");
  assert_eq!(system_prompt(request_a), Some(JSON_GROUNDING_SYSTEM_PROMPT));
  assert_eq!(system_prompt(request_b), None);
  assert_eq!(
    JSON_GROUNDING_SYSTEM_PROMPT,
    "You extract structured data from one web page. The page is in the user message.\n\nFill each field only with what the page states:\n- Copy values from the page. Do not use outside knowledge, and do not infer, guess or complete a value the page does not give.\n- When the page does not state a value for a field, leave the field empty: an empty string for text, an empty list for a list, null where the schema allows it. Never write a placeholder such as \"N/A\", \"unknown\", \"none\" or \"not specified\".\n- When the page is an error page, a sign-in or consent page, a captcha or has no real content, leave every field empty."
  );

  // Deterministic repeat: same owner and input produce the same outbound prompt.
  mock.requests.lock().expect("requests").clear();
  let _ = scrape(
    "ground-a-repeat".to_string(),
    "https://a.example/page-a".to_string(),
    options.clone(),
    internal_for("team-a", None),
    &config,
  )
  .await
  .expect("repeat json");
  let repeat_requests = mock.requests.lock().expect("requests").clone();
  assert_eq!(repeat_requests.len(), 1);
  assert_eq!(&repeat_requests[0], request_a);

  // Feature-owned prompts suppress the default grounding prompt even for a
  // listed team.
  mock.requests.lock().expect("requests").clear();
  let _ = scrape(
    "ground-a-feature".to_string(),
    "https://a.example/page-a".to_string(),
    options.clone(),
    internal_for("team-a", Some("search-judge")),
    &config,
  )
  .await
  .expect("feature json");
  let feature_requests = mock.requests.lock().expect("requests").clone();
  assert_eq!(feature_requests.len(), 1);
  assert_eq!(system_prompt(&feature_requests[0]), None);

  // Conflicting global flag on: enables the unlisted owner too.
  let global_on = JsonGroundingConfig {
    global: Some(true),
    team_ids: None,
    rollout_percent: 0.0,
  };
  mock.requests.lock().expect("requests").clear();
  let _ = scrape(
    "ground-b-global".to_string(),
    "https://b.example/page-b".to_string(),
    options,
    InternalOptions {
      team_id: "team-b".to_string(),
      json_grounding: Some(global_on),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("global json");
  let global_requests = mock.requests.lock().expect("requests").clone();
  assert_eq!(global_requests.len(), 1);
  assert_eq!(
    system_prompt(&global_requests[0]),
    Some(JSON_GROUNDING_SYSTEM_PROMPT)
  );
  clear_globals();
}

#[tokio::test]
async fn model_timeout_before_after_primary_and_engine_deadline() {
  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let mock = start_mock_llm(3_000, "{\"name\":\"late\"}").await;
  let mut config = base_config();
  config.openai_api_key = Some("test-key".to_string());
  config.openai_base_url = Some(mock.base_url.clone());
  let engine_delay_ms = Arc::new(AtomicUsize::new(0));
  let delay = Arc::clone(&engine_delay_ms);
  engine_registry::register(ContributedEngine::new(
    "custom;primary",
    10,
    Vec::<FeatureFlag>::new(),
    scrape_fn(move |meta, _attempt| {
      let delay = delay.load(Ordering::SeqCst) as u64;
      let result = html_result(
        &meta.url,
        "<html><body><main><p>Primary content for extraction</p></main></body></html>",
      );
      Box::pin(async move {
        if delay > 0 {
          tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Ok(result)
      })
    }),
  ));

  // Model timeout after primary extraction: markdown is preserved, json is
  // reported as timed out, metadata marks the partial result.
  let options_after = ScrapeOptions {
    formats: vec![Format::markdown(), json_format()],
    timeout: Some(350),
    timeout_behavior: Some(TimeoutBehavior::ReturnPartial),
    ..ScrapeOptions::default()
  };
  let started = Instant::now();
  let document = scrape(
    "timeout-after-primary".to_string(),
    "https://example.com/partial".to_string(),
    options_after.clone(),
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("partial result preserved after primary extraction");
  let elapsed = started.elapsed();
  assert!(
    elapsed < Duration::from_millis(1_500),
    "elapsed {elapsed:?}"
  );
  assert_eq!(document.metadata.status_code, 200);
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Primary content"))
  );
  assert!(document.json.is_none());
  assert!(document.html.is_none());
  assert!(document.raw_html.is_none());
  assert_eq!(document.metadata.partial, Some(true));
  assert_eq!(
    document.metadata.timed_out_formats,
    Some(vec!["json".to_string()])
  );
  assert!(
    document
      .warning
      .as_deref()
      .is_some_and(|warning| warning.contains("Partial result returned"))
  );

  // Engine deadline propagation: the engine consumes part of the request
  // timeout and the LLM step only gets the remaining budget.
  engine_delay_ms.store(220, Ordering::SeqCst);
  let started = Instant::now();
  let document = scrape(
    "timeout-engine-deadline".to_string(),
    "https://example.com/partial".to_string(),
    options_after.clone(),
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("remaining engine deadline applies to model step");
  let elapsed = started.elapsed();
  assert!(
    elapsed < Duration::from_millis(1_500),
    "elapsed {elapsed:?}"
  );
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Primary content"))
  );
  assert_eq!(
    document.metadata.timed_out_formats,
    Some(vec!["json".to_string()])
  );
  engine_delay_ms.store(0, Ordering::SeqCst);

  // Model timeout before any primary requested output: the scrape fails with
  // SCRAPE_TIMEOUT instead of returning an empty partial document.
  let options_before = ScrapeOptions {
    formats: vec![json_format()],
    timeout: Some(350),
    timeout_behavior: Some(TimeoutBehavior::ReturnPartial),
    ..ScrapeOptions::default()
  };
  let started = Instant::now();
  let failure = scrape(
    "timeout-before-primary".to_string(),
    "https://example.com/partial".to_string(),
    options_before,
    InternalOptions::default(),
    &config,
  )
  .await
  .expect_err("no primary output means timeout error");
  assert!(started.elapsed() < Duration::from_millis(1_500));
  assert!(matches!(
    failure,
    ScrapeFailure::Timeout { processing: None }
  ));
  assert_eq!(
    failure.code().map(|code| code.as_str()),
    Some("SCRAPE_TIMEOUT")
  );

  // Default timeoutBehavior=fail also propagates the model timeout.
  let failure = scrape(
    "timeout-fail-default".to_string(),
    "https://example.com/partial".to_string(),
    ScrapeOptions {
      formats: vec![Format::markdown(), json_format()],
      timeout: Some(350),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect_err("fail timeout behavior returns timeout error");
  assert!(matches!(
    failure,
    ScrapeFailure::Timeout { processing: None }
  ));
  clear_globals();
}

#[tokio::test]
async fn network_format_selects_network_capable_engine_and_preserves_capture() {
  use firecrawl_types::document::NetworkResponse;
  use firecrawl_types::options::NetworkOptions;

  let _guard = TEST_LOCK.lock().await;
  clear_globals();
  let config = base_config();
  let non_network_calls = Arc::new(AtomicUsize::new(0));
  let network_calls = Arc::new(AtomicUsize::new(0));

  // A higher-quality engine without network support must be dropped by the
  // network candidate filter; otherwise it would win the waterfall and the
  // request would fail with no network output.
  engine_registry::register(ok_html_engine(
    "custom;fast",
    100,
    &[FeatureFlag::UseFastMode],
    "<html><body>wrong engine</body></html>",
    Arc::clone(&non_network_calls),
  ));

  let calls = Arc::clone(&network_calls);
  engine_registry::register(ContributedEngine::new(
    "custom;network",
    10,
    [FeatureFlag::Network],
    scrape_fn(move |meta, _attempt| {
      calls.fetch_add(1, Ordering::SeqCst);
      let captured = if meta.options.has_format("markdown") {
        vec![NetworkResponse {
          url: "https://example.com/data/stock".to_string(),
          status: 200,
          content_type: Some("application/json".to_string()),
          body: "{\"n\":137}".to_string(),
          encoding: "utf8".to_string(),
        }]
      } else {
        Vec::new()
      };
      let url = meta.url.clone();
      Box::pin(async move {
        Ok(EngineScrapeResult {
          url,
          html: "<html><body><main><h1>Fixture</h1><p>Count 137</p></main></body></html>"
            .to_string(),
          status_code: 200,
          network: Some(captured),
          ..EngineScrapeResult::default()
        })
      })
    }),
  ));

  let network_format = Format::Network(NetworkOptions {
    urls: vec!["https://example.com/data/*".to_string()],
  });
  let document = scrape(
    "network-combined".to_string(),
    "https://example.com/".to_string(),
    ScrapeOptions {
      formats: vec![Format::markdown(), network_format.clone()],
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("combined network scrape must not fail with empty engines");
  assert_eq!(non_network_calls.load(Ordering::SeqCst), 0);
  assert_eq!(network_calls.load(Ordering::SeqCst), 1);
  let network = document.network.expect("captured network responses");
  assert_eq!(network.len(), 1);
  assert_eq!(network[0].url, "https://example.com/data/stock");
  assert_eq!(network[0].status, 200);
  assert_eq!(network[0].encoding, "utf8");
  assert_eq!(network[0].body, "{\"n\":137}");
  assert!(
    document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.contains("Count 137"))
  );

  // Network-only requests succeed with an empty capture array and no
  // Markdown, matching the capture-empty scenario.
  let document = scrape(
    "network-empty".to_string(),
    "https://example.com/".to_string(),
    ScrapeOptions {
      formats: vec![network_format],
      timeout: Some(5_000),
      ..ScrapeOptions::default()
    },
    InternalOptions::default(),
    &config,
  )
  .await
  .expect("network-only scrape with no matches must succeed");
  assert_eq!(non_network_calls.load(Ordering::SeqCst), 0);
  assert_eq!(network_calls.load(Ordering::SeqCst), 2);
  assert_eq!(document.network, Some(Vec::new()));
  assert!(document.markdown.is_none());
  clear_globals();
}
