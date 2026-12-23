//! Module slots: the named interfaces a service calls directly, ported from
//! `apps/api/src/service/modules.ts`.
//!
//! Every slot has a default implementation in
//! [`crate::service::defaults`]; a [`ModulesConfig`] replaces only the slots
//! it supplies and leaves the rest at their defaults. A [`Modules`] value is
//! a frozen snapshot of trait objects shared by clones of the service.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use firecrawl_types::Config;
use serde_json::{Value, json};

use crate::request_context::{Caller, RequestContext, RequestFacts, request_context};

/// Boxed future returned by module methods.
pub type ModuleFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn now_ms() -> i64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Refusals and auth
// ---------------------------------------------------------------------------

/// A ready-made HTTP refusal returned by auth, policy or billing modules.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Refusal {
  pub status: u16,
  pub body: Value,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub headers: BTreeMap<String, String>,
}

impl Refusal {
  pub fn new(status: u16, body: Value) -> Self {
    Self {
      status,
      body,
      headers: BTreeMap::new(),
    }
  }

  pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
    self.headers = headers;
    self
  }

  /// A plain `{ success: false, error }` refusal.
  pub fn error(status: u16, error: impl Into<String>) -> Self {
    Self::new(status, json!({ "success": false, "error": error.into() }))
  }
}

/// Request metadata passed to `AuthModule::authenticate`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthRequest {
  pub kind: String,
  pub method: String,
  pub path: String,
  pub headers: BTreeMap<String, String>,
  pub query: Option<String>,
}

impl AuthRequest {
  pub fn from_headers(
    kind: impl Into<String>,
    method: &str,
    path: &str,
    query: Option<&str>,
    headers: &axum::http::HeaderMap,
  ) -> Self {
    let headers = headers
      .iter()
      .filter_map(|(name, value)| {
        value
          .to_str()
          .ok()
          .map(|value| (name.as_str().to_ascii_lowercase(), value.to_string()))
      })
      .collect();
    Self {
      kind: kind.into(),
      method: method.to_string(),
      path: path.to_string(),
      headers,
      query: query.map(str::to_string),
    }
  }

  pub fn header(&self, name: &str) -> Option<&str> {
    self
      .headers
      .get(&name.to_ascii_lowercase())
      .map(String::as_str)
  }
}

/// Outcome of authenticating a request.
#[derive(Debug, Clone, PartialEq)]
pub enum AuthResult {
  Allowed {
    caller: Caller,
    headers: BTreeMap<String, String>,
  },
  Denied {
    refusal: Refusal,
    team_id: Option<String>,
  },
}

impl AuthResult {
  pub fn allow(team_id: impl Into<String>) -> Self {
    Self::Allowed {
      caller: Caller {
        team_id: team_id.into(),
      },
      headers: BTreeMap::new(),
    }
  }
}

/// Identifies the sender of a request.
pub trait AuthModule: Send + Sync {
  fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> ModuleFuture<'a, AuthResult>;

  /// Optional team lookup for background jobs that need fresh flags or
  /// limits by team id.
  fn lookup_team<'a>(&'a self, _team_id: &'a str) -> ModuleFuture<'a, Option<Value>> {
    Box::pin(async { None })
  }
}

// ---------------------------------------------------------------------------
// Blocklist
// ---------------------------------------------------------------------------

/// Options for a blocklist check beyond the request context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlocklistCheckOptions {
  pub origin: Option<String>,
  pub record: Option<bool>,
}

/// URL blocklist module, preloaded at startup and queried synchronously.
pub trait BlocklistModule: Send + Sync {
  fn init<'a>(&'a self) -> ModuleFuture<'a, Result<(), String>>;
  fn is_blocked(&self, url: &str, ctx: &RequestContext, options: &BlocklistCheckOptions) -> bool;
  fn has_scoped_rules(&self, ctx: &RequestContext) -> bool;
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

/// Queue backend override for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueBackendOverride {
  Postgres,
  Fdb,
}

impl QueueBackendOverride {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Postgres => "postgres",
      Self::Fdb => "fdb",
    }
  }
}

/// Input passed when computing queue scheduling priority for a job.
#[derive(Debug, Clone)]
pub struct JobPriorityInput {
  pub ctx: RequestContext,
  pub base: i32,
}

/// Concurrency limits, job scheduling priority and queue backend selection.
pub trait LimitsModule: Send + Sync {
  /// Maximum concurrent jobs for a request; `None` means unlimited.
  fn concurrency<'a>(&'a self, ctx: &'a RequestContext) -> ModuleFuture<'a, Option<u32>>;
  /// Maximum concurrent jobs for a team id; `None` means unlimited.
  fn team_concurrency<'a>(&'a self, team_id: &'a str) -> ModuleFuture<'a, Option<u32>>;
  /// Queue priority for a new job.
  fn job_priority<'a>(&'a self, input: &'a JobPriorityInput) -> ModuleFuture<'a, i32>;
  /// Queue backend override for this request, or `None` for the configured
  /// default.
  fn queue_backend<'a>(
    &'a self,
    ctx: &'a RequestContext,
  ) -> ModuleFuture<'a, Option<QueueBackendOverride>>;
}

// ---------------------------------------------------------------------------
// Billing
// ---------------------------------------------------------------------------

/// Operations authorized by the billing module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingOperation {
  Scrape,
  Parse,
  Search,
  Map,
  Crawl,
  BatchScrape,
  Other,
}

impl BillingOperation {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Scrape => "scrape",
      Self::Parse => "parse",
      Self::Search => "search",
      Self::Map => "map",
      Self::Crawl => "crawl",
      Self::BatchScrape => "batchScrape",
      Self::Other => "other",
    }
  }

  pub fn parse(value: &str) -> Self {
    match value {
      "scrape" => Self::Scrape,
      "parse" => Self::Parse,
      "search" => Self::Search,
      "map" => Self::Map,
      "crawl" => Self::Crawl,
      "batchScrape" => Self::BatchScrape,
      _ => Self::Other,
    }
  }
}

/// Input passed to `BillingModule::authorize`.
#[derive(Debug, Clone)]
pub struct AuthorizeInput {
  pub caller: Caller,
  pub operation: BillingOperation,
  /// `"preflight"` or `"reserve"`.
  pub stage: Option<String>,
  pub requested_units: Option<u32>,
  pub ctx: Option<RequestContext>,
  pub state: Option<Value>,
}

/// Outcome of `BillingModule::authorize`.
#[derive(Debug, Clone, PartialEq)]
pub enum Authorization {
  Allowed {
    max_units: Option<u32>,
    clamped_limit: Option<u32>,
    handle: Option<Value>,
    bypass_billing: bool,
  },
  Denied {
    refusal: Refusal,
  },
}

/// Facts the service knows about a finished unit of work.
#[derive(Debug, Clone)]
pub struct ChargeEvent {
  pub kind: BillingOperation,
  pub ctx: RequestContext,
  pub request_id: Option<String>,
  pub job_id: Option<String>,
  pub results: Option<u64>,
  pub urls: Option<u64>,
  pub cost_tracking: Option<Value>,
}

