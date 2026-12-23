//! The service composition and extension layer, ported from
//! `apps/api/src/service/` (`index.ts`, `service.ts`, `core-parts.ts`,
//! `defaults.ts`, `engines.ts`, `env.ts`, `hooks.ts`, `http.ts`,
//! `llm-providers.ts`, `modules.ts`, `request.ts`, `request-context.ts`,
//! `routes.ts`, `search-providers.ts` and `workers.ts`).
//!
//! A deployment is described by a [`ServiceConfig`]: module slot overrides
//! plus named [`Extension`]s. [`create_service`] validates every contribution
//! and freezes the registries; [`default_service`] builds the self-hosted
//! default (core parts, default modules, no extensions). [`run`] installs a
//! service in the process and starts one process role, and [`service`] /
//! [`installed_service`] look it up. HTTP routes and components are mounted
//! with [`Service::install_http`], [`build_service_app`] or
//! [`serve_service`]; the full Redis-backed application router uses the same
//! installation through `build_router_with_service`.
//!
//! ```
//! use firecrawl_server::service::{
//!   Extension, ServiceConfig, create_service, core_parts,
//! };
//! if let Ok(service) = create_service(
//!   ServiceConfig::new().extension(Extension::new("mine")),
//!   core_parts(),
//! ) {
//!   assert_eq!(service.describe().extensions, vec!["core", "mine"]);
//! }
//! ```

pub mod bridge;
pub mod core_parts;
pub mod defaults;
pub mod engines;
pub mod env;
pub mod hooks;
pub mod http;
pub mod llm_providers;
pub mod modules;
pub mod request;
pub mod request_context;
pub mod routes;
pub mod search_providers;
#[allow(clippy::module_inception)] // Preserve the public service module path.
pub mod service;
pub mod webhooks;
pub mod workers;

pub use bridge::{
  ServiceScrapeHooks, engine_scope_for_service, scoped_scrape, unexpected_scrape_response,
};
pub use core_parts::{core_extension, core_parts, core_workers};
pub use defaults::{
  default_modules, direct_webhooks, logs_messages, memory_uploads, no_blocklist, no_limits,
  open_auth, queue_job_store, redis_idempotency, unmetered_billing, unrestricted_policy,
};
pub use engines::{
  DescribedEngineFeature, Engine, EngineError, EngineFeature, EngineRegistry, EngineRequest,
  EngineSource,
};
pub use env::{
  DefinedEnv, EnvError, EnvKind, EnvRegistry, EnvSchema, EnvVar, assert_env, default_env_registry,
  define_env, define_env_from_map, describe_env,
};
pub use hooks::{
  HookError, HookHandlers, HookKind, HookOptions, HookPoint, HookPointSpec, HookSource, Hooks,
};
pub use http::{
  HttpComponent, HttpHandler, HttpMiddleware, OpenedRequest, build_service_app, finalize_response,
  install_service_http, install_service_http_with_config, open_request, reject_request,
  resolve_request_context, send_refusal, serve_service, serve_service_on,
};
pub use llm_providers::{
  LlmModel, LlmModelOptions, LlmProvider, LlmProviderError, LlmProviderRegistry, LlmProviderSource,
  core_llm_providers, core_llm_providers_with, extraction_provider, get_model,
  get_model_with_config, query_providers,
};
pub use modules::{
  AdmitInput, AuthModule, AuthRequest, AuthResult, Authorization, BillingModule, BillingOperation,
  BlocklistCheckOptions, BlocklistModule, DirectWebhooks, IdempotencyModule, JobKind, JobRecord,
  LimitsModule, LogsMessages, MemoryUploads, MessagesModule, ModuleFuture, Modules, ModulesConfig,
  NoBlocklist, NoLimits, OpenAuth, PolicyAdmission, PolicyContextInput, PolicyContextResult,
  PolicyModule, QueueJobStore, RedisIdempotency, Refusal, UnmeteredBilling, UnrestrictedPolicy,
  UploadDriver, UploadsModule, WebhooksModule,
};
pub use request::{
  RequestContributions, RequestError, RequestKind, RequestRegistry, TranslatedRequest,
  request_kind_for_path, translate_request,
};
pub use request_context::{
  BaseCaller, DataPolicy, Region, RequestContext, RequestContextError, RequestFacts, RequestState,
  ServiceSnapshot, current, is_current, request_context, require_current, scope, spawn,
};
pub use routes::{
  DescribedRoute, RouteAuth, RouteCollision, RouteDefinition, RouteError, RouteMethod,
  RouteRegistry, RouteSource, RouterSlot, Routes, ShadowSet,
};
pub use search_providers::{
  DescribedSearchProvider, SearchDispatchError, SearchDispatchOptions, SearchDispatchOutcome,
  SearchKind, SearchProvider, SearchProviderRegistry, SearchProviderSource, SearchQuery,
};
pub use service::{
  CoreParts, Extension, Logger, RunOptions, Service, ServiceConfig, ServiceDescription,
  ServiceError, ServiceLogMeta, create_service, default_service, install_service,
  installed_service, process_role, replace_service, run, run_and_shutdown, run_installed_role,
  run_process_stop, service, shutdown_service,
};
pub use webhooks::{deliver_webhook_event, spawn_webhook_event};
pub use workers::{
  CancelSignal, RoleRegistry, Worker, WorkerError, WorkerRunEnv, WorkerSource, worker,
};
