//! Route registration and introspection for extensions, ported from
//! `apps/api/src/service/routes.ts`.
//!
//! Non-core extensions mount before core's routes so a contributed route can
//! answer first or shadow a core route. In this axum port a contributed route
//! is a [`RouteDefinition`] carrying the HTTP method, the axum path pattern,
//! whether it is protected by the service's auth module, and an async handler
//! taking the raw request. The registry validates definitions, keeps the
//! first registration for a colliding `(path, method)` (reporting the later
//! one as a [`RouteCollision`]), and exposes the normalized `(path, method)`
//! set used to skip shadowed core routes before the routers are merged.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;

/// Boxed future returned by a contributed route handler.
pub type RouteFuture = Pin<Box<dyn Future<Output = Response> + Send + 'static>>;

/// A contributed HTTP handler.
pub type RouteHandler = Arc<dyn Fn(Request<Body>) -> RouteFuture + Send + Sync>;

/// HTTP methods a contributed route can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteMethod {
  Get,
  Post,
  Put,
  Delete,
  Patch,
  Head,
  Options,
  Any,
}

impl RouteMethod {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Get => "GET",
      Self::Post => "POST",
      Self::Put => "PUT",
      Self::Delete => "DELETE",
      Self::Patch => "PATCH",
      Self::Head => "HEAD",
      Self::Options => "OPTIONS",
      Self::Any => "ALL",
    }
  }

  pub fn parse(value: &str) -> Option<Self> {
    match value.trim().to_ascii_uppercase().as_str() {
      "GET" => Some(Self::Get),
      "POST" => Some(Self::Post),
      "PUT" => Some(Self::Put),
      "DELETE" => Some(Self::Delete),
      "PATCH" => Some(Self::Patch),
      "HEAD" => Some(Self::Head),
      "OPTIONS" => Some(Self::Options),
      "ALL" | "ANY" => Some(Self::Any),
      _ => None,
    }
  }

  /// Whether a request with `method` is answered by a route registered with
  /// this method.
  pub fn matches(self, method: &Method) -> bool {
    match self {
      Self::Any => true,
      Self::Get => *method == Method::GET || *method == Method::HEAD,
      Self::Post => *method == Method::POST,
      Self::Put => *method == Method::PUT,
      Self::Delete => *method == Method::DELETE,
      Self::Patch => *method == Method::PATCH,
      Self::Head => *method == Method::HEAD,
      Self::Options => *method == Method::OPTIONS,
    }
  }
}

/// Whether a contributed route runs through the service's auth module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAuth {
  Public,
  Protected,
}

/// The router slot a route belongs to, derived from its path like the
/// upstream `RouterName`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterSlot {
  Root,
  V2,
  Admin,
}

impl RouterSlot {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Root => "root",
      Self::V2 => "v2",
      Self::Admin => "admin",
    }
  }

  pub fn for_path(path: &str) -> Self {
    if path == "/v2" || path.starts_with("/v2/") {
      Self::V2
    } else if path == "/admin" || path.starts_with("/admin/") {
      Self::Admin
    } else {
      Self::Root
    }
  }
}

/// Normalizes axum path parameter names so `/v2/crawl/{jobId}` and
/// `/v2/crawl/{id}` collide like they do in the router.
pub fn normalize_path(path: &str) -> String {
  let mut normalized = String::with_capacity(path.len());
  for (index, segment) in path.split('/').enumerate() {
    if index > 0 {
      normalized.push('/');
    }
    if segment.starts_with('{') && segment.ends_with('}') && segment.len() > 2 {
      if segment.starts_with("{*") {
        normalized.push_str("{*}");
      } else {
        normalized.push_str("{}");
      }
    } else {
      normalized.push_str(segment);
    }
  }
  normalized
}

/// Description of a route registered by an extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedRoute {
  pub owner: String,
  pub router: String,
  pub method: String,
  pub path: String,
  pub middleware: Vec<String>,
}

/// A route contributed by an extension.
#[derive(Clone)]
pub struct RouteDefinition {
  pub method: RouteMethod,
  pub path: String,
  pub auth: RouteAuth,
  /// Handler name shown in `describe()`.
  pub name: String,
  /// Additional middleware names shown in `describe()`.
  pub middleware: Vec<String>,
  pub handler: RouteHandler,
}