/// Meters and gates work performed by the service. Returning `None` from
/// `charge` means the deployment is unmetered.
pub trait BillingModule: Send + Sync {
  fn authorize<'a>(&'a self, input: &'a AuthorizeInput) -> ModuleFuture<'a, Authorization>;
  fn charge<'a>(&'a self, event: &'a ChargeEvent) -> ModuleFuture<'a, Option<u64>>;
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// The kind of file a fetch-proxy error is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchProxyFileKind {
  Pdf,
  Document,
}

impl FetchProxyFileKind {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Pdf => "PDF",
      Self::Document => "document",
    }
  }
}

/// Deployment-specific user-facing messages returned on errors and refusals.
pub trait MessagesModule: Send + Sync {
  fn error_contact(&self, error_id: Option<&str>) -> String;
  fn restricted_country_contact(&self) -> String;
  fn all_engines_failed_contact(&self) -> String;
  fn file_fetch_proxy_error(&self, kind: FetchProxyFileKind) -> String;
  fn file_prefetch_failed_contact(&self) -> String;
}

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

/// Input passed to `PolicyModule::admit`.
#[derive(Debug, Clone)]
pub struct AdmitInput {
  pub kind: String,
  pub caller: Caller,
  pub body: Value,
  pub path: Option<String>,
  pub method: Option<String>,
  pub headers: BTreeMap<String, String>,
}

/// Outcome of admitting a request through the policy module.
#[derive(Debug, Clone)]
pub struct PolicyAdmission {
  pub refusal: Option<Refusal>,
  pub ctx: Option<RequestContext>,
  pub body: Value,
  pub headers: BTreeMap<String, String>,
  pub blocklist_checked: bool,
  pub warnings: Vec<String>,
  pub dropped_urls: Vec<String>,
}

impl PolicyAdmission {
  pub fn allow(ctx: RequestContext, body: Value) -> Self {
    Self {
      refusal: None,
      ctx: Some(ctx),
      body,
      headers: BTreeMap::new(),
      blocklist_checked: false,
      warnings: Vec::new(),
      dropped_urls: Vec::new(),
    }
  }

  pub fn refuse(refusal: Refusal) -> Self {
    Self {
      refusal: Some(refusal),
      ctx: None,
      body: Value::Null,
      headers: BTreeMap::new(),
      blocklist_checked: false,
      warnings: Vec::new(),
      dropped_urls: Vec::new(),
    }
  }

  pub fn is_ok(&self) -> bool {
    self.refusal.is_none()
  }
}

/// Input passed to `PolicyModule::context` for auxiliary routes.
#[derive(Debug, Clone)]
pub struct PolicyContextInput {
  pub route: String,
  pub caller: Caller,
  pub path: Option<String>,
  pub method: Option<String>,
  pub headers: BTreeMap<String, String>,
  pub raw_body: Option<Value>,
}

/// Outcome of resolving a request context for an auxiliary route.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // Preserve the public module interface.
pub enum PolicyContextResult {
  Ok {
    ctx: RequestContext,
    headers: BTreeMap<String, String>,
  },
  Refused {
    refusal: Refusal,
  },
}

/// Admits requests and derives the context they run under.
pub trait PolicyModule: Send + Sync {
  fn admit<'a>(&'a self, input: &'a AdmitInput) -> ModuleFuture<'a, PolicyAdmission>;
  fn system(&self, purpose: &str, parent: Option<&RequestContext>) -> RequestContext;
  fn context<'a>(&'a self, input: &'a PolicyContextInput) -> ModuleFuture<'a, PolicyContextResult>;
}

// ---------------------------------------------------------------------------
// Uploads
// ---------------------------------------------------------------------------

/// Upload instructions returned to a client for a staged parse upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadTarget {
  pub upload_url: String,
  pub method: String,
  pub headers: BTreeMap<String, String>,
  pub fields: Option<BTreeMap<String, String>>,
}

/// Input passed when preparing an upload target.
#[derive(Debug, Clone)]
pub struct PrepareUploadInput {
  pub upload_id: String,
  pub team_id: String,
  pub object_path: String,
  pub filename: String,
  pub content_type: Option<String>,
  pub expires_at: i64,
  pub max_bytes: u64,
  pub upload_ref: String,
  pub public_base_url: String,
}

/// Callback that runs after upload quota has been reserved.
pub type UploadCommit = Box<dyn FnOnce() + Send + 'static>;

/// Outcome of preparing an upload target.
pub enum PrepareUploadResult {
  Ok {
    target: UploadTarget,
    commit: Option<UploadCommit>,
  },
  Failed {
    status: u16,
    code: String,
    error: String,
  },
}

impl fmt::Debug for PrepareUploadResult {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Ok { target, commit } => f
        .debug_struct("Ok")
        .field("target", target)
        .field("commit", &commit.is_some())
        .finish(),
      Self::Failed {
        status,
        code,
        error,
      } => f
        .debug_struct("Failed")
        .field("status", status)
        .field("code", code)
        .field("error", error)
        .finish(),
    }
  }
}

/// Input passed when accepting a direct upload body on the API server.
#[derive(Debug, Clone)]
pub struct DirectUploadInput {
  pub upload_id: String,
  pub team_id: String,
  pub body: Vec<u8>,
}

/// Outcome of accepting a direct upload body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectUploadResult {
  Ok,
  Failed {
    status: u16,
    code: String,
    error: String,
  },
}

/// Reference metadata identifying a staged parse upload object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUploadRef {
  pub upload_id: String,
  pub team_id: String,
  pub object_path: String,
  pub max_bytes: u64,
}

/// Storage driver for staged parse uploads.
pub trait UploadDriver: Send + Sync {
  /// Stable identifier embedded in signed upload references (for example
  /// `"local"`).
  fn name(&self) -> &str;
  /// Prepares a client upload target before upload quota is reserved.
  fn prepare_upload<'a>(
    &'a self,
    input: PrepareUploadInput,
  ) -> Pin<Box<dyn Future<Output = PrepareUploadResult> + Send + 'a>>;
  /// Whether this driver accepts direct `PUT` uploads on the API server.
  fn supports_direct_upload(&self) -> bool {
    false
  }
  /// Direct-upload handler used by `PUT /v2/parse/upload/:uploadId`.
  fn receive_upload<'a>(
    &'a self,
    input: DirectUploadInput,
  ) -> Pin<Box<dyn Future<Output = DirectUploadResult> + Send + 'a>> {
    Box::pin(async move {
      let _ = input;
      DirectUploadResult::Failed {
        status: 404,
        code: "NOT_FOUND".to_string(),
        error: "Direct uploads are disabled.".to_string(),
      }
    })
  }
  /// Reads the uploaded bytes and verifies they fit within `ref.max_bytes`.
  fn read<'a>(
    &'a self,
    reference: StoredUploadRef,
  ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>>;
  /// Removes a stored upload object; missing objects are ignored.
  fn delete<'a>(
    &'a self,
    reference: StoredUploadRef,
  ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

/// Provides the storage driver for staged parse uploads.
pub trait UploadsModule: Send + Sync {
  fn driver(&self) -> Arc<dyn UploadDriver>;
}

// ---------------------------------------------------------------------------
// Job store
// ---------------------------------------------------------------------------

/// Job kinds tracked across queue and completion hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobKind {
  Scrape,
  Crawl,
  BatchScrape,
}

impl JobKind {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Scrape => "scrape",
      Self::Crawl => "crawl",
      Self::BatchScrape => "batchScrape",
    }
  }
}

