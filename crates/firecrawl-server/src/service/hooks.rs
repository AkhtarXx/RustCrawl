//! Hook points: places where the service lets zero or more handlers take part
//! in what it is doing, ported from `apps/api/src/service/hooks.ts`.
//!
//! Each hook point has a fixed kind:
//!
//! * `observe` — the caller does not wait and cannot fail; handler errors are
//!   reported and isolated.
//! * `await` — the caller waits for handlers sequentially; a handler error
//!   propagates to the caller unless the hook point isolates errors
//!   (`process.stop`, which also runs in reverse registration order with a
//!   timeout).
//! * `transform` — like `await`, and each handler may return a replacement
//!   value (`None` keeps the current value).
//!
//! Payloads and info are JSON values so one registry can carry every one of
//! the 27 typed hook points; the static point table still fixes the kind,
//! timeout, isolation and ordering of each point. Handlers are async and the
//! returned futures are cancellable by dropping/aborting them.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use serde_json::Value;

/// Boxed future returned by every hook handler.
pub type HookFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// The default timeout of `process.stop` handlers (45 seconds upstream).
pub const PROCESS_STOP_TIMEOUT: Duration = Duration::from_secs(45);

/// The 27 hook points of the service, named as upstream names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HookPoint {
  ProcessStart,
  ProcessStop,
  RequestAccepted,
  RequestRejected,
  RequestResponding,
  RequestCompleted,
  JobEnqueued,
  ConcurrencyLimited,
  ScrapeStart,
  ScrapeEnginesSelect,
  ScrapeEngineFallback,
  ScrapeFetched,
  ScrapeHtmlClean,
  ScrapeDocumentMarkdown,
  ScrapeDocumentDerived,
  ScrapeDocumentExtracted,
  ScrapeDocumentFinal,
  ScrapeFinished,
  CrawlKickoff,
  CrawlLinks,
  CrawlFinished,
  MapCollect,
  MapFilter,
  MapFinished,
  SearchPlan,
  SearchResults,
  SearchFinished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
  Observe,
  Await,
  Transform,
}

impl HookKind {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Observe => "observe",
      Self::Await => "await",
      Self::Transform => "transform",
    }
  }
}

/// Static execution rules fixed per hook point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookPointSpec {
  pub kind: HookKind,
  pub timeout_ms: Option<u64>,
  pub isolate: bool,
  pub reverse: bool,
}

impl HookPoint {
  pub const ALL: [HookPoint; 27] = [
    HookPoint::ProcessStart,
    HookPoint::ProcessStop,
    HookPoint::RequestAccepted,
    HookPoint::RequestRejected,
    HookPoint::RequestResponding,
    HookPoint::RequestCompleted,
    HookPoint::JobEnqueued,
    HookPoint::ConcurrencyLimited,
    HookPoint::ScrapeStart,
    HookPoint::ScrapeEnginesSelect,
    HookPoint::ScrapeEngineFallback,
    HookPoint::ScrapeFetched,
    HookPoint::ScrapeHtmlClean,
    HookPoint::ScrapeDocumentMarkdown,
    HookPoint::ScrapeDocumentDerived,
    HookPoint::ScrapeDocumentExtracted,
    HookPoint::ScrapeDocumentFinal,
    HookPoint::ScrapeFinished,
    HookPoint::CrawlKickoff,
    HookPoint::CrawlLinks,
    HookPoint::CrawlFinished,
    HookPoint::MapCollect,
    HookPoint::MapFilter,
    HookPoint::MapFinished,
    HookPoint::SearchPlan,
    HookPoint::SearchResults,
    HookPoint::SearchFinished,
  ];

