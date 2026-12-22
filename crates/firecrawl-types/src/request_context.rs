//! Who sent a request, and the terms the request runs under, ported from
//! `apps/api/src/service/request-context.ts`, plus the task-local carrier that
//! propagates the context through asynchronous work in this port.
//!
//! Upstream passes `RequestContext` explicitly on `req.ctx`, job payloads and
//! crawl records; every value is built once by [`request_context`] and copied
//! whole from there. The Rust port keeps the same plain, JSON-serialisable
//! value (it crosses the queue) and additionally carries it through async
//! calls with a Tokio task-local ([`scope`], [`current`], [`spawn`]) so a
//! handler, a downstream helper and a background task started for one request
//! all observe the same context while concurrent requests stay isolated.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Distinguishes an absent key (`None` via `#[serde(default)]`) from a key
/// present with JSON `null` (`Some(Value::Null)`), which the upstream
/// `flags`/`orgId`/`apiKeyId`/`billing` fields distinguish.
fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
  D: Deserializer<'de>,
{
  Value::deserialize(deserializer).map(Some)
}

/// Everything the service itself reads about the sender of a request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseCaller {
  pub team_id: String,
}

/// The sender of a request, as authentication identified it.
pub type Caller = BaseCaller;

/// The team's data policy, as far as the service enforces it. Absent means no
/// limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataPolicy {
  /// `"us"` keeps processing and providers in US regions. Absent or `"any"`
  /// is no limit.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub region: Option<Region>,
  /// Vendor ids this team may use. Absent means no limit; an empty list
  /// allows none.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub allowed_vendors: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Region {
  Any,
  Us,
}

/// A snapshot of the installed service, carried as "service state" on every
/// request context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSnapshot {
  pub name: String,
  pub extensions: Vec<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub role: Option<String>,
}

/// Per-request scratch state shared by the middleware, handlers and helpers
/// that work on one request. Cloning a [`RequestContext`] shares this state.
#[derive(Debug, Default)]
pub struct RequestState {
  pub service: Option<ServiceSnapshot>,
  account_remaining_credits: Mutex<Option<f64>>,
  warnings: Mutex<Vec<String>>,
  dropped_urls: Mutex<Vec<String>>,
  blocklist_checked: AtomicBool,
}

impl RequestState {
  pub fn set_account_remaining_credits(&self, credits: f64) {
    if let Ok(mut remaining) = self.account_remaining_credits.lock() {
      *remaining = Some(credits);
    }
  }

  pub fn account_remaining_credits(&self) -> Option<f64> {
    self
      .account_remaining_credits
      .lock()
      .ok()
      .and_then(|remaining| *remaining)
  }

  pub fn add_warning(&self, warning: impl Into<String>) {
    if let Ok(mut warnings) = self.warnings.lock() {
      warnings.push(warning.into());
    }
  }

  pub fn warnings(&self) -> Vec<String> {
    self
      .warnings
      .lock()
      .map(|warnings| warnings.clone())
      .unwrap_or_default()
  }

  pub fn add_dropped_url(&self, url: impl Into<String>) {
    if let Ok(mut urls) = self.dropped_urls.lock() {
      urls.push(url.into());
    }
  }

  pub fn dropped_urls(&self) -> Vec<String> {
    self
      .dropped_urls
      .lock()
      .map(|urls| urls.clone())
      .unwrap_or_default()
  }

  pub fn set_blocklist_checked(&self, checked: bool) {
    self.blocklist_checked.store(checked, Ordering::Relaxed);
  }

  pub fn blocklist_checked(&self) -> bool {
    self.blocklist_checked.load(Ordering::Relaxed)
  }
}