/// Metadata identifying a job registered or recorded in the job store.
#[derive(Debug, Clone)]
pub struct JobRecord {
  pub id: String,
  pub kind: JobKind,
  pub ctx: RequestContext,
  pub request_id: Option<String>,
  pub expires_at_ms: Option<i64>,
  pub client_origin: Option<String>,
  pub estimated_jobs: Option<u32>,
  pub job_access: Option<bool>,
  pub url: Option<String>,
  pub credits_billed: Option<u64>,
  pub time_taken_seconds: Option<f64>,
  pub skip_nuq: bool,
  pub is_parse: bool,
}

/// Terminal outcome written to the job store when a job finishes.
#[derive(Debug, Clone)]
pub enum JobOutcome {
  Completed { document: Value },
  Failed { error: String },
}

pub type JobOwnerMatch = dyn Fn(&str) -> bool + Send + Sync;

/// Ownership and optional expiry metadata returned by `JobStoreModule::owner`.
#[derive(Clone)]
pub struct JobOwner {
  pub team_id: String,
  pub expires_at_ms: Option<i64>,
  pub matches_team: Option<Arc<JobOwnerMatch>>,
}

impl fmt::Debug for JobOwner {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("JobOwner")
      .field("team_id", &self.team_id)
      .field("expires_at_ms", &self.expires_at_ms)
      .field("matches_team", &self.matches_team.is_some())
      .finish()
  }
}

/// Terminal state of a stored job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredJobState {
  Completed,
  Failed,
}

/// Terminal state and optional document read from the job store.
#[derive(Debug, Clone)]
pub struct StoredJob {
  pub state: StoredJobState,
  pub document: Option<Value>,
  pub error: Option<String>,
  pub completed_at_ms: Option<i64>,
}

/// Job store module: registration, ownership/state reads, terminal recording
/// and usage lookup.
pub trait JobStoreModule: Send + Sync {
  /// True for the built-in queue-backed store, whose `owner`/`read` results
  /// live in the scrape queue: core controllers fall back to their queue
  /// handle when this store returns `None` so the default self-hosted
  /// behavior is preserved. Custom stores leave this `false` and answer
  /// ownership/state themselves.
  fn delegates_to_queue(&self) -> bool {
    false
  }
  fn stores_results_externally(&self) -> bool;
  fn register<'a>(&'a self, job: &'a JobRecord) -> ModuleFuture<'a, Result<(), String>>;
  fn owner<'a>(
    &'a self,
    id: &'a str,
    kind: JobKind,
  ) -> ModuleFuture<'a, Result<Option<JobOwner>, String>>;
  fn read<'a>(
    &'a self,
    id: &'a str,
    kind: JobKind,
  ) -> ModuleFuture<'a, Result<Option<StoredJob>, String>>;
  fn record<'a>(
    &'a self,
    job: &'a JobRecord,
    outcome: &'a JobOutcome,
  ) -> ModuleFuture<'a, Result<(), String>>;
  fn usage<'a>(&'a self, request_id: &'a str) -> ModuleFuture<'a, Result<Option<u64>, String>>;
  fn remove<'a>(&'a self, id: &'a str, kind: JobKind) -> ModuleFuture<'a, Result<(), String>>;
}

// ---------------------------------------------------------------------------
// Idempotency
// ---------------------------------------------------------------------------

/// Atomic set-if-absent backend for idempotency claims.
pub type SetIfAbsentFn = Arc<
  dyn Fn(String, u64) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send>> + Send + Sync,
>;

/// Idempotency module: claims a team-scoped key once.
pub trait IdempotencyModule: Send + Sync {
  fn claim<'a>(
    &'a self,
    key: &'a str,
    ctx: &'a RequestContext,
  ) -> ModuleFuture<'a, Result<bool, String>>;

  /// True when this is the built-in module backed by the process
  /// `REDIS_URL` configuration. Core controllers use the application
  /// config's Redis connection when that variable is unset so hermetic
  /// deployments and tests keep the default self-hosted behavior.
  fn uses_env_redis(&self) -> bool {
    false
  }
}

/// Default 24 hour TTL for claimed idempotency keys.
pub const DEFAULT_IDEMPOTENCY_TTL_SECONDS: u64 = 24 * 60 * 60;

/// Redis-backed idempotency module using atomic `SET NX EX` scoped by team id.
/// The default backend loads its Redis client lazily on the first claim so
/// constructing the module has no import-time side effects.
#[derive(Clone)]
pub struct RedisIdempotency {
  ttl_seconds: u64,
  set_if_absent: SetIfAbsentFn,
  env_backed: bool,
}

impl fmt::Debug for RedisIdempotency {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RedisIdempotency")
      .field("ttl_seconds", &self.ttl_seconds)
      .finish()
  }
}

impl RedisIdempotency {
  /// Uses the default fail-fast Redis client and the 24 hour TTL.
  pub fn new() -> Result<Self, String> {
    Self::with_ttl(DEFAULT_IDEMPOTENCY_TTL_SECONDS)
  }

  pub fn with_ttl(ttl_seconds: u64) -> Result<Self, String> {
    if ttl_seconds == 0 {
      return Err("Invalid idempotency ttlSeconds".to_string());
    }
    let client = Arc::new(tokio::sync::Mutex::new(
      None::<redis::aio::ConnectionManager>,
    ));
    let set_if_absent: SetIfAbsentFn = Arc::new(move |key, ttl| {
      let client = Arc::clone(&client);
      Box::pin(async move {
        let config = Config::from_env();
        let Some(url) = config
          .redis_url
          .as_deref()
          .map(str::trim)
          .filter(|url| !url.is_empty())
          .map(str::to_string)
        else {
          return Err("REDIS_URL is not configured".to_string());
        };
        let mut guard = client.lock().await;
        if guard.is_none() {
          let manager = firecrawl_queue::connect_redis(&url)
            .await
            .map_err(|error| error.to_string())?;
          *guard = Some(manager);
        }
        let Some(manager) = guard.as_mut() else {
          return Err("REDIS_URL is not configured".to_string());
        };
        let result: Option<String> = redis::cmd("SET")
          .arg(&key)
          .arg("1")
          .arg("EX")
          .arg(ttl)
          .arg("NX")
          .query_async(manager)
          .await
          .map_err(|error| error.to_string())?;
        Ok(result.as_deref() == Some("OK"))
      })
    });
    Ok(Self::from_valid_parts_with_backend(
      ttl_seconds,
      set_if_absent,
      true,
    ))
  }

  /// Uses a custom atomic set-if-absent backend.
  pub fn with_backend(ttl_seconds: u64, set_if_absent: SetIfAbsentFn) -> Result<Self, String> {
    if ttl_seconds == 0 {
      return Err("Invalid idempotency ttlSeconds".to_string());
    }
    Ok(Self::from_valid_parts_with_backend(
      ttl_seconds,
      set_if_absent,
      false,
    ))
  }

  /// Builds the module from an already-validated TTL.
  pub(crate) fn from_valid_parts(ttl_seconds: u64, set_if_absent: SetIfAbsentFn) -> Self {
    Self::from_valid_parts_with_backend(ttl_seconds, set_if_absent, false)
  }

  fn from_valid_parts_with_backend(
    ttl_seconds: u64,
    set_if_absent: SetIfAbsentFn,
    env_backed: bool,
  ) -> Self {
    Self {
      ttl_seconds,
      set_if_absent,
      env_backed,
    }
  }