  pub const fn as_str(self) -> &'static str {
    match self {
      Self::ProcessStart => "process.start",
      Self::ProcessStop => "process.stop",
      Self::RequestAccepted => "request.accepted",
      Self::RequestRejected => "request.rejected",
      Self::RequestResponding => "request.responding",
      Self::RequestCompleted => "request.completed",
      Self::JobEnqueued => "job.enqueued",
      Self::ConcurrencyLimited => "concurrency.limited",
      Self::ScrapeStart => "scrape.start",
      Self::ScrapeEnginesSelect => "scrape.engines.select",
      Self::ScrapeEngineFallback => "scrape.engine.fallback",
      Self::ScrapeFetched => "scrape.fetched",
      Self::ScrapeHtmlClean => "scrape.html.clean",
      Self::ScrapeDocumentMarkdown => "scrape.document.markdown",
      Self::ScrapeDocumentDerived => "scrape.document.derived",
      Self::ScrapeDocumentExtracted => "scrape.document.extracted",
      Self::ScrapeDocumentFinal => "scrape.document.final",
      Self::ScrapeFinished => "scrape.finished",
      Self::CrawlKickoff => "crawl.kickoff",
      Self::CrawlLinks => "crawl.links",
      Self::CrawlFinished => "crawl.finished",
      Self::MapCollect => "map.collect",
      Self::MapFilter => "map.filter",
      Self::MapFinished => "map.finished",
      Self::SearchPlan => "search.plan",
      Self::SearchResults => "search.results",
      Self::SearchFinished => "search.finished",
    }
  }

  pub fn parse(name: &str) -> Option<Self> {
    Self::ALL.into_iter().find(|point| point.as_str() == name)
  }

  pub const fn spec(self) -> HookPointSpec {
    let (kind, timeout_ms, isolate, reverse) = match self {
      Self::ProcessStart => (HookKind::Await, None, false, false),
      Self::ProcessStop => (HookKind::Await, Some(45_000), true, true),
      Self::RequestAccepted => (HookKind::Await, None, false, false),
      Self::RequestRejected => (HookKind::Observe, None, false, false),
      Self::RequestResponding => (HookKind::Transform, None, false, false),
      Self::RequestCompleted => (HookKind::Observe, None, false, false),
      Self::JobEnqueued => (HookKind::Observe, None, false, false),
      Self::ConcurrencyLimited => (HookKind::Observe, None, false, false),
      Self::ScrapeStart => (HookKind::Transform, None, false, false),
      Self::ScrapeEnginesSelect => (HookKind::Transform, None, false, false),
      Self::ScrapeEngineFallback => (HookKind::Transform, None, false, false),
      Self::ScrapeFetched => (HookKind::Transform, None, false, false),
      Self::ScrapeHtmlClean => (HookKind::Transform, None, false, false),
      Self::ScrapeDocumentMarkdown => (HookKind::Transform, None, false, false),
      Self::ScrapeDocumentDerived => (HookKind::Transform, None, false, false),
      Self::ScrapeDocumentExtracted => (HookKind::Transform, None, false, false),
      Self::ScrapeDocumentFinal => (HookKind::Transform, None, false, false),
      Self::ScrapeFinished => (HookKind::Await, None, false, false),
      Self::CrawlKickoff => (HookKind::Transform, None, false, false),
      Self::CrawlLinks => (HookKind::Transform, None, false, false),
      Self::CrawlFinished => (HookKind::Await, None, false, false),
      Self::MapCollect => (HookKind::Transform, None, false, false),
      Self::MapFilter => (HookKind::Transform, None, false, false),
      Self::MapFinished => (HookKind::Observe, None, false, false),
      Self::SearchPlan => (HookKind::Transform, None, false, false),
      Self::SearchResults => (HookKind::Transform, None, false, false),
      Self::SearchFinished => (HookKind::Observe, None, false, false),
    };
    HookPointSpec {
      kind,
      timeout_ms,
      isolate,
      reverse,
    }
  }

  pub const fn kind(self) -> HookKind {
    self.spec().kind
  }
}

impl fmt::Display for HookPoint {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.as_str())
  }
}

/// A hook failure: a handler error, a panic, or a timeout.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HookError {
  #[error("{0}")]
  Message(String),
  #[error("Hook \"{hook}\" timed out after {timeout_ms}ms")]
  TimedOut { hook: String, timeout_ms: u64 },
  #[error("unknown hook point \"{0}\"")]
  UnknownPoint(String),
  #[error("Hook \"{point}\" expects a {expected} handler, got a {actual} handler")]
  WrongKind {
    point: String,
    expected: &'static str,
    actual: &'static str,
  },
  #[error("Hook \"{0}\" handler must be a function")]
  InvalidHandler(String),
}