/// The one value that travels with a request: on the request context, on the
/// payload of every job the request creates and on its crawl record. It is
/// set once when the request is accepted; nested work re-scopes a copy.
///
/// `extra` flattens unknown keys so a context stored by another deployment
/// (or widened by an extension) round-trips intact.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RequestContext {
  pub team_id: String,
  pub zero_data_retention: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub us_only: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub data_policy: Option<DataPolicy>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub check_robots_on_scrape: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub ignore_robots_txt: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub robots_user_agent: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub crawl_ttl_hours: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub skip_country_check: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub lockdown: Option<bool>,

  /// Team flags when the context was built: `Some(Null)` when the team has
  /// none, `None` when they were not looked up.
  #[serde(
    default,
    deserialize_with = "deserialize_present_value",
    skip_serializing_if = "Option::is_none"
  )]
  pub flags: Option<Value>,
  /// The organization the work runs under, `Some(Null)` when it runs under
  /// none, `None` when not recorded.
  #[serde(
    default,
    deserialize_with = "deserialize_present_value",
    skip_serializing_if = "Option::is_none"
  )]
  pub org_id: Option<Value>,
  /// The API key the request was made with, `Some(Null)` when it had none.
  #[serde(
    default,
    deserialize_with = "deserialize_present_value",
    skip_serializing_if = "Option::is_none"
  )]
  pub api_key_id: Option<Value>,
  /// How the work of the request is billed.
  #[serde(
    default,
    deserialize_with = "deserialize_present_value",
    skip_serializing_if = "Option::is_none"
  )]
  pub billing: Option<Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub concurrency_limit: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub rate_limit_multiplier: Option<f64>,

  /// The owner of the request/work (the team id unless a caller supplies one).
  #[serde(skip_serializing_if = "String::is_empty")]
  pub owner: String,
  /// Distributed trace identifier for this request.
  #[serde(skip_serializing_if = "String::is_empty")]
  pub trace_id: String,
  /// Request identifier (`requestId` on the original request).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub request_id: Option<String>,

  /// Per-request state shared by clones of this context.
  #[serde(skip)]
  pub state: Arc<RequestState>,

  /// Unknown keys copied through untouched.
  #[serde(flatten)]
  pub extra: BTreeMap<String, Value>,
}

impl Default for RequestContext {
  fn default() -> Self {
    Self {
      team_id: "bypass".to_string(),
      zero_data_retention: false,
      us_only: None,
      data_policy: None,
      check_robots_on_scrape: None,
      ignore_robots_txt: None,
      robots_user_agent: None,
      crawl_ttl_hours: None,
      skip_country_check: None,
      lockdown: None,
      flags: None,
      org_id: None,
      api_key_id: None,
      billing: None,
      concurrency_limit: None,
      rate_limit_multiplier: None,
      owner: "bypass".to_string(),
      trace_id: String::new(),
      request_id: None,
      state: Arc::new(RequestState::default()),
      extra: BTreeMap::new(),
    }
  }
}

impl RequestContext {
  /// Restores tracking defaults after deserialising a stored context that
  /// predates owner/trace fields.
  pub fn fill_tracking_defaults(&mut self) {
    if self.owner.is_empty() {
      self.owner = self.team_id.clone();
    }
  }

  /// A copy of this context for a different sender, keeping the shared
  /// per-request state and trace.
  pub fn with_caller(&self, caller: &Caller) -> Self {
    let mut next = self.clone();
    next.team_id = caller.team_id.clone();
    next.owner = caller.team_id.clone();
    next
  }

  pub fn with_team(&self, team_id: &str) -> Self {
    let mut next = self.clone();
    next.team_id = team_id.to_string();
    next.owner = team_id.to_string();
    next
  }

  pub fn with_trace(&self, trace_id: impl Into<String>) -> Self {
    let mut next = self.clone();
    next.trace_id = trace_id.into();
    next
  }

  pub fn service_snapshot(&self) -> Option<ServiceSnapshot> {
    self.state.service.clone()
  }

  /// Adopts the trace, request id and shared per-request state of `outer`
  /// (the context installed by the HTTP middleware), keeping this context's
  /// caller-derived team id and terms.
  pub fn with_state_from(mut self, outer: &RequestContext) -> Self {
    self.state = Arc::clone(&outer.state);
    if !outer.trace_id.is_empty() {
      self.trace_id = outer.trace_id.clone();
    }
    if self.request_id.is_none() {
      self.request_id = outer.request_id.clone();
    }
    if self.owner.is_empty() {
      self.owner = outer.owner.clone();
    }
    self
  }
}