  pub fn ttl_seconds(&self) -> u64 {
    self.ttl_seconds
  }
}

impl IdempotencyModule for RedisIdempotency {
  fn claim<'a>(
    &'a self,
    key: &'a str,
    ctx: &'a RequestContext,
  ) -> ModuleFuture<'a, Result<bool, String>> {
    let scoped = format!("idempotency:{}:{key}", ctx.team_id);
    let backend = Arc::clone(&self.set_if_absent);
    let ttl = self.ttl_seconds;
    Box::pin(async move { backend(scoped, ttl).await })
  }

  fn uses_env_redis(&self) -> bool {
    self.env_backed
  }
}

// ---------------------------------------------------------------------------
// Webhooks
// ---------------------------------------------------------------------------

/// Context passed to a webhook delivery.
#[derive(Debug, Clone, Default)]
pub struct WebhookContext {
  pub team_id: Option<String>,
  pub job_id: Option<String>,
  pub event: Option<String>,
  pub request_id: Option<String>,
  pub ctx: Option<RequestContext>,
}

/// One webhook delivery.
#[derive(Debug, Clone, Default)]
pub struct WebhookDelivery {
  pub url: String,
  pub payload: Value,
  pub headers: BTreeMap<String, String>,
}

/// Outcome of the HTTP send performed for a delivery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookResponse {
  pub ok: bool,
  pub status: u16,
}

/// Outcome reported by the webhooks module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebhookDeliveryResult {
  pub delivered: bool,
  pub queued: bool,
  pub status_code: Option<u16>,
}

/// Sends one delivery. The module awaits it and reports the outcome.
pub type WebhookSendFuture<'a> =
  Pin<Box<dyn Future<Output = Result<WebhookResponse, String>> + Send + 'a>>;

/// Webhook signing and delivery module.
pub trait WebhooksModule: Send + Sync {
  fn signing_secret<'a>(&'a self) -> ModuleFuture<'a, Option<String>>;
  fn shutdown(&self) -> ModuleFuture<'_, Result<(), String>> {
    Box::pin(async { Ok(()) })
  }
  fn deliver<'a>(
    &'a self,
    ctx: &'a WebhookContext,
    delivery: &'a WebhookDelivery,
    send: WebhookSendFuture<'a>,
  ) -> ModuleFuture<'a, Result<WebhookDeliveryResult, String>>;
}

// ---------------------------------------------------------------------------
// Default implementations
// ---------------------------------------------------------------------------

/// Default authentication module that admits every request under one fixed
/// team id (`"bypass"` by default).
#[derive(Debug, Clone)]
pub struct OpenAuth {
  team_id: String,
}

impl OpenAuth {
  pub fn new(team_id: impl Into<String>) -> Self {
    Self {
      team_id: team_id.into(),
    }
  }

  pub fn team_id(&self) -> &str {
    &self.team_id
  }
}

impl Default for OpenAuth {
  fn default() -> Self {
    Self::new("bypass")
  }
}

impl AuthModule for OpenAuth {
  fn authenticate<'a>(&'a self, _request: &'a AuthRequest) -> ModuleFuture<'a, AuthResult> {
    Box::pin(async move { AuthResult::allow(self.team_id.clone()) })
  }
}

/// Empty blocklist that initializes as a no-op and allows every URL.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBlocklist;

impl BlocklistModule for NoBlocklist {
  fn init<'a>(&'a self) -> ModuleFuture<'a, Result<(), String>> {
    Box::pin(async { Ok(()) })
  }

  fn is_blocked(
    &self,
    _url: &str,
    _ctx: &RequestContext,
    _options: &BlocklistCheckOptions,
  ) -> bool {
    false
  }

  fn has_scoped_rules(&self, _ctx: &RequestContext) -> bool {
    false
  }
}

/// Default limits module: unlimited concurrency, base priority and no queue
/// backend override.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoLimits;

impl LimitsModule for NoLimits {
  fn concurrency<'a>(&'a self, _ctx: &'a RequestContext) -> ModuleFuture<'a, Option<u32>> {
    Box::pin(async { None })
  }

  fn team_concurrency<'a>(&'a self, _team_id: &'a str) -> ModuleFuture<'a, Option<u32>> {
    Box::pin(async { None })
  }

  fn job_priority<'a>(&'a self, input: &'a JobPriorityInput) -> ModuleFuture<'a, i32> {
    Box::pin(async move { input.base })
  }

  fn queue_backend<'a>(
    &'a self,
    _ctx: &'a RequestContext,
  ) -> ModuleFuture<'a, Option<QueueBackendOverride>> {
    Box::pin(async { None })
  }
}

/// Default billing module: authorizes every request and records no charges.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnmeteredBilling;

impl BillingModule for UnmeteredBilling {
  fn authorize<'a>(&'a self, _input: &'a AuthorizeInput) -> ModuleFuture<'a, Authorization> {
    Box::pin(async {
      Authorization::Allowed {
        max_units: None,
        clamped_limit: None,
        handle: None,
        bypass_billing: false,
      }
    })
  }

  fn charge<'a>(&'a self, _event: &'a ChargeEvent) -> ModuleFuture<'a, Option<u64>> {
    Box::pin(async { None })
  }
}

/// Default user-facing messages that direct operators to local logs and
/// configuration.
#[derive(Debug, Clone, Copy, Default)]
pub struct LogsMessages;

impl MessagesModule for LogsMessages {
  fn error_contact(&self, error_id: Option<&str>) -> String {
    match error_id {
      Some(error_id) => {
        format!("An error occurred. Please check your logs for more details. Error ID: {error_id}")
      }
      None => "An error occurred. Please check your logs for more details.".to_string(),
    }
  }

  fn restricted_country_contact(&self) -> String {
    "Please check your server configuration.".to_string()
  }

  fn all_engines_failed_contact(&self) -> String {
    "Check your server logs for more detailed error information from each engine.".to_string()
  }

  fn file_fetch_proxy_error(&self, kind: FetchProxyFileKind) -> String {
    format!(
      "Failed to download the {} file because the configured proxy could not establish a connection to the website (the proxy rejected the tunneling request). Check your proxy configuration (PROXY_SERVER) and whether the target site is reachable from it, then retry.",
      kind.as_str()
    )
  }

  fn file_prefetch_failed_contact(&self) -> String {
    "Check your server logs for more details about the specific protection mechanism encountered."
      .to_string()
  }
}

/// Default policy module: admits every request, preserves caller-requested
/// `zeroDataRetention`/`lockdown`/`ignoreRobotsTxt`/`robotsUserAgent`, and
/// propagates `zeroDataRetention`, `usOnly` and `dataPolicy` to system
/// sub-requests.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnrestrictedPolicy;

impl UnrestrictedPolicy {
  fn base_context(team_id: &str) -> RequestContext {
    request_context(RequestFacts {
      team_id: team_id.to_string(),
      ..RequestFacts::default()
    })
  }
}