impl From<String> for HookError {
  fn from(message: String) -> Self {
    Self::Message(message)
  }
}

impl From<&str> for HookError {
  fn from(message: &str) -> Self {
    Self::Message(message.to_string())
  }
}

pub type ObserveFn = Arc<dyn Fn(Value) -> HookFuture<Result<(), HookError>> + Send + Sync>;
pub type AwaitFn = Arc<dyn Fn(Value) -> HookFuture<Result<(), HookError>> + Send + Sync>;
pub type TransformFn =
  Arc<dyn Fn(Value, Value) -> HookFuture<Result<Option<Value>, HookError>> + Send + Sync>;

/// One registered handler.
#[derive(Clone)]
pub enum Handler {
  Observe(ObserveFn),
  Await(AwaitFn),
  Transform(TransformFn),
}

impl fmt::Debug for Handler {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Observe(_) => f.write_str("Observe(<fn>)"),
      Self::Await(_) => f.write_str("Await(<fn>)"),
      Self::Transform(_) => f.write_str("Transform(<fn>)"),
    }
  }
}

impl Handler {
  fn kind(&self) -> HookKind {
    match self {
      Self::Observe(_) => HookKind::Observe,
      Self::Await(_) => HookKind::Await,
      Self::Transform(_) => HookKind::Transform,
    }
  }
}

/// The handlers one extension contributes, in registration order.
#[derive(Clone, Default, Debug)]
pub struct HookHandlers {
  entries: Vec<(HookPoint, Handler)>,
}

impl HookHandlers {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Registers an observer. The future is spawned and not awaited; failures
  /// are reported to the service logger.
  pub fn observe<F, Fut>(mut self, point: HookPoint, handler: F) -> Self
  where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), HookError>> + Send + 'static,
  {
    let handler: ObserveFn = Arc::new(move |payload| Box::pin(handler(payload)));
    self.entries.push((point, Handler::Observe(handler)));
    self
  }

  /// Registers an awaited handler (also the kind used by `process.stop`).
  pub fn on_await<F, Fut>(mut self, point: HookPoint, handler: F) -> Self
  where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), HookError>> + Send + 'static,
  {
    let handler: AwaitFn = Arc::new(move |payload| Box::pin(handler(payload)));
    self.entries.push((point, Handler::Await(handler)));
    self
  }

  /// Registers a transform handler. Returning `Ok(None)` keeps the current
  /// value; `Ok(Some(next))` replaces it for later handlers.
  pub fn transform<F, Fut>(mut self, point: HookPoint, handler: F) -> Self
  where
    F: Fn(Value, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<Value>, HookError>> + Send + 'static,
  {
    let handler: TransformFn = Arc::new(move |value, info| Box::pin(handler(value, info)));
    self.entries.push((point, Handler::Transform(handler)));
    self
  }

  /// Adds a pre-built handler. The registry validates that the handler kind
  /// matches the point's kind when the service is built.
  pub fn push(mut self, point: HookPoint, handler: Handler) -> Self {
    self.entries.push((point, handler));
    self
  }

  pub fn extend(mut self, other: HookHandlers) -> Self {
    self.entries.extend(other.entries);
    self
  }

  pub fn entries(&self) -> &[(HookPoint, Handler)] {
    &self.entries
  }
}

/// One extension's contribution to the hook registry.
#[derive(Debug, Clone)]
pub struct HookSource {
  pub owner: String,
  pub hooks: HookHandlers,
}

/// Options for building a hook registry.
#[derive(Debug, Clone, Copy)]
pub struct HookOptions {
  /// Overrides the `process.stop` timeout (45 seconds by default). Tests use
  /// a short timeout to exercise isolation without waiting 45 seconds.
  pub process_stop_timeout: Duration,
}

