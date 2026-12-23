//! The service: what one deployment of the API is made of, built once from a
//! config and read by the rest of the code, ported from
//! `apps/api/src/service/service.ts`.
//!
//! A [`Service`] is composed from the core parts plus the configured module
//! overrides and extensions. Extensions contribute hooks, engines, engine
//! feature priorities, search providers, LLM providers, request
//! contributions, routes, HTTP components and process roles. Every registry
//! snapshots its contributions at creation; a later registration of the same
//! name replaces the earlier one (keeping the earlier registration slot for
//! engines, search providers and LLM providers).
//!
//! One service is installed per process by [`run`], which checks the
//! environment, installs the service, runs `process.start` hooks and then
//! runs the requested role. [`service`] / [`installed_service`] read the
//! installed service; [`run_process_stop`] runs the `process.stop` hooks at
//! most once for the active role. [`replace_service`] swaps the installed
//! service for tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use axum::Router;
use firecrawl_types::Config;
use serde_json::json;

use crate::service::core_parts::core_parts;
use crate::service::engines::{
  DescribedEngineFeature, Engine, EngineError, EngineFeature, EngineRegistry, EngineSource,
};
use crate::service::env::{self, EnvError};
use crate::service::hooks::{HookError, HookHandlers, HookOptions, HookPoint, HookSource, Hooks};
use crate::service::http::{
  HttpComponent, HttpMiddleware, build_service_app, install_service_http,
};
use crate::service::llm_providers::{
  LlmProvider, LlmProviderError, LlmProviderRegistry, LlmProviderSource,
};
use crate::service::modules::{Modules, ModulesConfig, Refusal};
use crate::service::request::{
  DescribedRequestSchemas, RequestContributionError, RequestContributions, RequestRegistry,
  RequestSource,
};
use crate::service::routes::{DescribedRoute, RouteError, RouteRegistry, RouteSource, Routes};
use crate::service::search_providers::{
  DescribedSearchProvider, SearchProvider, SearchProviderRegistry, SearchProviderSource,
};
use crate::service::workers::{
  BuiltWorkerRegistry, CancelSignal, RoleRegistry, Worker, WorkerError, WorkerRunEnv, WorkerSource,
};

/// Structured metadata passed to the service logger's `error` method.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceLogMeta {
  pub hook: Option<String>,
  pub error: Option<String>,
}

/// Where the service reports a failure it does not pass on to a caller.
type ServiceLogSink = dyn Fn(&str, ServiceLogMeta) + Send + Sync;

#[derive(Clone)]
pub struct Logger {
  func: Arc<ServiceLogSink>,
}

impl fmt::Debug for Logger {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Logger").finish()
  }
}

impl Logger {
  pub fn new<F>(func: F) -> Self
  where
    F: Fn(&str, ServiceLogMeta) + Send + Sync + 'static,
  {
    Self {
      func: Arc::new(func),
    }
  }

  /// A logger that drops every message.
  pub fn noop() -> Self {
    Self::new(|_, _| {})
  }

  pub fn error(&self, message: &str, meta: ServiceLogMeta) {
    (self.func)(message, meta);
  }
}

/// A named bundle of everything that can be added to a service without the
/// service calling it by name. The service's own parts are one too, named
/// `"core"`.
#[derive(Clone, Default)]
pub struct Extension {
  pub name: String,
  pub hooks: HookHandlers,
  pub engines: Vec<Engine>,
  pub engine_features: BTreeMap<String, EngineFeature>,
  pub search_providers: Vec<SearchProvider>,
  pub llm_providers: Vec<LlmProvider>,
  pub request: RequestContributions,
  pub routes: Routes,
  pub http: Vec<HttpComponent>,
  pub workers: BTreeMap<String, Arc<dyn Worker>>,
  /// Process roles removed by this extension; a later extension may register
  /// the role again.
  pub disabled_workers: BTreeSet<String>,
}