impl PolicyModule for UnrestrictedPolicy {
  fn admit<'a>(&'a self, input: &'a AdmitInput) -> ModuleFuture<'a, PolicyAdmission> {
    Box::pin(async move {
      let body = &input.body;
      let enterprise_has = |mode: &str| {
        body
          .get("enterprise")
          .and_then(Value::as_array)
          .is_some_and(|modes| modes.iter().any(|entry| entry.as_str() == Some(mode)))
      };
      let body_zdr = body.get("zeroDataRetention").and_then(Value::as_bool) == Some(true);
      let body_lockdown = body.get("lockdown").and_then(Value::as_bool) == Some(true);
      let zero_data_retention = body_zdr
        || body_lockdown
        || (input.kind == "search" && (enterprise_has("zdr") || enterprise_has("anon")));
      let mut ctx = Self::base_context(&input.caller.team_id);
      ctx.zero_data_retention = zero_data_retention;
      if let Some(ignore) = body.get("ignoreRobotsTxt").and_then(Value::as_bool) {
        ctx.ignore_robots_txt = Some(ignore);
      }
      if let Some(user_agent) = body.get("robotsUserAgent").and_then(Value::as_str) {
        ctx.robots_user_agent = Some(user_agent.to_string());
      }
      if body_lockdown {
        ctx.lockdown = Some(true);
      }
      PolicyAdmission::allow(ctx, input.body.clone())
    })
  }

  fn system(&self, purpose: &str, parent: Option<&RequestContext>) -> RequestContext {
    let mut ctx = Self::base_context(purpose);
    ctx.zero_data_retention = parent.is_some_and(|parent| parent.zero_data_retention);
    if let Some(parent) = parent {
      if parent.us_only == Some(true) {
        ctx.us_only = Some(true);
      }
      if parent.data_policy.is_some() {
        ctx.data_policy = parent.data_policy.clone();
      }
    }
    ctx
  }

  fn context<'a>(&'a self, input: &'a PolicyContextInput) -> ModuleFuture<'a, PolicyContextResult> {
    Box::pin(async move {
      PolicyContextResult::Ok {
        ctx: Self::base_context(&input.caller.team_id),
        headers: BTreeMap::new(),
      }
    })
  }
}

#[derive(Debug, Clone)]
struct LocalUploadRecord {
  buffer: Option<Vec<u8>>,
  #[allow(dead_code)]
  filename: String,
  #[allow(dead_code)]
  content_type: Option<String>,
  team_id: String,
  expires_at: i64,
  max_bytes: u64,
}

/// In-memory upload storage for single-instance deployments.
#[derive(Clone, Default)]
pub struct MemoryUploads {
  local_uploads: Arc<Mutex<HashMap<String, LocalUploadRecord>>>,
}

impl fmt::Debug for MemoryUploads {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("MemoryUploads").finish()
  }
}

/// Percent-encoding compatible with JavaScript's `encodeURIComponent`: a
/// space becomes `%20` (not `+`) and `/` becomes `%2F`.
fn encode_uri_component(input: &str) -> String {
  let mut out = String::with_capacity(input.len());
  for byte in input.bytes() {
    let ch = byte as char;
    if ch.is_ascii_alphanumeric()
      || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
    {
      out.push(ch);
    } else {
      out.push('%');
      out.push_str(&format!("{byte:02X}"));
    }
  }
  out
}

impl MemoryUploads {
  pub fn new() -> Self {
    Self::default()
  }

  fn cleanup_expired(local_uploads: &Mutex<HashMap<String, LocalUploadRecord>>, now: i64) {
    if let Ok(mut uploads) = local_uploads.lock() {
      uploads.retain(|_, record| now <= record.expires_at);
    }
  }
}

struct MemoryUploadDriver {
  local_uploads: Arc<Mutex<HashMap<String, LocalUploadRecord>>>,
}

impl UploadDriver for MemoryUploadDriver {
  fn name(&self) -> &str {
    "local"
  }

  fn prepare_upload<'a>(
    &'a self,
    input: PrepareUploadInput,
  ) -> Pin<Box<dyn Future<Output = PrepareUploadResult> + Send + 'a>> {
    Box::pin(async move {
      MemoryUploads::cleanup_expired(&self.local_uploads, now_ms());
      let base_url = input.public_base_url.trim_end_matches('/');
      let encoded_ref = encode_uri_component(&input.upload_ref);
      let content_type = input
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
      let target = UploadTarget {
        upload_url: format!(
          "{base_url}/v2/parse/upload/{}?uploadRef={encoded_ref}",
          input.upload_id
        ),
        method: "PUT".to_string(),
        headers: BTreeMap::from([("Content-Type".to_string(), content_type.clone())]),
        fields: None,
      };
      let records = Arc::clone(&self.local_uploads);
      let upload_id = input.upload_id;
      let filename = input.filename;
      let team_id = input.team_id;
      let expires_at = input.expires_at;
      let max_bytes = input.max_bytes;
      let commit: UploadCommit = Box::new(move || {
        if let Ok(mut uploads) = records.lock() {
          uploads.insert(
            upload_id,
            LocalUploadRecord {
              buffer: None,
              filename,
              content_type: Some(content_type),
              team_id,
              expires_at,
              max_bytes,
            },
          );
        }
      });
      PrepareUploadResult::Ok {
        target,
        commit: Some(commit),
      }
    })
  }

  fn supports_direct_upload(&self) -> bool {
    true
  }

  fn receive_upload<'a>(
    &'a self,
    input: DirectUploadInput,
  ) -> Pin<Box<dyn Future<Output = DirectUploadResult> + Send + 'a>> {
    Box::pin(async move {
      MemoryUploads::cleanup_expired(&self.local_uploads, now_ms());
      let Ok(mut uploads) = self.local_uploads.lock() else {
        return DirectUploadResult::Failed {
          status: 500,
          code: "INTERNAL".to_string(),
          error: "Upload storage is unavailable.".to_string(),
        };
      };
      let Some(record) = uploads.get_mut(&input.upload_id) else {
        return DirectUploadResult::Failed {
          status: 404,
          code: "NOT_FOUND".to_string(),
          error: "Upload URL not found or expired.".to_string(),
        };
      };
      if record.team_id != input.team_id {
        return DirectUploadResult::Failed {
          status: 404,
          code: "NOT_FOUND".to_string(),
          error: "Upload URL not found or expired.".to_string(),
        };
      }
      if u64::try_from(input.body.len()).unwrap_or(u64::MAX) > record.max_bytes {
        return DirectUploadResult::Failed {
          status: 400,
          code: "BAD_REQUEST".to_string(),
          error: "Uploaded file exceeds maximum size of 50MB.".to_string(),
        };
      }
      record.buffer = Some(input.body);
      DirectUploadResult::Ok
    })
  }

  fn read<'a>(
    &'a self,
    reference: StoredUploadRef,
  ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>> {
    Box::pin(async move {
      MemoryUploads::cleanup_expired(&self.local_uploads, now_ms());
      let uploads = match self.local_uploads.lock() {
        Ok(uploads) => uploads,
        Err(poisoned) => poisoned.into_inner(),
      };
      let Some(record) = uploads.get(&reference.upload_id) else {
        return Err("Uploaded file is not available. Upload the file before parsing.".to_string());
      };
      if record.team_id != reference.team_id {
        return Err("Uploaded file is not available. Upload the file before parsing.".to_string());
      }
      let Some(buffer) = record.buffer.as_ref() else {
        return Err("Uploaded file is not available. Upload the file before parsing.".to_string());
      };
      if u64::try_from(buffer.len()).unwrap_or(u64::MAX) > reference.max_bytes {
        return Err("Uploaded file exceeds maximum size of 50MB.".to_string());
      }
      Ok(buffer.clone())
    })
  }

  fn delete<'a>(
    &'a self,
    reference: StoredUploadRef,
  ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
      if let Ok(mut uploads) = self.local_uploads.lock() {
        uploads.remove(&reference.upload_id);
      }
      Ok(())
    })
  }
}