impl Default for HookOptions {
  fn default() -> Self {
    Self {
      process_stop_timeout: PROCESS_STOP_TIMEOUT,
    }
  }
}

/// What the service reports when a hook fails without a caller to return the
/// error to.
pub type HookReporter = Arc<dyn Fn(&'static str, HookError) + Send + Sync>;

/// The frozen hook dispatcher of a service.
#[derive(Clone)]
pub struct Hooks {
  observe: BTreeMap<HookPoint, Vec<(String, ObserveFn)>>,
  await_: BTreeMap<HookPoint, Vec<(String, AwaitFn)>>,
  transform: BTreeMap<HookPoint, Vec<(String, TransformFn)>>,
  reporter: HookReporter,
  process_stop_timeout: Duration,
}

impl fmt::Debug for Hooks {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Hooks")
      .field("hooks", &self.describe())
      .field("process_stop_timeout", &self.process_stop_timeout)
      .finish()
  }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
  if let Some(message) = payload.downcast_ref::<&str>() {
    (*message).to_string()
  } else if let Some(message) = payload.downcast_ref::<String>() {
    message.clone()
  } else {
    "handler panicked".to_string()
  }
}

impl Hooks {
  /// Builds the dispatcher from extension contributions in registration
  /// order, validating that each handler's kind matches its hook point.
  pub fn build(
    sources: Vec<HookSource>,
    reporter: HookReporter,
    options: HookOptions,
  ) -> Result<Self, HookError> {
    let mut observe: BTreeMap<HookPoint, Vec<(String, ObserveFn)>> = BTreeMap::new();
    let mut await_: BTreeMap<HookPoint, Vec<(String, AwaitFn)>> = BTreeMap::new();
    let mut transform: BTreeMap<HookPoint, Vec<(String, TransformFn)>> = BTreeMap::new();

    for source in sources {
      for (point, handler) in source.hooks.entries {
        let expected = point.kind();
        let actual = handler.kind();
        if expected != actual {
          return Err(HookError::WrongKind {
            point: point.as_str().to_string(),
            expected: expected.as_str(),
            actual: actual.as_str(),
          });
        }
        match handler {
          Handler::Observe(func) => observe
            .entry(point)
            .or_default()
            .push((source.owner.clone(), func)),
          Handler::Await(func) => await_
            .entry(point)
            .or_default()
            .push((source.owner.clone(), func)),
          Handler::Transform(func) => transform
            .entry(point)
            .or_default()
            .push((source.owner.clone(), func)),
        }
      }
    }

    Ok(Self {
      observe,
      await_,
      transform,
      reporter,
      process_stop_timeout: options.process_stop_timeout,
    })
  }

  /// Whether at least one handler is registered on `point`.
  pub fn has(&self, point: HookPoint) -> bool {
    match point.kind() {
      HookKind::Observe => self.observe.contains_key(&point),
      HookKind::Await => self.await_.contains_key(&point),
      HookKind::Transform => self.transform.contains_key(&point),
    }
  }

  /// For each hook point with a handler, the owner of each handler in
  /// execution order (`process.stop` is listed in reverse order). Keys are
  /// sorted by point name.
  pub fn describe(&self) -> BTreeMap<String, Vec<String>> {
    let mut described: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for point in HookPoint::ALL {
      let reverse = point.spec().reverse;
      let owners: Option<Vec<String>> = match point.kind() {
        HookKind::Observe => self
          .observe
          .get(&point)
          .map(|entries| entries.iter().map(|(owner, _)| owner.clone()).collect()),
        HookKind::Await => self
          .await_
          .get(&point)
          .map(|entries| entries.iter().map(|(owner, _)| owner.clone()).collect()),
        HookKind::Transform => self
          .transform
          .get(&point)
          .map(|entries| entries.iter().map(|(owner, _)| owner.clone()).collect()),
      };
      if let Some(mut owners) = owners {
        if reverse {
          owners.reverse();
        }
        described.insert(point.as_str().to_string(), owners);
      }
    }
    described
  }