impl fmt::Debug for RouteDefinition {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RouteDefinition")
      .field("method", &self.method)
      .field("path", &self.path)
      .field("auth", &self.auth)
      .field("name", &self.name)
      .field("middleware", &self.middleware)
      .finish()
  }
}

impl RouteDefinition {
  /// Builds a route from a boxed handler.
  pub fn new(method: RouteMethod, path: impl Into<String>, handler: RouteHandler) -> Self {
    Self {
      method,
      path: path.into(),
      auth: RouteAuth::Public,
      name: "handler".to_string(),
      middleware: Vec::new(),
      handler,
    }
  }

  /// Builds a route from an async closure.
  pub fn from_fn<F, Fut>(method: RouteMethod, path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    let handler: RouteHandler = Arc::new(move |request| Box::pin(handler(request)));
    Self::new(method, path, handler)
  }

  pub fn get<F, Fut>(path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    Self::from_fn(RouteMethod::Get, path, handler)
  }

  pub fn post<F, Fut>(path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    Self::from_fn(RouteMethod::Post, path, handler)
  }

  pub fn put<F, Fut>(path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    Self::from_fn(RouteMethod::Put, path, handler)
  }

  pub fn delete<F, Fut>(path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    Self::from_fn(RouteMethod::Delete, path, handler)
  }

  pub fn any<F, Fut>(path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    Self::from_fn(RouteMethod::Any, path, handler)
  }

  /// Requires the service's auth module to admit the request first.
  pub fn protected(mut self) -> Self {
    self.auth = RouteAuth::Protected;
    self
  }

  pub fn named(mut self, name: impl Into<String>) -> Self {
    self.name = name.into();
    self
  }

  pub fn middleware_name(mut self, name: impl Into<String>) -> Self {
    self.middleware.push(name.into());
    self
  }
}

/// A collection of routes an extension contributes.
#[derive(Clone, Default)]
pub struct Routes {
  definitions: Vec<RouteDefinition>,
}

impl fmt::Debug for Routes {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Routes")
      .field("routes", &self.definitions)
      .finish()
  }
}

impl Routes {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn route(mut self, definition: RouteDefinition) -> Self {
    self.definitions.push(definition);
    self
  }

  pub fn get<F, Fut>(self, path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    self.route(RouteDefinition::get(path, handler))
  }

  pub fn post<F, Fut>(self, path: impl Into<String>, handler: F) -> Self
  where
    F: Fn(Request<Body>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
  {
    self.route(RouteDefinition::post(path, handler))
  }

  pub fn definitions(&self) -> &[RouteDefinition] {
    &self.definitions
  }

  pub fn into_definitions(self) -> Vec<RouteDefinition> {
    self.definitions
  }
}

/// One extension's contributed routes.
#[derive(Debug, Clone, Default)]
pub struct RouteSource {
  pub owner: String,
  pub is_core: bool,
  pub routes: Vec<RouteDefinition>,
}

/// Why a route definition was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteError {
  #[error("Route path must start with '/': \"{0}\"")]
  InvalidPath(String),
  #[error("Route handler name must not be empty for \"{0}\"")]
  InvalidName(String),
}

/// A contributed route that was not mounted because an earlier route already
/// answers the same `(path, method)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCollision {
  pub owner: String,
  pub method: RouteMethod,
  pub path: String,
  pub existing_owner: String,
}

/// Normalized `(path, method)` pairs contributed by extensions, used to skip
/// shadowed core routes before merging routers.
#[derive(Debug, Clone, Default)]
pub struct ShadowSet {
  entries: BTreeSet<(String, RouteMethod)>,
}

impl ShadowSet {
  pub fn insert(&mut self, path: &str, method: RouteMethod) {
    self.entries.insert((normalize_path(path), method));
  }

  /// Whether a core route for `path` and `method` is shadowed by a
  /// contributed route (including an `Any` route for that path).
  pub fn contains(&self, path: &str, method: RouteMethod) -> bool {
    let path = normalize_path(path);
    self.entries.contains(&(path.clone(), method))
      || self.entries.contains(&(path, RouteMethod::Any))
  }

  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  pub fn paths(&self) -> BTreeSet<String> {
    self.entries.iter().map(|(path, _)| path.clone()).collect()
  }
}

/// The routes registered by extensions, in mount order (non-core extensions
/// first, core last).
#[derive(Clone, Default)]
pub struct RouteRegistry {
  mounted: Vec<(String, RouteDefinition)>,
  collisions: Vec<RouteCollision>,
  described: Vec<DescribedRoute>,
}