impl UploadsModule for MemoryUploads {
  fn driver(&self) -> Arc<dyn UploadDriver> {
    Arc::new(MemoryUploadDriver {
      local_uploads: Arc::clone(&self.local_uploads),
    })
  }
}

/// Default open-source job store: registration, terminal recording and
/// removal are no-ops because finished queue payloads stay inline; usage
/// returns `None`. Deployments that store results externally replace this
/// slot.
#[derive(Debug, Clone, Copy, Default)]
pub struct QueueJobStore;

impl JobStoreModule for QueueJobStore {
  fn delegates_to_queue(&self) -> bool {
    true
  }

  fn stores_results_externally(&self) -> bool {
    false
  }

  fn register<'a>(&'a self, _job: &'a JobRecord) -> ModuleFuture<'a, Result<(), String>> {
    Box::pin(async { Ok(()) })
  }

  fn owner<'a>(
    &'a self,
    _id: &'a str,
    _kind: JobKind,
  ) -> ModuleFuture<'a, Result<Option<JobOwner>, String>> {
    Box::pin(async { Ok(None) })
  }

  fn read<'a>(
    &'a self,
    _id: &'a str,
    _kind: JobKind,
  ) -> ModuleFuture<'a, Result<Option<StoredJob>, String>> {
    Box::pin(async { Ok(None) })
  }

  fn record<'a>(
    &'a self,
    _job: &'a JobRecord,
    _outcome: &'a JobOutcome,
  ) -> ModuleFuture<'a, Result<(), String>> {
    Box::pin(async { Ok(()) })
  }

  fn usage<'a>(&'a self, _request_id: &'a str) -> ModuleFuture<'a, Result<Option<u64>, String>> {
    Box::pin(async { Ok(None) })
  }

  fn remove<'a>(&'a self, _id: &'a str, _kind: JobKind) -> ModuleFuture<'a, Result<(), String>> {
    Box::pin(async { Ok(()) })
  }
}

/// Where a direct webhooks module reads its HMAC signing secret from.
#[derive(Clone)]
enum WebhookSecret {
  Explicit(Option<String>),
  Lazy(Arc<dyn Fn() -> Option<String> + Send + Sync>),
}

/// In-process webhook module that reads `SELF_HOSTED_WEBHOOK_HMAC_SECRET`
/// lazily at call time and sends webhook deliveries directly over HTTP.
#[derive(Clone)]
pub struct DirectWebhooks {
  secret: WebhookSecret,
}

impl fmt::Debug for DirectWebhooks {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("DirectWebhooks").finish()
  }
}

impl Default for DirectWebhooks {
  fn default() -> Self {
    Self::from_config()
  }
}

impl DirectWebhooks {
  /// Reads `SELF_HOSTED_WEBHOOK_HMAC_SECRET` from configuration at call time.
  pub fn from_config() -> Self {
    Self {
      secret: WebhookSecret::Lazy(Arc::new(|| {
        Config::from_env().self_hosted_webhook_hmac_secret
      })),
    }
  }

  /// Uses an explicit static secret (`None` means no secret).
  pub fn with_secret(secret: Option<String>) -> Self {
    Self {
      secret: WebhookSecret::Explicit(secret),
    }
  }

  /// Uses a lazy secret resolver.
  pub fn with_resolver(resolver: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
    Self {
      secret: WebhookSecret::Lazy(Arc::new(resolver)),
    }
  }
}

impl WebhooksModule for DirectWebhooks {
  fn signing_secret<'a>(&'a self) -> ModuleFuture<'a, Option<String>> {
    Box::pin(async move {
      match &self.secret {
        WebhookSecret::Explicit(secret) => secret.clone(),
        WebhookSecret::Lazy(resolver) => resolver(),
      }
    })
  }

  fn deliver<'a>(
    &'a self,
    _ctx: &'a WebhookContext,
    _delivery: &'a WebhookDelivery,
    send: WebhookSendFuture<'a>,
  ) -> ModuleFuture<'a, Result<WebhookDeliveryResult, String>> {
    Box::pin(async move {
      let response = send.await?;
      Ok(WebhookDeliveryResult {
        delivered: response.ok,
        queued: false,
        status_code: Some(response.status),
      })
    })
  }
}

// ---------------------------------------------------------------------------
// Module table and configuration
// ---------------------------------------------------------------------------

/// The ten module slots of a service, frozen at service creation.
#[derive(Clone)]
pub struct Modules {
  pub auth: Arc<dyn AuthModule>,
  pub billing: Arc<dyn BillingModule>,
  pub blocklist: Arc<dyn BlocklistModule>,
  pub limits: Arc<dyn LimitsModule>,
  pub messages: Arc<dyn MessagesModule>,
  pub policy: Arc<dyn PolicyModule>,
  pub uploads: Arc<dyn UploadsModule>,
  pub job_store: Arc<dyn JobStoreModule>,
  pub idempotency: Arc<dyn IdempotencyModule>,
  pub webhooks: Arc<dyn WebhooksModule>,
}

impl fmt::Debug for Modules {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Modules")
      .field("modules", &self.names())
      .finish()
  }
}

impl Modules {
  /// Slot names in upstream spelling, sorted alphabetically.
  pub fn names(&self) -> Vec<&'static str> {
    vec![
      "auth",
      "billing",
      "blocklist",
      "idempotency",
      "jobStore",
      "limits",
      "messages",
      "policy",
      "uploads",
      "webhooks",
    ]
  }

  /// Builds the module table from a configuration, filling omitted slots
  /// with the built-in defaults.
  pub fn from_config(config: ModulesConfig) -> Self {
    let defaults = crate::service::defaults::default_modules();
    Self {
      auth: config.auth.unwrap_or(defaults.auth),
      billing: config.billing.unwrap_or(defaults.billing),
      blocklist: config.blocklist.unwrap_or(defaults.blocklist),
      limits: config.limits.unwrap_or(defaults.limits),
      messages: config.messages.unwrap_or(defaults.messages),
      policy: config.policy.unwrap_or(defaults.policy),
      uploads: config.uploads.unwrap_or(defaults.uploads),
      job_store: config.job_store.unwrap_or(defaults.job_store),
      idempotency: config.idempotency.unwrap_or(defaults.idempotency),
      webhooks: config.webhooks.unwrap_or(defaults.webhooks),
    }
  }
}

/// Module slot overrides; omitted slots use the built-in defaults.
#[derive(Clone, Default)]
pub struct ModulesConfig {
  pub auth: Option<Arc<dyn AuthModule>>,
  pub billing: Option<Arc<dyn BillingModule>>,
  pub blocklist: Option<Arc<dyn BlocklistModule>>,
  pub limits: Option<Arc<dyn LimitsModule>>,
  pub messages: Option<Arc<dyn MessagesModule>>,
  pub policy: Option<Arc<dyn PolicyModule>>,
  pub uploads: Option<Arc<dyn UploadsModule>>,
  pub job_store: Option<Arc<dyn JobStoreModule>>,
  pub idempotency: Option<Arc<dyn IdempotencyModule>>,
  pub webhooks: Option<Arc<dyn WebhooksModule>>,
}