  fn report(&self, point: HookPoint, error: HookError) {
    // A failing reporter must not reach the caller or the spawned task.
    let reporter = Arc::clone(&self.reporter);
    let hook = point.as_str();
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| reporter(hook, error)));
  }

  /// Runs observer handlers in registration order without waiting. Each
  /// handler runs in its own spawned task; failures and panics are reported
  /// and never reach the caller.
  pub fn observe(&self, point: HookPoint, payload: Value) {
    let Some(handlers) = self.observe.get(&point) else {
      return;
    };
    for (_, handler) in handlers {
      let payload = payload.clone();
      let called = std::panic::catch_unwind(AssertUnwindSafe(|| handler(payload)));
      match called {
        Ok(future) => {
          let reporter = Arc::clone(&self.reporter);
          let hook = point.as_str();
          let task = async move {
            match AssertUnwindSafe(future).catch_unwind().await {
              Ok(Ok(())) => {}
              Ok(Err(error)) => {
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| reporter(hook, error)));
              }
              Err(payload) => {
                let error = HookError::Message(panic_message(payload.as_ref()));
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| reporter(hook, error)));
              }
            }
          };
          match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
              handle.spawn(task);
            }
            Err(_) => {
              let error = HookError::Message("observe hook called outside a Tokio runtime".into());
              self.report(point, error);
            }
          }
        }
        Err(payload) => {
          let error = HookError::Message(panic_message(payload.as_ref()));
          self.report(point, error);
        }
      }
    }
  }

  fn timeout_for(&self, point: HookPoint) -> Option<Duration> {
    if point == HookPoint::ProcessStop {
      Some(self.process_stop_timeout)
    } else {
      point.spec().timeout_ms.map(Duration::from_millis)
    }
  }

  async fn invoke_await(
    &self,
    point: HookPoint,
    handler: &AwaitFn,
    payload: Value,
  ) -> Result<(), HookError> {
    let called = std::panic::catch_unwind(AssertUnwindSafe(|| handler(payload)));
    let future = match called {
      Ok(future) => future,
      Err(payload) => return Err(HookError::Message(panic_message(payload.as_ref()))),
    };
    let guarded = AssertUnwindSafe(future).catch_unwind();
    let result = match self.timeout_for(point) {
      Some(timeout) => match tokio::time::timeout(timeout, guarded).await {
        Ok(result) => result,
        Err(_) => {
          return Err(HookError::TimedOut {
            hook: point.as_str().to_string(),
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
          });
        }
      },
      None => guarded.await,
    };
    match result {
      Ok(result) => result,
      Err(payload) => Err(HookError::Message(panic_message(payload.as_ref()))),
    }
  }

  /// Runs awaited handlers sequentially in registration order. Non-isolated
  /// points stop at the first error and return it; isolated points
  /// (`process.stop`) run every handler (in reverse order when configured),
  /// report failures, apply the timeout per handler and return `Ok(())`.
  pub async fn run(&self, point: HookPoint, payload: Value) -> Result<(), HookError> {
    let Some(handlers) = self.await_.get(&point) else {
      return Ok(());
    };
    let spec = point.spec();
    if spec.reverse {
      for (_, handler) in handlers.iter().rev() {
        let result = self.invoke_await(point, handler, payload.clone()).await;
        if let Err(error) = result {
          if spec.isolate {
            self.report(point, error);
          } else {
            return Err(error);
          }
        }
      }
    } else {
      for (_, handler) in handlers {
        let result = self.invoke_await(point, handler, payload.clone()).await;
        if let Err(error) = result {
          if spec.isolate {
            self.report(point, error);
          } else {
            return Err(error);
          }
        }
      }
    }
    Ok(())
  }

  async fn invoke_transform(
    &self,
    point: HookPoint,
    handler: &TransformFn,
    value: Value,
    info: Value,
  ) -> Result<Option<Value>, HookError> {
    let called = std::panic::catch_unwind(AssertUnwindSafe(|| handler(value, info)));
    let future = match called {
      Ok(future) => future,
      Err(payload) => return Err(HookError::Message(panic_message(payload.as_ref()))),
    };
    let guarded = AssertUnwindSafe(future).catch_unwind();
    let result = match self.timeout_for(point) {
      Some(timeout) => match tokio::time::timeout(timeout, guarded).await {
        Ok(result) => result,
        Err(_) => {
          return Err(HookError::TimedOut {
            hook: point.as_str().to_string(),
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
          });
        }
      },
      None => guarded.await,
    };
    match result {
      Ok(result) => result,
      Err(payload) => Err(HookError::Message(panic_message(payload.as_ref()))),
    }
  }

  /// Chains transform handlers in registration order. A handler returning
  /// `Ok(None)` keeps the current value; an error stops later handlers and is
  /// returned. With no handlers registered the input value is returned
  /// unchanged. Dropping the returned future cancels the chain: later
  /// handlers do not run.
  pub async fn transform(
    &self,
    point: HookPoint,
    value: Value,
    info: Value,
  ) -> Result<Value, HookError> {
    let Some(handlers) = self.transform.get(&point) else {
      return Ok(value);
    };
    let mut current = value;
    for (_, handler) in handlers {
      if let Some(next) = self
        .invoke_transform(point, handler, current.clone(), info.clone())
        .await?
      {
        current = next;
      }
    }
    Ok(current)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicUsize, Ordering};

  type ReportedHooks = Arc<Mutex<Vec<(String, String)>>>;

  fn collecting_reporter() -> (HookReporter, ReportedHooks) {
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&errors);
    let reporter: HookReporter = Arc::new(move |hook, error| {
      if let Ok(mut errors) = sink.lock() {
        errors.push((hook.to_string(), error.to_string()));
      }
    });
    (reporter, errors)
  }

  fn build(sources: Vec<HookSource>, reporter: HookReporter) -> Hooks {
    Hooks::build(sources, reporter, HookOptions::default()).unwrap_or_else(|_| Hooks {
      observe: BTreeMap::new(),
      await_: BTreeMap::new(),
      transform: BTreeMap::new(),
      reporter: Arc::new(|_, _| {}),
      process_stop_timeout: PROCESS_STOP_TIMEOUT,
    })
  }

  #[test]
  fn defines_all_27_hook_points_with_static_specs() {
    assert_eq!(HookPoint::ALL.len(), 27);
    assert_eq!(HookPoint::ProcessStop.kind(), HookKind::Await);
    let stop = HookPoint::ProcessStop.spec();
    assert!(stop.isolate && stop.reverse);
    assert_eq!(stop.timeout_ms, Some(45_000));
    assert_eq!(
      HookPoint::parse("map.finished"),
      Some(HookPoint::MapFinished)
    );
    assert_eq!(HookPoint::parse("unknown.point"), None);
    assert_eq!(HookPoint::parse("constructor"), None);
    assert_eq!(HookPoint::RequestResponding.kind(), HookKind::Transform);
    assert_eq!(HookPoint::MapFinished.kind(), HookKind::Observe);
  }

  #[test]
  fn rejects_wrong_handler_kind_at_build() {
    let handler: AwaitFn = Arc::new(|_| Box::pin(async { Ok(()) }));
    let hooks = HookHandlers::new().push(HookPoint::MapFinished, Handler::Await(handler));
    let result = Hooks::build(
      vec![HookSource {
        owner: "bad".into(),
        hooks,
      }],
      Arc::new(|_, _| {}),
      HookOptions::default(),
    );
    let error = result
      .err()
      .map(|error| error.to_string())
      .unwrap_or_default();
    assert!(error.contains("expects a observe handler"));
  }

  #[tokio::test]
  async fn observe_runs_in_order_isolates_failures_and_reports_them() {
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let first = Arc::clone(&order);
    let second = Arc::clone(&order);
    let third = Arc::clone(&order);
    let (reporter, errors) = collecting_reporter();
    let hooks = build(
      vec![HookSource {
        owner: "ext".into(),
        hooks: HookHandlers::new()
          .observe(HookPoint::MapFinished, move |_| {
            let first = Arc::clone(&first);
            async move {
              first.lock().map(|mut v| v.push("first")).ok();
              Err(HookError::Message("boom".into()))
            }
          })
          .observe(HookPoint::MapFinished, move |_| {
            let second = Arc::clone(&second);
            async move {
              second.lock().map(|mut v| v.push("second")).ok();
              Ok(())
            }
          })
          .observe(HookPoint::MapFinished, move |_| {
            let third = Arc::clone(&third);
            async move {
              tokio::task::yield_now().await;
              third.lock().map(|mut v| v.push("third")).ok();
              panic!("observer panic");
            }
          }),
      }],
      reporter,
    );
    assert!(hooks.has(HookPoint::MapFinished));
    assert!(!hooks.has(HookPoint::SearchFinished));
    hooks.observe(HookPoint::MapFinished, json!({"id": "m1"}));
    // Wait for spawned tasks to finish.
    for _ in 0..100 {
      let done = order.lock().map(|v| v.len() >= 3).unwrap_or(false)
        && errors.lock().map(|e| e.len() >= 2).unwrap_or(false);
      if done {
        break;
      }
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let recorded = order.lock().map(|v| v.clone()).unwrap_or_default();
    assert_eq!(recorded, vec!["first", "second", "third"]);
    let reported = errors.lock().map(|v| v.clone()).unwrap_or_default();
    assert!(
      reported
        .iter()
        .any(|(hook, message)| hook == "map.finished" && message == "boom")
    );
    assert!(
      reported
        .iter()
        .any(|(hook, message)| hook == "map.finished" && message == "observer panic")
    );
  }

  #[tokio::test]
  async fn await_hooks_run_sequentially_and_propagate_errors() {
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let a = Arc::clone(&order);
    let b = Arc::clone(&order);
    let hooks = build(
      vec![HookSource {
        owner: "one".into(),
        hooks: HookHandlers::new()
          .on_await(HookPoint::RequestAccepted, move |_| {
            let a = Arc::clone(&a);
            async move {
              a.lock().map(|mut v| v.push("one")).ok();
              Ok(())
            }
          })
          .on_await(HookPoint::RequestAccepted, move |_| {
            let b = Arc::clone(&b);
            async move {
              b.lock().map(|mut v| v.push("two")).ok();
              Err(HookError::Message("stop".into()))
            }
          }),
      }],
      collecting_reporter().0,
    );
    let error = hooks
      .run(HookPoint::RequestAccepted, json!({}))
      .await
      .err()
      .map(|error| error.to_string())
      .unwrap_or_default();
    assert_eq!(error, "stop");
    assert_eq!(
      order.lock().map(|v| v.clone()).unwrap_or_default(),
      vec!["one", "two"]
    );
  }

  #[tokio::test]
  async fn process_stop_runs_in_reverse_isolates_failures_and_times_out() {
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let first = Arc::clone(&order);
    let second = Arc::clone(&order);
    let slow = Arc::clone(&order);
    let hooks = Hooks::build(
      vec![HookSource {
        owner: "ext".into(),
        hooks: HookHandlers::new()
          .on_await(HookPoint::ProcessStop, move |_| {
            let first = Arc::clone(&first);
            async move {
              first.lock().map(|mut v| v.push("first")).ok();
              Err(HookError::Message("stop failed".into()))
            }
          })
          .on_await(HookPoint::ProcessStop, move |_| {
            let second = Arc::clone(&second);
            async move {
              second.lock().map(|mut v| v.push("second")).ok();
              Ok(())
            }
          })
          .on_await(HookPoint::ProcessStop, move |_| {
            let slow = Arc::clone(&slow);
            async move {
              tokio::time::sleep(Duration::from_millis(200)).await;
              slow.lock().map(|mut v| v.push("slow")).ok();
              Ok(())
            }
          }),
      }],
      collecting_reporter().0,
      HookOptions {
        process_stop_timeout: Duration::from_millis(20),
      },
    )
    .ok();
    let Some(hooks) = hooks else {
      return;
    };
    // Registration order: first, second, slow -> reverse: slow, second, first.
    let result = hooks
      .run(HookPoint::ProcessStop, json!({"role": "api"}))
      .await;
    assert!(result.is_ok());
    let recorded = order.lock().map(|v| v.clone()).unwrap_or_default();
    assert_eq!(recorded, vec!["second", "first"]);
    let described = hooks.describe();
    assert_eq!(
      described.get("process.stop"),
      Some(&vec![
        "ext".to_string(),
        "ext".to_string(),
        "ext".to_string()
      ])
    );
  }

  #[tokio::test]
  async fn transform_chains_replacements_and_keeps_value_on_none() {
    let hooks = build(
      vec![HookSource {
        owner: "ext".into(),
        hooks: HookHandlers::new()
          .transform(HookPoint::RequestResponding, |value, info| async move {
            let Some(map) = value.as_object().cloned() else {
              return Ok(None);
            };
            let mut map = map;
            let id = info.get("id").and_then(Value::as_str).unwrap_or("none");
            map.insert("tags".into(), json!([id]));
            Ok(Some(Value::Object(map)))
          })
          .transform(HookPoint::RequestResponding, |_value, _info| async move {
            Ok(None)
          })
          .transform(HookPoint::RequestResponding, |value, _info| async move {
            let Some(map) = value.as_object().cloned() else {
              return Ok(None);
            };
            let mut map = map;
            map.insert("final".into(), json!(true));
            Ok(Some(Value::Object(map)))
          }),
      }],
      collecting_reporter().0,
    );
    let result = hooks
      .transform(
        HookPoint::RequestResponding,
        json!({"data": 1}),
        json!({"id": "r1"}),
      )
      .await
      .unwrap_or(Value::Null);
    assert_eq!(result, json!({"data": 1, "tags": ["r1"], "final": true}));
    let unchanged = hooks
      .transform(HookPoint::RequestResponding, json!([]), json!({}))
      .await
      .unwrap_or(Value::Null);
    assert!(unchanged.is_array());
  }

  #[tokio::test]
  async fn transform_error_stops_later_handlers() {
    let ran = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&ran);
    let hooks = build(
      vec![HookSource {
        owner: "ext".into(),
        hooks: HookHandlers::new()
          .transform(HookPoint::ScrapeStart, |_v, _i| async move {
            Err(HookError::Message("transform failed".into()))
          })
          .transform(HookPoint::ScrapeStart, move |v, _i| {
            let flag = Arc::clone(&flag);
            async move {
              flag.fetch_add(1, Ordering::SeqCst);
              Ok(Some(v))
            }
          }),
      }],
      collecting_reporter().0,
    );
    let error = hooks
      .transform(HookPoint::ScrapeStart, json!(1), json!({}))
      .await
      .err()
      .map(|error| error.to_string())
      .unwrap_or_default();
    assert_eq!(error, "transform failed");
    assert_eq!(ran.load(Ordering::SeqCst), 0);
  }

  #[tokio::test]
  async fn cancelling_transform_drops_chain_and_skips_later_handlers() {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let ran = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&ran);
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let started_tx_clone = Arc::clone(&started_tx);
    let hooks = Arc::new(build(
      vec![HookSource {
        owner: "ext".into(),
        hooks: HookHandlers::new()
          .transform(HookPoint::ScrapeStart, move |_v, _i| {
            let sender = started_tx_clone
              .lock()
              .ok()
              .and_then(|mut slot| slot.take());
            async move {
              if let Some(sender) = sender {
                let _ = sender.send(());
              }
              std::future::pending::<Result<Option<Value>, HookError>>().await
            }
          })
          .transform(HookPoint::ScrapeStart, move |v, _i| {
            let flag = Arc::clone(&flag);
            async move {
              flag.fetch_add(1, Ordering::SeqCst);
              Ok(Some(v))
            }
          }),
      }],
      collecting_reporter().0,
    ));
    let task = {
      let hooks = Arc::clone(&hooks);
      tokio::spawn(async move {
        hooks
          .transform(HookPoint::ScrapeStart, json!(1), json!({}))
          .await
      })
    };
    assert!(started_rx.await.is_ok());
    task.abort();
    let _ = task.await;
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(ran.load(Ordering::SeqCst), 0);
  }
}
