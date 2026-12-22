//! The application state shared by every handler, ported from the implicit
//! express app state of `apps/api/src/index.ts` (config + queue + crawl
//! store), as pinned in the workspace `CONVENTIONS.md`.
//!
//! The queue service and the Redis-backed crawl store are heavy handle types
//! (they own BullMQ queues and a Redis connection manager), so [`AppState`]
//! implements `Debug` by hand, printing the config and summarising the
//! handles, mirroring the way `apps/local/src/serve.rs` keeps its state
//! opaque in logs.

use std::fmt;
use std::sync::Arc;

use firecrawl_queue::{CrawlStore, QueueService};
use firecrawl_types::Config;

use crate::service::{Service, default_service, installed_service};

/// The team id every authenticated request runs under. The original
/// self-hosted default auth module admits every request under this id
/// (`openAuth()` in `apps/api/src/service/defaults.ts`), and `lib/crawl-redis.ts`
/// notes the same `"bypass"` team id for self-hosted deployments.
pub const TEAM_ID: &str = "bypass";

/// Handler state: configuration plus the queue service and crawl store that
/// the v2 controllers drive.
pub struct AppState {
  pub config: Config,
  pub queue: QueueService,
  pub store: CrawlStore,
  /// Present when `RESTRICTED_COUNTRIES` is set.
  pub country_db: Option<crate::country::CountryDb>,
  /// The service installed on the router (`build_router` /
  /// `build_router_with_service`). Controllers read its registries, hooks and
  /// modules; when absent they fall back to the process-wide installed
  /// service, then the default service.
  pub service: Option<Arc<Service>>,
}

impl AppState {
  /// The service backing this application state.
  pub fn service(&self) -> Option<Arc<Service>> {
    self
      .service
      .clone()
      .or_else(installed_service)
      .or_else(|| default_service().ok())
  }
}

impl fmt::Debug for AppState {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("AppState")
      .field("config", &self.config)
      .field("queue", &"<queue service>")
      .field("store", &"<crawl store>")
      .field("service", &self.service.is_some())
      .finish()
  }
}