impl fmt::Debug for ModulesConfig {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut set: Vec<&'static str> = Vec::new();
    if self.auth.is_some() {
      set.push("auth");
    }
    if self.billing.is_some() {
      set.push("billing");
    }
    if self.blocklist.is_some() {
      set.push("blocklist");
    }
    if self.limits.is_some() {
      set.push("limits");
    }
    if self.messages.is_some() {
      set.push("messages");
    }
    if self.policy.is_some() {
      set.push("policy");
    }
    if self.uploads.is_some() {
      set.push("uploads");
    }
    if self.job_store.is_some() {
      set.push("jobStore");
    }
    if self.idempotency.is_some() {
      set.push("idempotency");
    }
    if self.webhooks.is_some() {
      set.push("webhooks");
    }
    f.debug_struct("ModulesConfig")
      .field("overrides", &set)
      .finish()
  }
}

impl ModulesConfig {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn auth(mut self, module: impl AuthModule + 'static) -> Self {
    self.auth = Some(Arc::new(module));
    self
  }

  pub fn billing(mut self, module: impl BillingModule + 'static) -> Self {
    self.billing = Some(Arc::new(module));
    self
  }

  pub fn blocklist(mut self, module: impl BlocklistModule + 'static) -> Self {
    self.blocklist = Some(Arc::new(module));
    self
  }

  pub fn limits(mut self, module: impl LimitsModule + 'static) -> Self {
    self.limits = Some(Arc::new(module));
    self
  }

  pub fn messages(mut self, module: impl MessagesModule + 'static) -> Self {
    self.messages = Some(Arc::new(module));
    self
  }

  pub fn policy(mut self, module: impl PolicyModule + 'static) -> Self {
    self.policy = Some(Arc::new(module));
    self
  }

  pub fn uploads(mut self, module: impl UploadsModule + 'static) -> Self {
    self.uploads = Some(Arc::new(module));
    self
  }

  pub fn job_store(mut self, module: impl JobStoreModule + 'static) -> Self {
    self.job_store = Some(Arc::new(module));
    self
  }

  pub fn idempotency(mut self, module: impl IdempotencyModule + 'static) -> Self {
    self.idempotency = Some(Arc::new(module));
    self
  }