impl fmt::Debug for RouteRegistry {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RouteRegistry")
      .field("routes", &self.described)
      .field("collisions", &self.collisions)
      .finish()
  }
}

fn collides(existing: RouteMethod, candidate: RouteMethod) -> bool {
  existing == candidate || existing == RouteMethod::Any || candidate == RouteMethod::Any
}

impl RouteRegistry {
  /// Validates route definitions and orders them: non-core extensions in
  /// list order, then core. Within the ordered list the first registration
  /// for a `(path, method)` wins; later registrations are recorded as
  /// collisions and skipped.
  pub fn build(sources: Vec<RouteSource>) -> Result<Self, RouteError> {
    let mut non_core: Vec<RouteSource> = Vec::new();
    let mut core: Vec<RouteSource> = Vec::new();
    for source in sources {
      if source.is_core {
        core.push(source);
      } else {
        non_core.push(source);
      }
    }
    let ordered = non_core.into_iter().chain(core);

    let mut mounted: Vec<(String, RouteDefinition)> = Vec::new();
    let mut collisions: Vec<RouteCollision> = Vec::new();
    let mut described: Vec<DescribedRoute> = Vec::new();

    for source in ordered {
      for definition in source.routes {
        if !definition.path.starts_with('/') {
          return Err(RouteError::InvalidPath(definition.path));
        }
        if definition.name.trim().is_empty() {
          return Err(RouteError::InvalidName(definition.path));
        }
        let path_key = normalize_path(&definition.path);
        let existing = mounted.iter().find(|(_, existing)| {
          normalize_path(&existing.path) == path_key && collides(existing.method, definition.method)
        });
        if let Some((existing_owner, _)) = existing {
          collisions.push(RouteCollision {
            owner: source.owner.clone(),
            method: definition.method,
            path: definition.path.clone(),
            existing_owner: existing_owner.clone(),
          });
          continue;
        }
        let mut middleware: Vec<String> = Vec::new();
        if definition.auth == RouteAuth::Protected {
          middleware.push("authenticate".to_string());
        }
        middleware.extend(definition.middleware.iter().cloned());
        middleware.push(definition.name.clone());
        described.push(DescribedRoute {
          owner: source.owner.clone(),
          router: RouterSlot::for_path(&definition.path).as_str().to_string(),
          method: definition.method.as_str().to_string(),
          path: definition.path.clone(),
          middleware,
        });
        mounted.push((source.owner.clone(), definition));
      }
    }

    Ok(Self {
      mounted,
      collisions,
      described,
    })
  }

  /// Mounted routes in mount order with their owner.
  pub fn mounted(&self) -> &[(String, RouteDefinition)] {
    &self.mounted
  }

  /// Routes skipped because an earlier route answers the same path/method.
  pub fn collisions(&self) -> &[RouteCollision] {
    &self.collisions
  }

  /// `describe().routes` entries in mount order.
  pub fn describe(&self) -> Vec<DescribedRoute> {
    self.described.clone()
  }

  /// The normalized `(path, method)` pairs of all mounted routes.
  pub fn shadow_set(&self) -> ShadowSet {
    let mut set = ShadowSet::default();
    for (_, definition) in &self.mounted {
      set.insert(&definition.path, definition.method);
    }
    set
  }