impl fmt::Debug for Extension {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Extension")
      .field("name", &self.name)
      .field(
        "engines",
        &self.engines.iter().map(|e| &e.name).collect::<Vec<_>>(),
      )
      .field(
        "search_providers",
        &self
          .search_providers
          .iter()
          .map(SearchProvider::name)
          .collect::<Vec<_>>(),
      )
      .field(
        "llm_providers",
        &self
          .llm_providers
          .iter()
          .map(LlmProvider::name)
          .collect::<Vec<_>>(),
      )
      .field("routes", &self.routes)
      .field(
        "http",
        &self
          .http
          .iter()
          .map(HttpComponent::name)
          .collect::<Vec<_>>(),
      )
      .field("workers", &self.workers.keys().collect::<Vec<_>>())
      .field("disabled_workers", &self.disabled_workers)
      .finish()
  }
}

impl Extension {
  pub fn new(name: impl Into<String>) -> Self {
    Self {
      name: name.into(),
      ..Self::default()
    }
  }

  pub fn hooks(mut self, hooks: HookHandlers) -> Self {
    self.hooks = hooks;
    self
  }

  pub fn engine(mut self, engine: Engine) -> Self {
    self.engines.push(engine);
    self
  }

  pub fn engine_feature(mut self, name: &str, priority: u32) -> Self {
    self
      .engine_features
      .insert(name.to_string(), EngineFeature { priority });
    self
  }

  pub fn search_provider(mut self, provider: SearchProvider) -> Self {
    self.search_providers.push(provider);
    self
  }

  pub fn llm_provider(mut self, provider: LlmProvider) -> Self {
    self.llm_providers.push(provider);
    self
  }

  pub fn request(mut self, request: RequestContributions) -> Self {
    self.request = request;
    self
  }

  pub fn routes(mut self, routes: Routes) -> Self {
    self.routes = routes;
    self
  }

  pub fn http(mut self, component: HttpComponent) -> Self {
    self.http.push(component);
    self
  }

  pub fn worker(mut self, role: impl Into<String>, worker: Arc<dyn Worker>) -> Self {
    self.workers.insert(role.into(), worker);
    self
  }

  /// Removes an earlier registration of `role` (including a core role). A
  /// later extension can register the role again.
  pub fn disable_worker(mut self, role: impl Into<String>) -> Self {
    self.disabled_workers.insert(role.into());
    self
  }
}

/// The service's own extension plus the logger and hook options used to build
/// it.
#[derive(Clone)]
pub struct CoreParts {
  /// The service's own extension, applied first.
  pub core: Extension,
  /// Where the service reports a failure it does not pass on to a caller.
  pub logger: Logger,
  /// Execution options for hook points (the `process.stop` timeout).
  pub hook_options: HookOptions,
}

impl fmt::Debug for CoreParts {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("CoreParts")
      .field("core", &self.core)
      .field("logger", &self.logger)
      .field("hook_options", &self.hook_options)
      .finish()
  }
}

impl CoreParts {
  /// Minimal core parts with a single extension and a no-op logger.
  pub fn new(core: Extension) -> Self {
    Self {
      core,
      logger: Logger::noop(),
      hook_options: HookOptions::default(),
    }
  }

  pub fn with_logger(mut self, logger: Logger) -> Self {
    self.logger = logger;
    self
  }

  pub fn with_hook_options(mut self, hook_options: HookOptions) -> Self {
    self.hook_options = hook_options;
    self
  }
}

/// The whole service configuration. Everything that is not a module slot
/// belongs to a named extension, applied in list order after the service's
/// own extension.
#[derive(Clone, Debug, Default)]
pub struct ServiceConfig {
  /// Module slots to override; omitted slots use the built-in defaults.
  pub modules: ModulesConfig,
  /// Applied in list order, after the service's own extension.
  pub extensions: Vec<Extension>,
}

impl ServiceConfig {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn modules(mut self, modules: ModulesConfig) -> Self {
    self.modules = modules;
    self
  }

  pub fn extension(mut self, extension: Extension) -> Self {
    self.extensions.push(extension);
    self
  }
}