/// Facts used to build a [`RequestContext`], mirroring the parameter object of
/// the upstream `requestContext(facts)`.
#[derive(Debug, Clone, Default)]
pub struct RequestFacts {
  pub team_id: String,
  pub zero_data_retention: Option<bool>,
  pub flags: Option<Value>,
  pub org_id: Option<Value>,
  pub api_key_id: Option<Value>,
  pub billing: Option<Value>,
  pub concurrency_limit: Option<u32>,
  pub rate_limit_multiplier: Option<f64>,
  pub data_policy: Option<DataPolicy>,
  pub owner: Option<String>,
  pub trace_id: Option<String>,
  pub request_id: Option<String>,
  pub service: Option<ServiceSnapshot>,
}

/// Builds the context a request runs under. This is the only constructor the
/// service uses for fresh contexts; stored contexts are read back whole.
pub fn request_context(facts: RequestFacts) -> RequestContext {
  let team_id = if facts.team_id.is_empty() {
    "bypass".to_string()
  } else {
    facts.team_id
  };
  let owner = facts.owner.unwrap_or_else(|| team_id.clone());
  let trace_id = facts
    .trace_id
    .or_else(|| facts.request_id.clone())
    .unwrap_or_default();
  let state = Arc::new(RequestState {
    service: facts.service,
    ..RequestState::default()
  });
  RequestContext {
    team_id,
    zero_data_retention: facts.zero_data_retention.unwrap_or(false),
    us_only: None,
    data_policy: facts.data_policy,
    check_robots_on_scrape: None,
    ignore_robots_txt: None,
    robots_user_agent: None,
    crawl_ttl_hours: None,
    skip_country_check: None,
    lockdown: None,
    flags: facts.flags,
    org_id: facts.org_id,
    api_key_id: facts.api_key_id,
    billing: facts.billing,
    concurrency_limit: facts.concurrency_limit,
    rate_limit_multiplier: facts.rate_limit_multiplier,
    owner,
    trace_id,
    request_id: facts.request_id,
    state,
    extra: BTreeMap::new(),
  }
}

tokio::task_local! {
  static CURRENT: RequestContext;
}

/// Error returned when code requires an active request context and none is
/// in scope.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("no request context is active in this task")]
pub struct RequestContextError;

/// Runs `future` with `ctx` as the active request context. Nested scopes
/// replace the active value for their duration and restore the outer one
/// afterwards.
pub async fn scope<F: Future>(ctx: RequestContext, future: F) -> F::Output {
  CURRENT.scope(ctx, future).await
}

/// The context active on the current task, if any.
pub fn current() -> Option<RequestContext> {
  CURRENT.try_with(Clone::clone).ok()
}

/// Whether a context is active on the current task.
pub fn is_current() -> bool {
  CURRENT.try_with(|_| ()).is_ok()
}

/// The active context, or an error when called outside [`scope`].
pub fn require_current() -> Result<RequestContext, RequestContextError> {
  current().ok_or(RequestContextError)
}

/// Spawns background work that keeps `ctx` as its active request context.
/// A plain `tokio::spawn` does not inherit task-locals; background work that
/// must still see the request (webhooks, job completion, observers) goes
/// through this helper so it observes the owner, trace and service state of
/// the request that started it.
pub fn spawn<F>(ctx: RequestContext, future: F) -> tokio::task::JoinHandle<F::Output>
where
  F: Future + Send + 'static,
  F::Output: Send + 'static,
{
  tokio::spawn(scope(ctx, future))
}

impl fmt::Display for ServiceSnapshot {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{}", self.name)
  }
}

// ---------------------------------------------------------------------------
// Stored job/crawl readers, ported from the lib half of the module.
// ---------------------------------------------------------------------------

fn string_field(value: &Value, key: &str) -> Option<String> {
  value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn bool_field(value: &Value, key: &str) -> Option<bool> {
  value.get(key).and_then(Value::as_bool)
}

fn nested<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
  value.get(key).filter(|value| value.is_object())
}

/// The context a scrape job runs under. A payload written before the context
/// existed has none, so the same facts are taken from the fields that have
/// always carried them (`team_id`, `zeroDataRetention`, `internalOptions`,
/// `apiKeyId`, `billing`).
pub fn job_context(data: &Value) -> RequestContext {
  if let Some(ctx) = nested(data, "ctx")
    && let Ok(mut context) = serde_json::from_value::<RequestContext>(ctx.clone())
  {
    context.fill_tracking_defaults();
    return context;
  }
  let options = if data.get("mode").and_then(Value::as_str) == Some("kickoff_sitemap") {
    None
  } else {
    nested(data, "internalOptions")
  };
  let mut facts = RequestFacts::default();
  facts.team_id = string_field(data, "team_id").unwrap_or_else(|| "bypass".to_string());
  facts.zero_data_retention = bool_field(data, "zeroDataRetention");
  facts.flags = options
    .and_then(|options| options.get("teamFlags"))
    .cloned();
  facts.org_id = options.and_then(|options| options.get("orgId")).cloned();
  facts.api_key_id = data.get("apiKeyId").cloned();
  facts.billing = data.get("billing").cloned();
  request_context(facts)
}