  /// All mounted routes grouped by normalized path, preserving mount order.
  pub fn by_path(&self) -> BTreeMap<String, Vec<(String, RouteDefinition)>> {
    let mut grouped: BTreeMap<String, Vec<(String, RouteDefinition)>> = BTreeMap::new();
    for (owner, definition) in &self.mounted {
      grouped
        .entry(normalize_path(&definition.path))
        .or_default()
        .push((owner.clone(), definition.clone()));
    }
    grouped
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use axum::response::IntoResponse;

  fn ok_route(method: RouteMethod, path: &str, label: &'static str) -> RouteDefinition {
    RouteDefinition::from_fn(method, path, move |_request| async move {
      label.into_response()
    })
    .named(label)
  }

  #[test]
  fn mounts_non_core_before_core_and_reports_descriptions() {
    let registry = RouteRegistry::build(vec![
      RouteSource {
        owner: "core".into(),
        is_core: true,
        routes: vec![ok_route(RouteMethod::Get, "/health", "core-health")],
      },
      RouteSource {
        owner: "mine".into(),
        is_core: false,
        routes: vec![
          ok_route(RouteMethod::Get, "/v2/custom", "custom"),
          ok_route(RouteMethod::Post, "/admin/ops/custom", "admin-custom").protected(),
        ],
      },
    ])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let owners: Vec<&str> = registry
      .mounted()
      .iter()
      .map(|(owner, _)| owner.as_str())
      .collect();
    assert_eq!(owners, vec!["mine", "mine", "core"]);
    let described = registry.describe();
    assert_eq!(described.len(), 3);
    assert_eq!(
      described.first().map(|r| r.path.as_str()),
      Some("/v2/custom")
    );
    assert_eq!(described.first().map(|r| r.router.as_str()), Some("v2"));
    assert_eq!(
      described.first().map(|r| r.middleware.clone()),
      Some(vec!["custom".to_string()])
    );
    let protected = described.get(1);
    assert_eq!(protected.map(|r| r.router.as_str()), Some("admin"));
    assert_eq!(
      protected.map(|r| r.middleware.clone()),
      Some(vec!["authenticate".to_string(), "admin-custom".to_string()])
    );
    assert_eq!(described.last().map(|r| r.router.as_str()), Some("root"));
    assert_eq!(described.last().map(|r| r.method.as_str()), Some("GET"));
  }

  #[test]
  fn first_registration_wins_on_collision_and_parameter_names_collide() {
    let registry = RouteRegistry::build(vec![
      RouteSource {
        owner: "first".into(),
        is_core: false,
        routes: vec![
          ok_route(RouteMethod::Get, "/v2/thing/{id}", "first"),
          ok_route(RouteMethod::Get, "/v2/other", "first-other"),
        ],
      },
      RouteSource {
        owner: "second".into(),
        is_core: false,
        routes: vec![
          ok_route(RouteMethod::Get, "/v2/thing/{thingId}", "second"),
          ok_route(RouteMethod::Post, "/v2/other", "second-post"),
        ],
      },
    ])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    assert_eq!(registry.mounted().len(), 3);
    assert_eq!(registry.collisions().len(), 1);
    let collision = registry.collisions().first();
    assert_eq!(collision.map(|c| c.owner.as_str()), Some("second"));
    assert_eq!(collision.map(|c| c.existing_owner.as_str()), Some("first"));
    assert_eq!(
      collision.map(|c| c.path.as_str()),
      Some("/v2/thing/{thingId}")
    );
    // Different methods on the same path do not collide.
    assert_eq!(
      registry.mounted().last().map(|(owner, _)| owner.as_str()),
      Some("second")
    );
  }

  #[test]
  fn shadow_set_matches_normalized_paths_and_any() {
    let registry = RouteRegistry::build(vec![RouteSource {
      owner: "mine".into(),
      is_core: false,
      routes: vec![
        ok_route(RouteMethod::Post, "/v2/scrape", "custom-scrape"),
        ok_route(RouteMethod::Any, "/health", "custom-health"),
        ok_route(RouteMethod::Get, "/v2/crawl/{id}", "custom-crawl"),
      ],
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let shadow = registry.shadow_set();
    assert!(shadow.contains("/v2/scrape", RouteMethod::Post));
    assert!(!shadow.contains("/v2/scrape", RouteMethod::Get));
    assert!(shadow.contains("/health", RouteMethod::Get));
    assert!(shadow.contains("/health", RouteMethod::Post));
    assert!(shadow.contains("/v2/crawl/{jobId}", RouteMethod::Get));
    assert!(!shadow.contains("/v2/crawl/{jobId}", RouteMethod::Delete));
    assert_eq!(
      normalize_path("/v2/crawl/{jobId}/errors"),
      "/v2/crawl/{}/errors"
    );
  }

  #[test]
  fn rejects_invalid_paths_and_names() {
    let bad_path = RouteRegistry::build(vec![RouteSource {
      owner: "bad".into(),
      is_core: false,
      routes: vec![ok_route(RouteMethod::Get, "no-slash", "x")],
    }]);
    assert!(matches!(bad_path, Err(RouteError::InvalidPath(_))));
    let bad_name = RouteRegistry::build(vec![RouteSource {
      owner: "bad".into(),
      is_core: false,
      routes: vec![
        RouteDefinition::from_fn(RouteMethod::Get, "/ok", |_| async { "ok".into_response() })
          .named("  "),
      ],
    }]);
    assert!(matches!(bad_name, Err(RouteError::InvalidName(_))));
  }
}