  pub fn webhooks(mut self, module: impl WebhooksModule + 'static) -> Self {
    self.webhooks = Some(Arc::new(module));
    self
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::{AtomicUsize, Ordering};

  fn ctx(team: &str) -> RequestContext {
    request_context(RequestFacts {
      team_id: team.to_string(),
      ..RequestFacts::default()
    })
  }

  #[tokio::test]
  async fn no_limits_returns_unlimited_concurrency_base_priority_and_no_backend() {
    let limits = NoLimits;
    let context = ctx("t1");
    assert_eq!(limits.concurrency(&context).await, None);
    assert_eq!(limits.team_concurrency("t1").await, None);
    assert_eq!(
      limits
        .job_priority(&JobPriorityInput {
          ctx: context.clone(),
          base: 7,
        })
        .await,
      7
    );
    assert_eq!(limits.queue_backend(&context).await, None);
  }

  #[test]
  fn logs_messages_match_upstream_wording() {
    let messages = LogsMessages;
    assert_eq!(
      messages.error_contact(Some("e1")),
      "An error occurred. Please check your logs for more details. Error ID: e1"
    );
    assert_eq!(
      messages.error_contact(None),
      "An error occurred. Please check your logs for more details."
    );
    assert_eq!(
      messages.restricted_country_contact(),
      "Please check your server configuration."
    );
    assert_eq!(
      messages.all_engines_failed_contact(),
      "Check your server logs for more detailed error information from each engine."
    );
    assert!(
      messages
        .file_fetch_proxy_error(FetchProxyFileKind::Pdf)
        .contains("download the PDF file")
    );
    assert!(
      messages
        .file_fetch_proxy_error(FetchProxyFileKind::Document)
        .contains("download the document file")
    );
    assert_eq!(
      messages.file_prefetch_failed_contact(),
      "Check your server logs for more details about the specific protection mechanism encountered."
    );
  }

  #[tokio::test]
  async fn memory_uploads_prepare_commit_receive_read_and_delete() {
    let uploads = MemoryUploads::new();
    let driver = uploads.driver();
    assert_eq!(driver.name(), "local");
    assert!(driver.supports_direct_upload());
    let prepared = driver
      .prepare_upload(PrepareUploadInput {
        upload_id: "u1".into(),
        team_id: "team-1".into(),
        object_path: "path/u1".into(),
        filename: "doc.html".into(),
        content_type: None,
        expires_at: now_ms().saturating_add(60_000),
        max_bytes: 1024,
        upload_ref: "a b/c".into(),
        public_base_url: "https://api.example.test/".into(),
      })
      .await;
    let PrepareUploadResult::Ok { target, commit } = prepared else {
      return;
    };
    assert_eq!(target.method, "PUT");
    assert_eq!(
      target.upload_url,
      "https://api.example.test/v2/parse/upload/u1?uploadRef=a%20b%2Fc"
    );
    assert_eq!(
      target.headers.get("Content-Type").map(String::as_str),
      Some("application/octet-stream")
    );
    // Before commit the upload is unknown.
    let early = driver
      .receive_upload(DirectUploadInput {
        upload_id: "u1".into(),
        team_id: "team-1".into(),
        body: b"hello".to_vec(),
      })
      .await;
    assert!(matches!(
      early,
      DirectUploadResult::Failed { status: 404, .. }
    ));
    if let Some(commit) = commit {
      commit();
    }
    let stored_ref = StoredUploadRef {
      upload_id: "u1".into(),
      team_id: "team-1".into(),
      object_path: "path/u1".into(),
      max_bytes: 1024,
    };
    // Unavailable before the upload body arrives.
    assert!(driver.read(stored_ref.clone()).await.is_err());
    // Wrong team gets not found.
    let wrong_team = driver
      .receive_upload(DirectUploadInput {
        upload_id: "u1".into(),
        team_id: "other".into(),
        body: b"hello".to_vec(),
      })
      .await;
    assert!(matches!(
      wrong_team,
      DirectUploadResult::Failed { status: 404, .. }
    ));
    // Too large body is rejected.
    let too_large = driver
      .receive_upload(DirectUploadInput {
        upload_id: "u1".into(),
        team_id: "team-1".into(),
        body: vec![0u8; 2048],
      })
      .await;
    assert!(matches!(
      too_large,
      DirectUploadResult::Failed { status: 400, .. }
    ));
    assert_eq!(
      driver
        .receive_upload(DirectUploadInput {
          upload_id: "u1".into(),
          team_id: "team-1".into(),
          body: b"hello".to_vec(),
        })
        .await,
      DirectUploadResult::Ok
    );
    assert_eq!(
      driver.read(stored_ref.clone()).await.ok(),
      Some(b"hello".to_vec())
    );
    // A smaller read cap rejects the stored body.
    let capped = StoredUploadRef {
      max_bytes: 2,
      ..stored_ref.clone()
    };
    assert!(driver.read(capped).await.is_err());
    assert!(driver.delete(stored_ref.clone()).await.is_ok());
    assert!(driver.read(stored_ref).await.is_err());
  }

  #[tokio::test]
  async fn memory_uploads_evicts_expired_records() {
    let uploads = MemoryUploads::new();
    let driver = uploads.driver();
    let prepared = driver
      .prepare_upload(PrepareUploadInput {
        upload_id: "expired".into(),
        team_id: "t".into(),
        object_path: "p".into(),
        filename: "f".into(),
        content_type: Some("text/html".into()),
        expires_at: now_ms().saturating_sub(1),
        max_bytes: 100,
        upload_ref: "ref".into(),
        public_base_url: "https://api.example.test".into(),
      })
      .await;
    if let PrepareUploadResult::Ok {
      commit: Some(commit),
      ..
    } = prepared
    {
      commit();
    }
    let result = driver
      .receive_upload(DirectUploadInput {
        upload_id: "expired".into(),
        team_id: "t".into(),
        body: b"x".to_vec(),
      })
      .await;
    assert!(matches!(
      result,
      DirectUploadResult::Failed { status: 404, .. }
    ));
  }

  #[tokio::test]
  async fn no_blocklist_and_open_auth_defaults() {
    let blocklist = NoBlocklist;
    assert!(blocklist.init().await.is_ok());
    let ctx = ctx("bypass");
    assert!(!blocklist.is_blocked(
      "https://example.test",
      &ctx,
      &BlocklistCheckOptions::default()
    ));
    assert!(!blocklist.has_scoped_rules(&ctx));

    let auth = OpenAuth::default();
    let allowed = auth.authenticate(&AuthRequest::default()).await;
    assert_eq!(allowed, AuthResult::allow("bypass"));
    let custom = OpenAuth::new("acme");
    assert_eq!(
      custom.authenticate(&AuthRequest::default()).await,
      AuthResult::allow("acme")
    );
  }

  #[tokio::test]
  async fn redis_idempotency_claims_team_scoped_keys_and_rejects_invalid_ttl() {
    assert!(RedisIdempotency::with_ttl(0).is_err());
    let seen = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));
    let claimed = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    let seen_clone = Arc::clone(&seen);
    let claimed_clone = Arc::clone(&claimed);
    let backend: SetIfAbsentFn = Arc::new(move |key, ttl| {
      let seen = Arc::clone(&seen_clone);
      let claimed = Arc::clone(&claimed_clone);
      Box::pin(async move {
        if let Ok(mut seen) = seen.lock() {
          seen.push((key.clone(), ttl));
        }
        let inserted = claimed
          .lock()
          .map(|mut set| set.insert(key))
          .unwrap_or(false);
        Ok(inserted)
      })
    });
    let module = RedisIdempotency::with_backend(120, backend);
    let Some(module) = module.ok() else {
      return;
    };
    assert_eq!(module.ttl_seconds(), 120);
    let team = ctx("team-1");
    assert_eq!(module.claim("k1", &team).await, Ok(true));
    assert_eq!(module.claim("k1", &team).await, Ok(false));
    assert_eq!(
      seen.lock().map(|v| v.clone()).unwrap_or_default(),
      vec![
        ("idempotency:team-1:k1".to_string(), 120),
        ("idempotency:team-1:k1".to_string(), 120)
      ]
    );
    // A different team has its own namespace.
    assert_eq!(module.claim("k1", &ctx("team-2")).await, Ok(true));
  }

  #[tokio::test]
  async fn direct_webhooks_resolves_static_undefined_and_lazy_secrets_and_delivers() {
    let explicit = DirectWebhooks::with_secret(Some("s1".into()));
    assert_eq!(explicit.signing_secret().await, Some("s1".to_string()));
    let none = DirectWebhooks::with_secret(None);
    assert_eq!(none.signing_secret().await, None);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let lazy = DirectWebhooks::with_resolver(move || {
      counter.fetch_add(1, Ordering::SeqCst);
      Some("lazy".to_string())
    });
    assert_eq!(lazy.signing_secret().await, Some("lazy".to_string()));
    assert_eq!(lazy.signing_secret().await, Some("lazy".to_string()));
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let context = WebhookContext::default();
    let delivery = WebhookDelivery::default();
    let ok = lazy
      .deliver(
        &context,
        &delivery,
        Box::pin(async {
          Ok(WebhookResponse {
            ok: true,
            status: 204,
          })
        }),
      )
      .await;
    assert_eq!(
      ok,
      Ok(WebhookDeliveryResult {
        delivered: true,
        queued: false,
        status_code: Some(204)
      })
    );
    let failed = lazy
      .deliver(
        &context,
        &delivery,
        Box::pin(async {
          Ok(WebhookResponse {
            ok: false,
            status: 500,
          })
        }),
      )
      .await;
    assert_eq!(failed.ok().map(|r| r.delivered), Some(false));
    let error = lazy
      .deliver(
        &context,
        &delivery,
        Box::pin(async { Err("send failed".to_string()) }),
      )
      .await;
    assert_eq!(error, Err("send failed".to_string()));
  }

  #[tokio::test]
  async fn unrestricted_policy_admits_and_propagates_terms() {
    let policy = UnrestrictedPolicy;
    let input = AdmitInput {
      kind: "scrape".into(),
      caller: Caller {
        team_id: "t1".into(),
      },
      body: json!({
        "url": "https://example.test",
        "zeroDataRetention": true,
        "ignoreRobotsTxt": true,
        "robotsUserAgent": "bot/1"
      }),
      path: None,
      method: None,
      headers: BTreeMap::new(),
    };
    let admitted = policy.admit(&input).await;
    let Some(ctx) = admitted.ctx.clone() else {
      return;
    };
    assert!(admitted.is_ok());
    assert_eq!(ctx.team_id, "t1");
    assert!(ctx.zero_data_retention);
    assert_eq!(ctx.ignore_robots_txt, Some(true));
    assert_eq!(ctx.robots_user_agent.as_deref(), Some("bot/1"));
    // Search with enterprise zdr/anon sets zeroDataRetention too.
    let search = AdmitInput {
      kind: "search".into(),
      caller: Caller {
        team_id: "t1".into(),
      },
      body: json!({ "query": "x", "enterprise": ["zdr"] }),
      path: None,
      method: None,
      headers: BTreeMap::new(),
    };
    let admitted_search = policy.admit(&search).await;
    assert!(
      admitted_search
        .ctx
        .is_some_and(|ctx| ctx.zero_data_retention)
    );
    // System contexts propagate zdr, usOnly and dataPolicy.
    let mut parent = ctx;
    parent.us_only = Some(true);
    parent.data_policy = Some(crate::request_context::DataPolicy {
      region: Some(crate::request_context::Region::Us),
      allowed_vendors: Some(vec!["v".into()]),
    });
    let system = policy.system("sitemap", Some(&parent));
    assert_eq!(system.team_id, "sitemap");
    assert!(system.zero_data_retention);
    assert_eq!(system.us_only, Some(true));
    assert_eq!(
      system.data_policy.and_then(|policy| policy.allowed_vendors),
      Some(vec!["v".to_string()])
    );
    let result = policy
      .context(&PolicyContextInput {
        route: "/v2/team/queue-status".into(),
        caller: Caller {
          team_id: "t2".into(),
        },
        path: None,
        method: None,
        headers: BTreeMap::new(),
        raw_body: None,
      })
      .await;
    assert!(matches!(result, PolicyContextResult::Ok { ctx, .. } if ctx.team_id == "t2"));
  }
}