/// The context a crawl runs under, with the same fallback as [`job_context`].
pub fn crawl_context(crawl: &Value) -> RequestContext {
  if let Some(ctx) = nested(crawl, "ctx")
    && let Ok(mut context) = serde_json::from_value::<RequestContext>(ctx.clone())
  {
    context.fill_tracking_defaults();
    return context;
  }
  let options = nested(crawl, "internalOptions");
  let mut facts = RequestFacts::default();
  facts.team_id = string_field(crawl, "team_id").unwrap_or_else(|| "bypass".to_string());
  facts.zero_data_retention = bool_field(crawl, "zeroDataRetention");
  facts.flags = options
    .and_then(|options| options.get("teamFlags"))
    .cloned();
  facts.org_id = options.and_then(|options| options.get("orgId")).cloned();
  request_context(facts)
}

/// Whether a stored payload or crawl record is under zero data retention,
/// `None` when it does not say. The nested `ctx.zeroDataRetention` wins over
/// the older top-level field.
pub fn stored_zero_data_retention(stored: &Value) -> Option<bool> {
  if let Some(nested_ctx) = nested(stored, "ctx")
    && let Some(value) = bool_field(nested_ctx, "zeroDataRetention")
  {
    return Some(value);
  }
  bool_field(stored, "zeroDataRetention")
}

/// Whether the work must stay in US regions, by the context or the live team.
/// The live team's data policy is the newer source; a legacy `usOnly` flag on
/// the context, its stored team flags, or the live team still counts.
pub fn context_us_only(ctx: Option<&RequestContext>, team: Option<&Value>) -> bool {
  let ctx_policy_us = ctx
    .and_then(|ctx| ctx.data_policy.as_ref())
    .is_some_and(|policy| policy.region == Some(Region::Us));
  let ctx_us_only = ctx.is_some_and(|ctx| ctx.us_only == Some(true));
  let ctx_flag = ctx
    .and_then(|ctx| ctx.flags.as_ref())
    .and_then(|flags| flags.get("usOnly"))
    .and_then(Value::as_bool)
    .unwrap_or(false);
  let team_policy_us = team
    .and_then(|team| team.get("dataPolicy"))
    .and_then(|policy| policy.get("region"))
    .and_then(Value::as_str)
    == Some("us");
  let team_flag = team
    .and_then(|team| team.get("flags"))
    .and_then(|flags| flags.get("usOnly"))
    .and_then(Value::as_bool)
    .unwrap_or(false);
  ctx_policy_us || ctx_us_only || ctx_flag || team_policy_us || team_flag
}

/// The vendor ids the work may use, `None` when there is no limit. A live
/// team policy replaces the stored context policy, including its empty list
/// ("allow none").
pub fn context_allowed_vendors(
  ctx: Option<&RequestContext>,
  team: Option<&Value>,
) -> Option<Vec<String>> {
  if let Some(policy) = team
    .and_then(|team| team.get("dataPolicy"))
    .filter(|v| v.is_object())
  {
    return policy.get("allowedVendors").and_then(|vendors| {
      vendors.as_array().map(|list| {
        list
          .iter()
          .filter_map(Value::as_str)
          .map(str::to_string)
          .collect()
      })
    });
  }
  ctx
    .and_then(|ctx| ctx.data_policy.as_ref())
    .and_then(|policy| policy.allowed_vendors.clone())
}

/// Reads an optional threat protection policy attached to a request context
/// by a policy module, without coupling the core context type to a policy
/// shape: `ctx.policy.threatProtection`.
pub fn context_threat_protection(ctx: &RequestContext) -> Option<Value> {
  ctx
    .extra
    .get("policy")
    .and_then(|policy| policy.get("threatProtection"))
    .cloned()
}