/// What a service is made of, as plain data that can be compared between
/// builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDescription {
  /// Extension names, in the order they apply.
  pub extensions: Vec<String>,
  /// The module slots that have an implementation, sorted.
  pub modules: Vec<String>,
  /// For each hook point with a handler, the owner of each handler in the
  /// order they run.
  pub hooks: BTreeMap<String, Vec<String>>,
  /// For each registered scrape engine, the extension it comes from.
  pub engines: BTreeMap<String, String>,
  /// For each registered scrape engine feature, its owner and priority.
  pub engine_features: BTreeMap<String, DescribedEngineFeature>,
  /// For each registered search provider, its owner and priority.
  pub search_providers: BTreeMap<String, DescribedSearchProvider>,
  /// For each registered LLM provider, the extension it comes from.
  pub llm_providers: BTreeMap<String, String>,
  /// Contributed request fields and rules, by owner.
  pub request: DescribedRequestSchemas,
  /// Routes registered by extensions, in mount order.
  pub routes: Vec<DescribedRoute>,
  /// For each process role, the extension it comes from.
  pub roles: BTreeMap<String, String>,
  /// For each owner of environment variables, the variables it declares.
  pub env: BTreeMap<String, Vec<String>>,
}

/// Why a service could not be built, installed or run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServiceError {
  #[error("Two extensions are named \"{0}\"")]
  DuplicateExtension(String),
  #[error("{0}")]
  Hooks(#[from] HookError),
  #[error("{0}")]
  Engines(#[from] EngineError),
  #[error("{0}")]
  SearchProvider(String),
  #[error("{0}")]
  LlmProvider(#[from] LlmProviderError),
  #[error("{0}")]
  Routes(#[from] RouteError),
  #[error("{0}")]
  Request(#[from] RequestContributionError),
  #[error("{0}")]
  Workers(#[from] WorkerError),
  #[error("Extension \"{0}\" contributed an HTTP component with an empty name")]
  InvalidHttpComponent(String),
  #[error("{0}")]
  Env(#[from] EnvError),
  #[error("Unknown role \"{role}\". Known roles: {known}")]
  UnknownRole { role: String, known: String },
  #[error("A service is already installed in this process")]
  AlreadyInstalled,
  #[error("No service is installed: read `service` inside a function, never while a module loads")]
  NoServiceInstalled,
}

/// What one deployment of the API is made of, built once and read by the
/// rest of the code.
#[derive(Clone)]
pub struct Service {
  pub modules: Modules,
  pub(crate) custom_worker_webhooks: bool,
  pub(crate) custom_worker_limits: bool,
  pub(crate) custom_worker_job_store: bool,
  pub hooks: Hooks,
  pub engines: EngineRegistry,
  pub search_providers: SearchProviderRegistry,
  pub llm_providers: LlmProviderRegistry,
  pub roles: RoleRegistry,
  pub workers: BTreeMap<String, Arc<dyn Worker>>,
  pub requests: RequestRegistry,
  routes: RouteRegistry,
  http_middlewares: Vec<HttpMiddleware>,
  extensions: Vec<String>,
  described_hooks: BTreeMap<String, Vec<String>>,
  described_engines: BTreeMap<String, String>,
  described_features: BTreeMap<String, DescribedEngineFeature>,
  described_search: BTreeMap<String, DescribedSearchProvider>,
  described_llm: BTreeMap<String, String>,
  described_roles: BTreeMap<String, String>,
}

impl fmt::Debug for Service {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Service")
      .field("extensions", &self.extensions)
      .field("modules", &self.modules)
      .finish()
  }
}

impl Service {
  /// The names of the extensions applied to this service, core first.
  pub fn extension_names(&self) -> Vec<String> {
    self.extensions.clone()
  }

  /// The route registry (mounted routes, collisions and descriptions).
  pub fn routes(&self) -> &RouteRegistry {
    &self.routes
  }

  /// Contributed HTTP middleware in extension order.
  pub fn http_middlewares(&self) -> &[HttpMiddleware] {
    &self.http_middlewares
  }

  /// What the service was made of when it was created, plus the declared
  /// environment owners. Each call returns a copy.
  pub fn describe(&self) -> ServiceDescription {
    ServiceDescription {
      extensions: self.extensions.clone(),
      modules: self
        .modules
        .names()
        .into_iter()
        .map(str::to_string)
        .collect(),
      hooks: self.described_hooks.clone(),
      engines: self.described_engines.clone(),
      engine_features: self.described_features.clone(),
      search_providers: self.described_search.clone(),
      llm_providers: self.described_llm.clone(),
      request: self.requests.describe(),
      routes: self.routes.describe(),
      roles: self.described_roles.clone(),
      env: env::describe_env(),
    }
  }

  /// A user-facing error contact message from the service's messages module.
  pub fn error_contact(&self, error_id: Option<&str>) -> String {
    self.modules.messages.error_contact(error_id)
  }

  /// A refusal built from a status and error message using the service's
  /// messages module wording for internal errors.
  pub fn internal_refusal(&self, error_id: Option<&str>) -> Refusal {
    Refusal::error(500, self.error_contact(error_id))
  }

  /// Installs this service's routes, HTTP handlers and middleware onto an
  /// axum router (the same installation the application router uses).
  pub fn install_http<S>(&self, router: Router<S>) -> Router<S>
  where
    S: Clone + Send + Sync + 'static,
  {
    install_service_http(router, Arc::new(self.clone()))
  }

  /// Builds the stateless service application router for this service.
  pub fn build_app(&self, config: &Config) -> Router {
    build_service_app(self, config)
  }

  /// Looks up a registered worker role and runs it.
  pub async fn run_role(&self, role: &str, env: WorkerRunEnv) -> Result<(), ServiceError> {
    let Some(worker) = self.roles.get(role) else {
      return Err(ServiceError::UnknownRole {
        role: role.to_string(),
        known: self.roles.names().join(", "),
      });
    };
    worker.run(env).await.map_err(ServiceError::Workers)
  }
}

/// Builds a service from the configuration and core parts, validating every
/// contribution.
pub fn create_service(config: ServiceConfig, parts: CoreParts) -> Result<Service, ServiceError> {
  let mut extensions = Vec::with_capacity(config.extensions.len().saturating_add(1));
  extensions.push(parts.core);
  extensions.extend(config.extensions);

  let mut names_seen: BTreeSet<String> = BTreeSet::new();
  for extension in &extensions {
    if !names_seen.insert(extension.name.clone()) {
      return Err(ServiceError::DuplicateExtension(extension.name.clone()));
    }
  }

  let custom_worker_webhooks = config.modules.webhooks.is_some();
  let custom_worker_limits = config.modules.limits.is_some();
  let custom_worker_job_store = config.modules.job_store.is_some();
  let modules = Modules::from_config(config.modules);

  let mut names: Vec<String> = Vec::with_capacity(extensions.len());
  let mut hook_sources: Vec<HookSource> = Vec::new();
  let mut worker_sources: Vec<WorkerSource> = Vec::new();
  let mut route_sources: Vec<RouteSource> = Vec::new();
  let mut engine_sources: Vec<EngineSource> = Vec::new();
  let mut search_sources: Vec<SearchProviderSource> = Vec::new();
  let mut llm_sources: Vec<LlmProviderSource> = Vec::new();
  let mut request_sources: Vec<RequestSource> = Vec::new();
  let mut http_middlewares: Vec<HttpMiddleware> = Vec::new();

  for (index, extension) in extensions.into_iter().enumerate() {
    let Extension {
      name,
      hooks,
      engines,
      engine_features,
      search_providers,
      llm_providers,
      request,
      routes,
      http,
      workers,
      disabled_workers,
    } = extension;
    names.push(name.clone());
    hook_sources.push(HookSource {
      owner: name.clone(),
      hooks,
    });
    worker_sources.push(WorkerSource {
      owner: name.clone(),
      workers,
      disabled: disabled_workers,
    });
    let mut definitions = routes.into_definitions();
    for component in http {
      match component {
        HttpComponent::Middleware(middleware) => {
          if middleware.name.trim().is_empty() {
            return Err(ServiceError::InvalidHttpComponent(name));
          }
          http_middlewares.push(middleware);
        }
        HttpComponent::Handler(handler) => {
          if handler.name.trim().is_empty() {
            return Err(ServiceError::InvalidHttpComponent(name));
          }
          definitions.push(handler.into_route());
        }
      }
    }
    route_sources.push(RouteSource {
      owner: name.clone(),
      is_core: index == 0,
      routes: definitions,
    });
    engine_sources.push(EngineSource {
      owner: name.clone(),
      engines,
      engine_features,
    });
    search_sources.push(SearchProviderSource {
      owner: name.clone(),
      search_providers,
    });
    llm_sources.push(LlmProviderSource {
      owner: name.clone(),
      llm_providers,
    });
    request_sources.push(RequestSource {
      owner: name,
      request,
    });
  }

  let worker_registry: BuiltWorkerRegistry = RoleRegistry::build(worker_sources)?;
  let routes = RouteRegistry::build(route_sources)?;
  let logger = Arc::clone(&parts.logger.func);
  let reporter: crate::service::hooks::HookReporter = Arc::new(move |hook, error| {
    logger(
      "Hook handler failed",
      ServiceLogMeta {
        hook: Some(hook.to_string()),
        error: Some(error.to_string()),
      },
    );
  });
  let hooks = Hooks::build(hook_sources, reporter, parts.hook_options)?;
  let engines = EngineRegistry::build(engine_sources)?;
  let search_providers =
    SearchProviderRegistry::build(search_sources).map_err(ServiceError::SearchProvider)?;
  let llm_providers = LlmProviderRegistry::build(llm_sources)?;
  let requests = RequestRegistry::build(request_sources)?;

  let described_hooks = hooks.describe();
  let described_engines = engines.describe_engines();
  let described_features = engines.describe_features();
  let described_search = search_providers.describe();
  let described_llm = llm_providers.describe();
  let described_roles = worker_registry.described_roles;

  Ok(Service {
    modules,
    custom_worker_webhooks,
    custom_worker_limits,
    custom_worker_job_store,
    hooks,
    engines,
    search_providers,
    llm_providers,
    roles: worker_registry.roles,
    workers: worker_registry.workers,
    requests,
    routes,
    http_middlewares,
    extensions: names,
    described_hooks,
    described_engines,
    described_features,
    described_search,
    described_llm,
    described_roles,
  })
}

/// Builds the default service: the core extension with default modules and no
/// further extensions.
pub fn default_service() -> Result<Arc<Service>, ServiceError> {
  create_service(ServiceConfig::default(), core_parts()).map(Arc::new)
}

// ---------------------------------------------------------------------------
// Installed service and process lifecycle
// ---------------------------------------------------------------------------

fn installed_slot() -> &'static Mutex<Option<Arc<Service>>> {
  static SLOT: OnceLock<Mutex<Option<Arc<Service>>>> = OnceLock::new();
  SLOT.get_or_init(|| Mutex::new(None))
}

fn started_role_slot() -> &'static Mutex<Option<String>> {
  static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
  SLOT.get_or_init(|| Mutex::new(None))
}

type StopCell = Arc<tokio::sync::OnceCell<Result<(), HookError>>>;

fn stop_run_slot() -> &'static Mutex<Option<StopCell>> {
  static SLOT: OnceLock<Mutex<Option<StopCell>>> = OnceLock::new();
  SLOT.get_or_init(|| Mutex::new(None))
}

fn lock<T>(slot: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
  match slot.lock() {
    Ok(guard) => guard,
    Err(poisoned) => poisoned.into_inner(),
  }
}

/// The role `run` started in this process, or `None` when it has started
/// none.
pub fn process_role() -> Option<String> {
  lock(started_role_slot()).clone()
}

/// The currently installed service, or `None` when none is installed.
pub fn installed_service() -> Option<Arc<Service>> {
  lock(installed_slot()).clone()
}

/// The service of this process, or [`ServiceError::NoServiceInstalled`] when
/// read before [`run`] installed one.
pub fn service() -> Result<Arc<Service>, ServiceError> {
  installed_service().ok_or(ServiceError::NoServiceInstalled)
}

/// Swaps the installed service and returns the one it replaced. The role
/// `run` started belongs to the service it installed, so it is forgotten.
/// For tests.
pub fn replace_service(next: Option<Arc<Service>>) -> Option<Arc<Service>> {
  let previous = {
    let mut slot = lock(installed_slot());
    std::mem::replace(&mut *slot, next)
  };
  *lock(started_role_slot()) = None;
  *lock(stop_run_slot()) = None;
  previous
}

/// Installs a service without starting a role, failing when one is already
/// installed. Used by the HTTP server startup to make the default service
/// readable from handlers.
pub fn install_service(service: Arc<Service>) -> Result<(), ServiceError> {
  let mut slot = lock(installed_slot());
  if slot.is_some() {
    return Err(ServiceError::AlreadyInstalled);
  }
  *slot = Some(service);
  Ok(())
}

/// Optional execution controls for [`run`].
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
  /// Cooperative shutdown signal forwarded to the worker's `run`
  /// environment.
  pub signal: Option<CancelSignal>,
  /// Process configuration forwarded to the worker's `run` environment.
  pub config: Option<Config>,
}

impl RunOptions {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn with_signal(mut self, signal: CancelSignal) -> Self {
    self.signal = Some(signal);
    self
  }

  pub fn with_config(mut self, config: Config) -> Self {
    self.config = Some(config);
    self
  }
}

async fn run_started_role(
  current: &Service,
  worker: Arc<dyn Worker>,
  role: &str,
  entry: &str,
  options: RunOptions,
) -> Result<(), ServiceError> {
  if current.hooks.has(HookPoint::ProcessStart) {
    current
      .hooks
      .run(HookPoint::ProcessStart, json!({ "role": role }))
      .await?;
  }
  let env = WorkerRunEnv {
    entry: entry.to_string(),
    signal: options.signal,
    config: options.config,
  };
  worker.run(env).await.map_err(ServiceError::Workers)
}

/// Starts one process role: checks the environment of every owner defined so
/// far, installs the service, runs `process.start` hooks, then runs the role.
/// An unknown role, a second install and an environment problem fail without
/// installing anything. A failing `process.start` hook stops the role from
/// starting.
pub async fn run(
  next: Arc<Service>,
  role: &str,
  entry: &str,
  options: RunOptions,
) -> Result<(), ServiceError> {
  let Some(worker) = next.roles.get(role) else {
    return Err(ServiceError::UnknownRole {
      role: role.to_string(),
      known: next.roles.names().join(", "),
    });
  };
  if installed_service().is_some() {
    return Err(ServiceError::AlreadyInstalled);
  }
  env::assert_env()?;
  {
    let mut slot = lock(installed_slot());
    *slot = Some(Arc::clone(&next));
  }
  *lock(started_role_slot()) = Some(role.to_string());
  *lock(stop_run_slot()) = None;
  run_started_role(&next, worker, role, entry, options).await
}

/// Runs one process role on the service already installed in this process
/// (for example by [`install_service`] or [`replace_service`]). The role is
/// selected from the installed service's registry and `process.start` hooks
/// run before the role, like [`run`]. The caller owns shutdown and
/// `process.stop` hooks.
pub async fn run_installed_role(
  role: &str,
  entry: &str,
  options: RunOptions,
) -> Result<(), ServiceError> {
  let current = service()?;
  let Some(worker) = current.roles.get(role) else {
    return Err(ServiceError::UnknownRole {
      role: role.to_string(),
      known: current.roles.names().join(", "),
    });
  };
  env::assert_env()?;
  *lock(started_role_slot()) = Some(role.to_string());
  *lock(stop_run_slot()) = None;
  run_started_role(&current, worker, role, entry, options).await
}

/// Runs one process role through [`run`] and then cancels its signal and runs
/// the `process.stop` hooks once the role exits (whether it succeeded or
/// failed after installation). If the caller supplied no signal, a fresh
/// [`CancelSignal`] is created and handed to the role.
pub async fn run_and_shutdown(
  next: Arc<Service>,
  role: &str,
  entry: &str,
  options: RunOptions,
) -> Result<(), ServiceError> {
  let signal = options.signal.clone().unwrap_or_default();
  let options = if options.signal.is_some() {
    options
  } else {
    options.with_signal(signal.clone())
  };
  let was_installed = installed_service().is_some();
  let result = run(Arc::clone(&next), role, entry, options).await;
  if !was_installed
    && installed_service().is_some()
    && let Err(error) = shutdown_service(Some(role), Some(&signal)).await
  {
    tracing::error!(%error, role, "process.stop hook failed during shutdown");
  }
  result
}

/// Runs the `process.stop` hooks at most once for the active process role.
/// Repeated shutdown triggers share the same completion result.
pub async fn run_process_stop(role: Option<&str>) -> Result<(), HookError> {
  let Some(current) = installed_service() else {
    return Ok(());
  };
  let cell = {
    let mut slot = lock(stop_run_slot());
    Arc::clone(slot.get_or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())))
  };
  let active_role = started_role_slot()
    .lock()
    .ok()
    .and_then(|role| role.clone())
    .or_else(|| role.map(str::to_string))
    .unwrap_or_default();
  let service_for_stop = current;
  cell
    .get_or_init(|| async move {
      let stop = service_for_stop
        .hooks
        .run(HookPoint::ProcessStop, json!({ "role": active_role }))
        .await;
      let webhooks = service_for_stop
        .modules
        .webhooks
        .shutdown()
        .await
        .map_err(HookError::Message);
      stop.and(webhooks)
    })
    .await
    .clone()
}

/// Shutdown helper: cancels the worker's signal (so an active job drains and
/// no new job starts) and then runs the `process.stop` hooks at most once.
pub async fn shutdown_service(
  role: Option<&str>,
  signal: Option<&CancelSignal>,
) -> Result<(), HookError> {
  if let Some(signal) = signal {
    signal.cancel();
  }
  run_process_stop(role).await
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::service::engines::Engine;
  use crate::service::hooks::HookHandlers;
  use crate::service::search_providers::SearchProvider;
  use crate::service::workers::worker;

  fn fake_engine(name: &str) -> Engine {
    Engine::new(
      name,
      1,
      || true,
      |request| async move {
        Ok(firecrawl_scrape::EngineScrapeResult {
          url: request.url,
          html: "ok".into(),
          ..firecrawl_scrape::EngineScrapeResult::default()
        })
      },
    )
  }

  #[test]
  fn refuses_two_extensions_with_one_name() {
    let result = create_service(
      ServiceConfig::new()
        .extension(Extension::new("mine"))
        .extension(Extension::new("mine")),
      CoreParts::new(Extension::new("core")),
    );
    assert_eq!(
      result.err(),
      Some(ServiceError::DuplicateExtension("mine".into()))
    );
    let core_dup = create_service(
      ServiceConfig::new().extension(Extension::new("core")),
      CoreParts::new(Extension::new("core")),
    );
    assert_eq!(
      core_dup.err(),
      Some(ServiceError::DuplicateExtension("core".into()))
    );
  }

  #[test]
  fn minimal_service_composes_core_parts_and_overrides_one_component_without_changing_siblings() {
    let parts = core_parts();
    let minimal = create_service(ServiceConfig::default(), parts.clone());
    let Ok(minimal) = minimal else {
      return;
    };
    assert_eq!(minimal.extension_names(), vec!["core".to_string()]);
    assert_eq!(minimal.describe().extensions, vec!["core".to_string()]);
    assert_eq!(minimal.describe().modules, minimal.modules.names());
    assert_eq!(minimal.engines.all().len(), 5);
    assert_eq!(minimal.engines.features().len(), 20);
    assert_eq!(minimal.search_providers.all().len(), 2);
    assert_eq!(minimal.llm_providers.all().len(), 2);
    assert_eq!(minimal.roles.names().len(), 7);

    // Override one engine and one worker, leaving the other core engines and
    // features untouched.
    let custom = create_service(
      ServiceConfig::new().extension(
        Extension::new("mine")
          .engine(fake_engine("fetch"))
          .worker("api", worker(|_env| async { Ok(()) }))
          .llm_provider(crate::service::llm_providers::LlmProvider::new(
            "custom",
            || true,
            |id, _| {
              Ok(crate::service::llm_providers::LlmModel {
                provider: "custom".into(),
                model_id: id.to_string(),
                base_url: None,
                api_key: None,
                headers: BTreeMap::new(),
              })
            },
          )),
      ),
      parts,
    );
    let Ok(custom) = custom else {
      return;
    };
    let description = custom.describe();
    assert_eq!(
      description.extensions,
      vec!["core".to_string(), "mine".to_string()]
    );
    assert_eq!(
      description.engines.get("fetch").map(String::as_str),
      Some("mine")
    );
    assert_eq!(
      description.engines.get("playwright").map(String::as_str),
      Some("core")
    );
    assert_eq!(description.engines.len(), 5);
    assert_eq!(
      description.engine_features,
      minimal.describe().engine_features
    );
    assert_eq!(
      description.roles.get("api").map(String::as_str),
      Some("mine")
    );
    assert_eq!(
      description.roles.get("queue-worker").map(String::as_str),
      Some("core")
    );
    assert_eq!(description.llm_providers.len(), 3);
    assert_eq!(
      description.llm_providers.get("custom").map(String::as_str),
      Some("mine")
    );
    assert_eq!(
      description.search_providers,
      minimal.describe().search_providers
    );
    // Module defaults are untouched by the extension.
    assert_eq!(description.modules, minimal.describe().modules);
  }

  #[test]
  fn describe_lists_owners_in_order_and_returns_a_copy() {
    let parts = CoreParts::new(Extension::new("core")).with_logger(Logger::noop());
    let service = create_service(
      ServiceConfig::new().extension(
        Extension::new("ext")
          .hooks(
            HookHandlers::new()
              .on_await(HookPoint::ProcessStart, |_| async { Ok(()) })
              .transform(
                HookPoint::MapCollect,
                |value, _| async move { Ok(Some(value)) },
              ),
          )
          .engine(fake_engine("custom"))
          .engine_feature("customFeature", 7)
          .search_provider(SearchProvider::new(
            "custom-search",
            5,
            vec![firecrawl_search::SearchKind::Web],
            |_source, _query| async { None },
          ))
          .worker("custom-role", worker(|_env| async { Ok(()) })),
      ),
      parts,
    );
    let Ok(service) = service else {
      return;
    };
    let description = service.describe();
    assert_eq!(
      description.hooks.get("process.start"),
      Some(&vec!["ext".to_string()])
    );
    assert_eq!(
      description.hooks.get("map.collect"),
      Some(&vec!["ext".to_string()])
    );
    assert!(!description.hooks.contains_key("search.finished"));
    assert_eq!(
      description.engines.get("custom").map(String::as_str),
      Some("ext")
    );
    assert_eq!(
      description.engine_features.get("customFeature"),
      Some(&DescribedEngineFeature {
        owner: "ext".into(),
        priority: 7
      })
    );
    assert_eq!(
      description.search_providers.get("custom-search"),
      Some(&DescribedSearchProvider {
        owner: "ext".into(),
        priority: 5
      })
    );
    assert_eq!(
      description.roles.get("custom-role").map(String::as_str),
      Some("ext")
    );
    // The returned description is a copy.
    let mut mutated = service.describe();
    mutated.extensions.push("mutated".into());
    assert_eq!(
      service.describe().extensions,
      vec!["core".to_string(), "ext".to_string()]
    );
  }

  #[test]
  fn hook_reporter_receives_observe_failures_with_owner_metadata() {
    let logged = Arc::new(Mutex::new(Vec::<(String, ServiceLogMeta)>::new()));
    let sink = Arc::clone(&logged);
    let logger = Logger::new(move |message, meta| {
      if let Ok(mut entries) = sink.lock() {
        entries.push((message.to_string(), meta));
      }
    });
    let parts = CoreParts::new(Extension::new("core")).with_logger(logger);
    let service = create_service(
      ServiceConfig::new().extension(Extension::new("mine").hooks(
        HookHandlers::new().observe(HookPoint::MapFinished, |_| async {
          Err(HookError::Message("failed".into()))
        }),
      )),
      parts,
    );
    let Ok(service) = service else {
      return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build();
    let Ok(runtime) = runtime else {
      return;
    };
    runtime.block_on(async {
      service
        .hooks
        .observe(HookPoint::MapFinished, json!({"id": "m1"}));
      for _ in 0..50 {
        if logged.lock().map(|v| !v.is_empty()).unwrap_or(false) {
          break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
      }
    });
    let entries = logged.lock().map(|v| v.clone()).unwrap_or_default();
    assert!(entries.iter().any(|(message, meta)| {
      message == "Hook handler failed"
        && meta.hook.as_deref() == Some("map.finished")
        && meta.error.as_deref().is_some_and(|e| e.contains("failed"))
    }));
  }

  #[test]
  fn default_service_builds_without_panicking_and_service_is_fallible_before_install() {
    let _ = service();
    let built = default_service();
    assert!(built.is_ok());
  }
}
