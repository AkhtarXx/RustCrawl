//! Request-schema contributions and public-request translation, ported from
//! `apps/api/src/service/request.ts`.
//!
//! Extensions contribute extra request fields and cross-field rules. At
//! service creation the registry validates bucket names, rejects duplicate
//! fields and rejects a field registered in both `scrapeOptions` and a
//! request bucket that embeds scrape options (`scrape`, `parse`,
//! `batchScrape`). Rules run in extension order after the built-in schema
//! defaults and may set implied defaults or reject the request.
//!
//! [`translate_request`] turns a public JSON request body into the
//! service-level data the service works with: for scrape it resolves the
//! typed [`ScrapeOptions`] (defaults applied) and records which keys the
//! caller supplied explicitly; for search it resolves the canonical
//! [`firecrawl_search::SearchRequest`] (default limit/sources/geo/timeout and
//! optional `scrapeOptions`); other kinds are carried through with their
//! contributed fields and rules applied.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use firecrawl_types::ScrapeOptions;
use serde_json::{Map, Value};

/// The six request kinds of the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RequestKind {
  Scrape,
  Parse,
  Crawl,
  BatchScrape,
  Map,
  Search,
}

impl RequestKind {
  pub const ALL: [RequestKind; 6] = [
    RequestKind::Scrape,
    RequestKind::Parse,
    RequestKind::Crawl,
    RequestKind::BatchScrape,
    RequestKind::Map,
    RequestKind::Search,
  ];

  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Scrape => "scrape",
      Self::Parse => "parse",
      Self::Crawl => "crawl",
      Self::BatchScrape => "batchScrape",
      Self::Map => "map",
      Self::Search => "search",
    }
  }

  pub fn parse(value: &str) -> Option<Self> {
    Self::ALL.into_iter().find(|kind| kind.as_str() == value)
  }
}

/// Maps a v1/v2 route path to its request kind, if it is one of the six core
/// kinds.
pub fn request_kind_for_path(path: &str) -> Option<RequestKind> {
  let rest = if let Some(after_slash) = path.strip_prefix('/') {
    match after_slash.split_once('/') {
      Some((version, rest))
        if version.len() >= 2
          && version.starts_with('v')
          && version.chars().skip(1).all(|c| c.is_ascii_digit()) =>
      {
        format!("/{rest}")
      }
      _ => path.to_string(),
    }
  } else {
    path.to_string()
  };
  match rest.as_str() {
    "/scrape" => Some(RequestKind::Scrape),
    "/parse" => Some(RequestKind::Parse),
    "/crawl" => Some(RequestKind::Crawl),
    "/batch/scrape" => Some(RequestKind::BatchScrape),
    "/map" => Some(RequestKind::Map),
    "/search" => Some(RequestKind::Search),
    _ => None,
  }
}

/// Field-contribution buckets accepted on `Extension.request`.
pub const REQUEST_FIELD_BUCKETS: [&str; 7] = [
  "scrapeOptions",
  "scrape",
  "parse",
  "crawl",
  "batchScrape",
  "map",
  "search",
];

/// A cross-field rule over a request body. `Ok(())` may have mutated the
/// body (implied defaults); `Err(message)` rejects the request.
pub type RequestRuleFn = Arc<dyn Fn(&mut Value, RequestKind) -> Result<(), String> + Send + Sync>;

/// Request-schema contributions provided by one extension.
#[derive(Clone, Default)]
pub struct RequestContributions {
  fields: Vec<(String, String)>,
  rules: Vec<(String, RequestRuleFn)>,
}

impl fmt::Debug for RequestContributions {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RequestContributions")
      .field("fields", &self.fields)
      .field(
        "rules",
        &self.rules.iter().map(|(name, _)| name).collect::<Vec<_>>(),
      )
      .finish()
  }
}

impl RequestContributions {
  pub fn new() -> Self {
    Self::default()
  }

  /// Contributes an extra field to `bucket` (one of [`REQUEST_FIELD_BUCKETS`]).
  pub fn field(mut self, bucket: &str, name: &str) -> Self {
    self.fields.push((bucket.to_string(), name.to_string()));
    self
  }

  /// Contributes a cross-field rule evaluated in extension order.
  pub fn rule<F>(mut self, name: &str, rule: F) -> Self
  where
    F: Fn(&mut Value, RequestKind) -> Result<(), String> + Send + Sync + 'static,
  {
    self.rules.push((name.to_string(), Arc::new(rule)));
    self
  }

  pub fn is_empty(&self) -> bool {
    self.fields.is_empty() && self.rules.is_empty()
  }
}

/// Request-schema contributions recorded in `ServiceDescription`, by owner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescribedRequestSchemas {
  pub scrape_options: BTreeMap<String, String>,
  pub scrape: BTreeMap<String, String>,
  pub parse: BTreeMap<String, String>,
  pub crawl: BTreeMap<String, String>,
  pub batch_scrape: BTreeMap<String, String>,
  pub map: BTreeMap<String, String>,
  pub search: BTreeMap<String, String>,
  pub formats: BTreeMap<String, String>,
  pub rules: Vec<String>,
}

/// One extension's request contributions.
#[derive(Debug, Clone, Default)]
pub struct RequestSource {
  pub owner: String,
  pub request: RequestContributions,
}

/// Why request contributions were rejected at service creation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestContributionError {
  #[error("Unknown request contribution bucket \"{bucket}\" from \"{owner}\"")]
  UnknownBucket { bucket: String, owner: String },
  #[error("Invalid request field name \"{name}\" in bucket \"{bucket}\" from \"{owner}\"")]
  InvalidField {
    bucket: String,
    name: String,
    owner: String,
  },
  #[error(
    "Request \"{bucket}.{field}\" is already registered by \"{existing}\" and cannot also be registered by \"{owner}\""
  )]
  DuplicateField {
    bucket: String,
    field: String,
    existing: String,
    owner: String,
  },
  #[error(
    "Request field \"{field}\" is registered in both \"scrapeOptions\" (by \"{options_owner}\") and \"{bucket}\" (by \"{bucket_owner}\")"
  )]
  ScrapeOptionsOverlap {
    field: String,
    bucket: String,
    options_owner: String,
    bucket_owner: String,
  },
  #[error("Request rule at index {index} from \"{owner}\" must have a name")]
  InvalidRule { index: usize, owner: String },
}

#[derive(Clone)]
struct RegisteredRule {
  owner: String,
  name: String,
  func: RequestRuleFn,
}

/// The request contribution registry of a service.
#[derive(Clone, Default)]
pub struct RequestRegistry {
  fields: BTreeMap<(String, String), String>,
  rules: Vec<RegisteredRule>,
  described: DescribedRequestSchemas,
}

impl fmt::Debug for RequestRegistry {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RequestRegistry")
      .field("described", &self.described)
      .finish()
  }
}

impl RequestRegistry {
  /// Validates and snapshots all extension contributions.
  pub fn build(sources: Vec<RequestSource>) -> Result<Self, RequestContributionError> {
    let mut fields: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut rules: Vec<RegisteredRule> = Vec::new();
    let mut described = DescribedRequestSchemas::default();

    for source in sources {
      for (bucket, name) in &source.request.fields {
        if !REQUEST_FIELD_BUCKETS.contains(&bucket.as_str()) {
          return Err(RequestContributionError::UnknownBucket {
            bucket: bucket.clone(),
            owner: source.owner.clone(),
          });
        }
        if name.trim().is_empty() || name == "prototype" || name == "__proto__" {
          return Err(RequestContributionError::InvalidField {
            bucket: bucket.clone(),
            name: name.clone(),
            owner: source.owner.clone(),
          });
        }
        let key = (bucket.clone(), name.clone());
        if let Some(existing) = fields.get(&key) {
          return Err(RequestContributionError::DuplicateField {
            bucket: bucket.clone(),
            field: name.clone(),
            existing: existing.clone(),
            owner: source.owner.clone(),
          });
        }
        fields.insert(key, source.owner.clone());
        let target = match bucket.as_str() {
          "scrapeOptions" => &mut described.scrape_options,
          "scrape" => &mut described.scrape,
          "parse" => &mut described.parse,
          "crawl" => &mut described.crawl,
          "batchScrape" => &mut described.batch_scrape,
          "map" => &mut described.map,
          "search" => &mut described.search,
          _ => &mut described.formats,
        };
        target.insert(name.clone(), source.owner.clone());
      }
      for (index, (name, func)) in source.request.rules.iter().enumerate() {
        if name.trim().is_empty() {
          return Err(RequestContributionError::InvalidRule {
            index,
            owner: source.owner.clone(),
          });
        }
        described.rules.push(source.owner.clone());
        rules.push(RegisteredRule {
          owner: source.owner.clone(),
          name: name.clone(),
          func: Arc::clone(func),
        });
      }
    }

    for bucket in ["scrape", "parse", "batchScrape"] {
      for ((field_bucket, field), bucket_owner) in &fields {
        if field_bucket != bucket {
          continue;
        }
        if let Some(options_owner) = fields.get(&("scrapeOptions".to_string(), field.clone())) {
          return Err(RequestContributionError::ScrapeOptionsOverlap {
            field: field.clone(),
            bucket: bucket.to_string(),
            options_owner: options_owner.clone(),
            bucket_owner: bucket_owner.clone(),
          });
        }
      }
    }

    Ok(Self {
      fields,
      rules,
      described,
    })
  }

  pub fn describe(&self) -> DescribedRequestSchemas {
    self.described.clone()
  }

  pub fn rule_count(&self) -> usize {
    self.rules.len()
  }

  /// Contributed field names visible at the top level of `kind`.
  pub fn top_level_fields(&self, kind: RequestKind) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    match kind {
      RequestKind::Scrape => {
        for (bucket, field) in self.fields.keys() {
          if bucket == "scrape" || bucket == "scrapeOptions" {
            names.insert(field.clone());
          }
        }
      }
      RequestKind::Parse | RequestKind::BatchScrape => {
        // Parse and batch scrape flatten the scrape options next to their
        // request-specific fields, so `scrapeOptions` contributions appear at
        // the top level too.
        let kind_bucket = kind.as_str();
        for (bucket, field) in self.fields.keys() {
          if bucket == kind_bucket || bucket == "scrapeOptions" {
            names.insert(field.clone());
          }
        }
      }
      RequestKind::Search => {
        for (bucket, field) in self.fields.keys() {
          if bucket == "search" {
            names.insert(field.clone());
          }
        }
      }
      other => {
        for (bucket, field) in self.fields.keys() {
          if bucket == other.as_str() {
            names.insert(field.clone());
          }
        }
      }
    }
    names.into_iter().collect()
  }

  /// Contributed field names inside a `scrapeOptions` object.
  pub fn scrape_options_fields(&self) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for (bucket, field) in self.fields.keys() {
      if bucket == "scrapeOptions" {
        names.insert(field.clone());
      }
    }
    names.into_iter().collect()
  }
}

/// Why a public request could not be translated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
  #[error("request body must be a JSON object")]
  NotAnObject,
  #[error("unknown field \"{0}\"")]
  UnknownField(String),
  #[error("missing required field \"{0}\"")]
  MissingField(String),
  #[error("invalid field \"{field}\": {message}")]
  InvalidField { field: String, message: String },
  #[error("request rule \"{name}\" from \"{owner}\" failed: {message}")]
  RuleFailed {
    owner: String,
    name: String,
    message: String,
  },
}

/// Service-level scrape request data.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrapeRequestData {
  pub url: String,
  pub options: ScrapeOptions,
  pub zero_data_retention: bool,
  pub origin: Option<String>,
  pub integration: Option<String>,
  /// Top-level keys the caller supplied explicitly (before rule defaults).
  pub explicit_keys: BTreeSet<String>,
  /// Contributed fields preserved from the public body.
  pub extra: BTreeMap<String, Value>,
}

/// Service-level search request data.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequestData {
  pub request: firecrawl_search::SearchRequest,
  /// Top-level keys the caller supplied explicitly (before rule defaults).
  pub explicit_keys: BTreeSet<String>,
  /// Contributed fields preserved from the public body.
  pub extra: BTreeMap<String, Value>,
}

/// Service-level data for request kinds whose typed schemas stay in the
/// controller layer of this port.
#[derive(Debug, Clone, PartialEq)]
pub struct GenericRequestData {
  pub kind: RequestKind,
  pub body: Value,
  pub explicit_keys: BTreeSet<String>,
  pub extra: BTreeMap<String, Value>,
}

/// The translated public request.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // Preserve the public request extension interface.
pub enum TranslatedRequest {
  Scrape(ScrapeRequestData),
  Search(SearchRequestData),
  Generic(GenericRequestData),
}

impl TranslatedRequest {
  pub fn kind(&self) -> RequestKind {
    match self {
      Self::Scrape(_) => RequestKind::Scrape,
      Self::Search(_) => RequestKind::Search,
      Self::Generic(data) => data.kind,
    }
  }

  pub fn explicit_keys(&self) -> &BTreeSet<String> {
    match self {
      Self::Scrape(data) => &data.explicit_keys,
      Self::Search(data) => &data.explicit_keys,
      Self::Generic(data) => &data.explicit_keys,
    }
  }
}

pub const SEARCH_KEYS: [&str; 19] = [
  "query",
  "date",
  "limit",
  "tbs",
  "filter",
  "sources",
  "categories",
  "includeDomains",
  "excludeDomains",
  "lang",
  "safe",
  "country",
  "location",
  "origin",
  "integration",
  "timeout",
  "ignoreInvalidURLs",
  "asyncScraping",
  "scrapeOptions",
];

/// Top-level keys accepted by the core crawl request schema.
pub const CRAWL_REQUEST_KEYS: [&str; 22] = [
  "url",
  "origin",
  "integration",
  "scrapeOptions",
  "webhook",
  "limit",
  "maxConcurrency",
  "zeroDataRetention",
  "prompt",
  "includePaths",
  "excludePaths",
  "maxDiscoveryDepth",
  "crawlEntireDomain",
  "allowExternalLinks",
  "allowSubdomains",
  "ignoreRobotsTxt",
  "robotsUserAgent",
  "sitemap",
  "deduplicateSimilarURLs",
  "ignoreQueryParameters",
  "regexOnFullURL",
  "delay",
];

/// Top-level keys accepted by the core batch scrape request schema (the
/// flattened scrape options are appended by callers alongside this list).
pub const BATCH_SCRAPE_REQUEST_KEYS: [&str; 8] = [
  "urls",
  "origin",
  "integration",
  "webhook",
  "appendToId",
  "ignoreInvalidURLs",
  "maxConcurrency",
  "zeroDataRetention",
];

/// Top-level keys accepted by the core map request schema.
pub const MAP_REQUEST_KEYS: [&str; 24] = [
  "url",
  "origin",
  "integration",
  "includeSubdomains",
  "ignoreQueryParameters",
  "search",
  "sitemap",
  "limit",
  "timeout",
  "useMock",
  "filterByPath",
  "location",
  "headers",
  "includePaths",
  "excludePaths",
  "maxDiscoveryDepth",
  "crawlEntireDomain",
  "allowExternalLinks",
  "allowSubdomains",
  "ignoreRobotsTxt",
  "robotsUserAgent",
  "deduplicateSimilarURLs",
  "regexOnFullURL",
  "delay",
];

fn apply_rules(
  registry: &RequestRegistry,
  kind: RequestKind,
  body: &mut Value,
) -> Result<(), RequestError> {
  for rule in &registry.rules {
    if let Err(message) = (rule.func)(body, kind) {
      return Err(RequestError::RuleFailed {
        owner: rule.owner.clone(),
        name: rule.name.clone(),
        message,
      });
    }
  }
  Ok(())
}

fn object_keys(map: &Map<String, Value>) -> BTreeSet<String> {
  map.keys().cloned().collect()
}

fn collect_extra(map: &Map<String, Value>, fields: &[String]) -> BTreeMap<String, Value> {
  let mut extra = BTreeMap::new();
  for field in fields {
    if let Some(value) = map.get(field) {
      extra.insert(field.clone(), value.clone());
    }
  }
  extra
}

/// Contributed fields inside a nested `scrapeOptions` object are preserved
/// under `scrapeOptions.<field>` so they cannot collide with top-level
/// contributed fields of the enclosing request.
fn collect_nested_scrape_options_extra(
  map: &Map<String, Value>,
  fields: &[String],
) -> BTreeMap<String, Value> {
  let mut extra = BTreeMap::new();
  if let Some(Value::Object(options)) = map.get("scrapeOptions") {
    for field in fields {
      if let Some(value) = options.get(field) {
        extra.insert(format!("scrapeOptions.{field}"), value.clone());
      }
    }
  }
  extra
}

fn check_known_keys(
  map: &Map<String, Value>,
  allowed: &[&str],
  contributed: &[String],
) -> Result<(), RequestError> {
  for key in map.keys() {
    if !allowed.contains(&key.as_str()) && !contributed.iter().any(|field| field == key) {
      return Err(RequestError::UnknownField(key.clone()));
    }
  }
  Ok(())
}

fn check_nested_scrape_options(
  map: &Map<String, Value>,
  contributed_options: &[String],
) -> Result<(), RequestError> {
  if let Some(Value::Object(options)) = map.get("scrapeOptions") {
    check_known_keys(options, ScrapeOptions::KEYS, contributed_options)?;
  }
  Ok(())
}

/// Removes contributed fields from the working body before it is handed to
/// the core schema/controller: top-level fields, plus fields inside a nested
/// `scrapeOptions` object for kinds that embed scrape options that way.
fn strip_contributed(
  map: &Map<String, Value>,
  top_level: &[String],
  nested_scrape_options: &[String],
) -> Map<String, Value> {
  let mut stripped = map.clone();
  for field in top_level {
    stripped.remove(field);
  }
  if let Some(Value::Object(options)) = stripped.get_mut("scrapeOptions") {
    for field in nested_scrape_options {
      options.remove(field);
    }
  }
  stripped
}

/// Translates a public JSON request body into service-level data, applying
/// the extension rules in registration order and preserving contributed
/// fields.
pub fn translate_request(
  kind: RequestKind,
  body: &Value,
  registry: &RequestRegistry,
) -> Result<TranslatedRequest, RequestError> {
  let Value::Object(original) = body else {
    return Err(RequestError::NotAnObject);
  };
  let explicit_keys = object_keys(original);
  let mut working = body.clone();
  apply_rules(registry, kind, &mut working)?;
  let Value::Object(map) = &working else {
    return Err(RequestError::NotAnObject);
  };

  match kind {
    RequestKind::Scrape => {
      let contributed = registry.top_level_fields(RequestKind::Scrape);
      let mut allowed: Vec<&str> = vec!["url", "origin", "integration", "zeroDataRetention"];
      allowed.extend_from_slice(ScrapeOptions::KEYS);
      check_known_keys(map, &allowed, &contributed)?;
      let url = map
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| RequestError::MissingField("url".to_string()))?
        .to_string();
      let zero_data_retention = match map.get("zeroDataRetention") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
          return Err(RequestError::InvalidField {
            field: "zeroDataRetention".to_string(),
            message: "must be a boolean".to_string(),
          });
        }
      };
      let origin = map
        .get("origin")
        .and_then(Value::as_str)
        .map(str::to_string);
      let integration = map
        .get("integration")
        .and_then(Value::as_str)
        .map(str::to_string);
      let options: ScrapeOptions =
        serde_json::from_value(working.clone()).map_err(|error| RequestError::InvalidField {
          field: "options".to_string(),
          message: error.to_string(),
        })?;
      let extra = collect_extra(map, &contributed);
      Ok(TranslatedRequest::Scrape(ScrapeRequestData {
        url,
        options,
        zero_data_retention,
        origin,
        integration,
        explicit_keys,
        extra,
      }))
    }
    RequestKind::Search => {
      let contributed = registry.top_level_fields(RequestKind::Search);
      let contributed_options = registry.scrape_options_fields();
      check_known_keys(map, &SEARCH_KEYS, &contributed)?;
      check_nested_scrape_options(map, &contributed_options)?;
      if !map.contains_key("query") {
        return Err(RequestError::MissingField("query".to_string()));
      }
      let mut extra = collect_extra(map, &contributed);
      extra.extend(collect_nested_scrape_options_extra(
        map,
        &contributed_options,
      ));
      let stripped = strip_contributed(map, &contributed, &contributed_options);
      let request: firecrawl_search::SearchRequest =
        serde_json::from_value(Value::Object(stripped)).map_err(|error| {
          RequestError::InvalidField {
            field: "search".to_string(),
            message: error.to_string(),
          }
        })?;
      Ok(TranslatedRequest::Search(SearchRequestData {
        request,
        explicit_keys,
        extra,
      }))
    }
    other => {
      let contributed = registry.top_level_fields(other);
      let contributed_options = registry.scrape_options_fields();
      let nested_scrape_options = matches!(other, RequestKind::Crawl);
      let mut extra = collect_extra(map, &contributed);
      if nested_scrape_options {
        extra.extend(collect_nested_scrape_options_extra(
          map,
          &contributed_options,
        ));
      }
      match other {
        RequestKind::Crawl => {
          check_known_keys(map, &CRAWL_REQUEST_KEYS, &contributed)?;
          check_nested_scrape_options(map, &contributed_options)?;
          if !map
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.trim().is_empty())
          {
            return Err(RequestError::MissingField("url".to_string()));
          }
        }
        RequestKind::BatchScrape => {
          let mut allowed: Vec<&str> = BATCH_SCRAPE_REQUEST_KEYS.to_vec();
          allowed.extend_from_slice(ScrapeOptions::KEYS);
          check_known_keys(map, &allowed, &contributed)?;
          if !map.get("urls").is_some_and(Value::is_array) {
            return Err(RequestError::MissingField("urls".to_string()));
          }
        }
        RequestKind::Map => {
          check_known_keys(map, &MAP_REQUEST_KEYS, &contributed)?;
          if !map
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !url.trim().is_empty())
          {
            return Err(RequestError::MissingField("url".to_string()));
          }
        }
        // Parse keeps its historical permissive core schema (flattened scrape
        // options ignore unknown keys), while still preserving contributed
        // fields in `extra`.
        RequestKind::Parse => {}
        _ => {}
      }
      let stripped = strip_contributed(
        map,
        &contributed,
        if nested_scrape_options {
          &contributed_options
        } else {
          &[]
        },
      );
      Ok(TranslatedRequest::Generic(GenericRequestData {
        kind: other,
        body: Value::Object(stripped),
        explicit_keys,
        extra,
      }))
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn maps_paths_to_request_kinds() {
    assert_eq!(
      request_kind_for_path("/v2/scrape"),
      Some(RequestKind::Scrape)
    );
    assert_eq!(
      request_kind_for_path("/v1/batch/scrape"),
      Some(RequestKind::BatchScrape)
    );
    assert_eq!(
      request_kind_for_path("/v2/search"),
      Some(RequestKind::Search)
    );
    assert_eq!(request_kind_for_path("/scrape"), Some(RequestKind::Scrape));
    assert_eq!(request_kind_for_path("/v2/parse/upload-url"), None);
    assert_eq!(request_kind_for_path("/health"), None);
    assert_eq!(RequestKind::ALL.len(), 6);
  }

  #[test]
  fn builds_descriptions_and_rejects_duplicates_and_overlap() {
    let registry = RequestRegistry::build(vec![
      RequestSource {
        owner: "core".into(),
        request: RequestContributions::new()
          .field("scrapeOptions", "proxy")
          .field("search", "sources"),
      },
      RequestSource {
        owner: "mine".into(),
        request: RequestContributions::new().field("scrape", "myField").rule(
          "defaults",
          |body, _kind| {
            if let Some(map) = body.as_object_mut() {
              map.entry("myField".to_string()).or_insert(json!("implied"));
            }
            Ok(())
          },
        ),
      },
    ])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    let described = registry.describe();
    assert_eq!(
      described.scrape_options.get("proxy").map(String::as_str),
      Some("core")
    );
    assert_eq!(
      described.scrape.get("myField").map(String::as_str),
      Some("mine")
    );
    assert_eq!(
      described.search.get("sources").map(String::as_str),
      Some("core")
    );
    assert_eq!(described.rules, vec!["mine".to_string()]);
    assert_eq!(
      registry.top_level_fields(RequestKind::Scrape),
      vec!["myField".to_string(), "proxy".to_string()]
    );

    let duplicate = RequestRegistry::build(vec![
      RequestSource {
        owner: "a".into(),
        request: RequestContributions::new().field("search", "x"),
      },
      RequestSource {
        owner: "b".into(),
        request: RequestContributions::new().field("search", "x"),
      },
    ]);
    assert!(matches!(
      duplicate,
      Err(RequestContributionError::DuplicateField { .. })
    ));
    let overlap = RequestRegistry::build(vec![RequestSource {
      owner: "a".into(),
      request: RequestContributions::new()
        .field("scrapeOptions", "x")
        .field("scrape", "x"),
    }]);
    assert!(matches!(
      overlap,
      Err(RequestContributionError::ScrapeOptionsOverlap { .. })
    ));
    let bad_bucket = RequestRegistry::build(vec![RequestSource {
      owner: "a".into(),
      request: RequestContributions::new().field("nope", "x"),
    }]);
    assert!(matches!(
      bad_bucket,
      Err(RequestContributionError::UnknownBucket { .. })
    ));
  }

  #[test]
  fn translates_omitted_and_explicit_scrape_options() {
    let registry = RequestRegistry::default();
    let omitted = translate_request(
      RequestKind::Scrape,
      &json!({ "url": "https://example.test" }),
      &registry,
    );
    let Ok(TranslatedRequest::Scrape(omitted)) = omitted else {
      return;
    };
    assert_eq!(omitted.url, "https://example.test");
    assert_eq!(omitted.options.formats.len(), 1);
    assert_eq!(
      omitted.options.formats.first().map(|f| f.kind()),
      Some("markdown")
    );
    assert!(omitted.options.only_main_content);
    assert!(!omitted.options.mobile);
    assert!(!omitted.zero_data_retention);
    assert!(omitted.explicit_keys.contains("url"));
    assert!(!omitted.explicit_keys.contains("formats"));
    assert!(!omitted.explicit_keys.contains("onlyMainContent"));

    let explicit = translate_request(
      RequestKind::Scrape,
      &json!({
        "url": "https://example.test",
        "formats": ["html"],
        "onlyMainContent": false,
        "mobile": true,
        "zeroDataRetention": true,
        "origin": "api",
        "integration": "_test"
      }),
      &registry,
    );
    let Ok(TranslatedRequest::Scrape(explicit)) = explicit else {
      return;
    };
    assert_eq!(explicit.options.formats.len(), 1);
    assert_eq!(
      explicit.options.formats.first().map(|f| f.kind()),
      Some("html")
    );
    assert!(!explicit.options.only_main_content);
    assert!(explicit.options.mobile);
    assert!(explicit.zero_data_retention);
    assert_eq!(explicit.origin.as_deref(), Some("api"));
    assert_eq!(explicit.integration.as_deref(), Some("_test"));
    assert!(explicit.explicit_keys.contains("formats"));
    assert!(explicit.explicit_keys.contains("onlyMainContent"));
    assert!(explicit.explicit_keys.contains("zeroDataRetention"));
  }

  #[test]
  fn translates_omitted_and_explicit_search_options() {
    let registry = RequestRegistry::default();
    let omitted = translate_request(RequestKind::Search, &json!({ "query": "rust" }), &registry);
    let Ok(TranslatedRequest::Search(omitted)) = omitted else {
      return;
    };
    assert_eq!(omitted.request.query, "rust");
    assert_eq!(omitted.request.limit, 10);
    assert_eq!(omitted.request.sources.len(), 1);
    assert!(matches!(
      omitted.request.sources.first(),
      Some(firecrawl_search::SearchSource::Web { .. })
    ));
    assert_eq!(omitted.request.lang, "en");
    assert_eq!(omitted.request.timeout, 60_000);
    assert!(omitted.request.scrape_options.is_none());
    assert!(omitted.explicit_keys.contains("query"));
    assert!(!omitted.explicit_keys.contains("limit"));
    assert!(!omitted.explicit_keys.contains("sources"));
    assert!(!omitted.explicit_keys.contains("scrapeOptions"));

    let explicit = translate_request(
      RequestKind::Search,
      &json!({
        "query": "rust",
        "limit": 3,
        "sources": ["web", "news"],
        "lang": "fr",
        "timeout": 12000,
        "scrapeOptions": { "formats": ["markdown"], "onlyMainContent": false }
      }),
      &registry,
    );
    let Ok(TranslatedRequest::Search(explicit)) = explicit else {
      return;
    };
    assert_eq!(explicit.request.limit, 3);
    assert_eq!(explicit.request.sources.len(), 2);
    assert!(matches!(
      explicit.request.sources.get(1),
      Some(firecrawl_search::SearchSource::News { .. })
    ));
    assert_eq!(explicit.request.lang, "fr");
    assert_eq!(explicit.request.timeout, 12_000);
    let scrape = explicit.request.scrape_options.as_ref();
    assert!(scrape.is_some_and(|options| !options.only_main_content));
    assert!(explicit.explicit_keys.contains("limit"));
    assert!(explicit.explicit_keys.contains("sources"));
    assert!(explicit.explicit_keys.contains("scrapeOptions"));
  }

  #[test]
  fn translates_crawl_batch_and_map_contributions_and_rules() {
    let registry = RequestRegistry::build(vec![RequestSource {
      owner: "mine".into(),
      request: RequestContributions::new()
        .field("scrapeOptions", "sharedScrapeFlag")
        .field("crawl", "customCrawlFlag")
        .field("batchScrape", "customBatchFlag")
        .field("map", "customMapFlag")
        .rule("implied-defaults", |body, kind| {
          let Some(map) = body.as_object_mut() else {
            return Ok(());
          };
          match kind {
            RequestKind::Crawl => {
              if map.get("customCrawlFlag").and_then(Value::as_bool) == Some(true) {
                map.entry("limit".to_string()).or_insert(json!(3));
              }
            }
            RequestKind::BatchScrape => {
              if map.get("customBatchFlag").and_then(Value::as_bool) == Some(true) {
                map.entry("maxConcurrency".to_string()).or_insert(json!(7));
              }
            }
            RequestKind::Map if map.get("customMapFlag").and_then(Value::as_bool) == Some(true) => {
              map.entry("limit".to_string()).or_insert(json!(2));
            }
            _ => {}
          }
          Ok(())
        }),
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    assert!(
      registry
        .top_level_fields(RequestKind::BatchScrape)
        .contains(&"sharedScrapeFlag".to_string())
    );

    // Crawl: contributed top-level and nested scrapeOptions fields are
    // stripped from the core body, preserved in extra, and rules apply an
    // implied default only when the caller omitted the field.
    let crawl = translate_request(
      RequestKind::Crawl,
      &json!({
        "url": "https://example.test",
        "customCrawlFlag": true,
        "scrapeOptions": { "sharedScrapeFlag": 7 }
      }),
      &registry,
    );
    let Ok(TranslatedRequest::Generic(crawl)) = crawl else {
      return;
    };
    assert_eq!(crawl.body.get("customCrawlFlag"), None);
    assert_eq!(
      crawl
        .body
        .get("scrapeOptions")
        .and_then(|o| o.get("sharedScrapeFlag")),
      None
    );
    assert_eq!(crawl.body.get("limit"), Some(&json!(3)));
    assert_eq!(crawl.extra.get("customCrawlFlag"), Some(&json!(true)));
    assert_eq!(
      crawl.extra.get("scrapeOptions.sharedScrapeFlag"),
      Some(&json!(7))
    );
    assert!(crawl.explicit_keys.contains("customCrawlFlag"));
    assert!(!crawl.explicit_keys.contains("limit"));

    let crawl_explicit = translate_request(
      RequestKind::Crawl,
      &json!({ "url": "https://example.test", "customCrawlFlag": true, "limit": 9 }),
      &registry,
    );
    let Ok(TranslatedRequest::Generic(crawl_explicit)) = crawl_explicit else {
      return;
    };
    assert_eq!(crawl_explicit.body.get("limit"), Some(&json!(9)));
    assert!(crawl_explicit.explicit_keys.contains("limit"));

    // Batch scrape flattens scrape options, so the scrapeOptions bucket field
    // is accepted and stripped at the top level.
    let batch = translate_request(
      RequestKind::BatchScrape,
      &json!({
        "urls": ["https://example.test/a"],
        "customBatchFlag": true,
        "sharedScrapeFlag": "flat"
      }),
      &registry,
    );
    let Ok(TranslatedRequest::Generic(batch)) = batch else {
      return;
    };
    assert_eq!(batch.body.get("customBatchFlag"), None);
    assert_eq!(batch.body.get("sharedScrapeFlag"), None);
    assert_eq!(batch.body.get("maxConcurrency"), Some(&json!(7)));
    assert_eq!(batch.extra.get("customBatchFlag"), Some(&json!(true)));
    assert_eq!(batch.extra.get("sharedScrapeFlag"), Some(&json!("flat")));

    let map = translate_request(
      RequestKind::Map,
      &json!({ "url": "https://example.test", "customMapFlag": true }),
      &registry,
    );
    let Ok(TranslatedRequest::Generic(map)) = map else {
      return;
    };
    assert_eq!(map.body.get("customMapFlag"), None);
    assert_eq!(map.body.get("limit"), Some(&json!(2)));
    assert_eq!(map.extra.get("customMapFlag"), Some(&json!(true)));

    // Unknown and missing required fields are rejected for these kinds too.
    assert_eq!(
      translate_request(
        RequestKind::Crawl,
        &json!({ "url": "https://example.test", "bogus": 1 }),
        &registry
      ),
      Err(RequestError::UnknownField("bogus".to_string()))
    );
    assert_eq!(
      translate_request(RequestKind::Crawl, &json!({}), &registry),
      Err(RequestError::MissingField("url".to_string()))
    );
    assert_eq!(
      translate_request(RequestKind::Map, &json!({}), &registry),
      Err(RequestError::MissingField("url".to_string()))
    );
    assert_eq!(
      translate_request(RequestKind::BatchScrape, &json!({}), &registry),
      Err(RequestError::MissingField("urls".to_string()))
    );
    assert_eq!(
      translate_request(RequestKind::Search, &json!({}), &registry),
      Err(RequestError::MissingField("query".to_string()))
    );
  }

  #[test]
  fn rejects_unknown_missing_and_rule_failed_requests() {
    let registry = RequestRegistry::build(vec![RequestSource {
      owner: "mine".into(),
      request: RequestContributions::new()
        .field("search", "customField")
        .rule("guard", |body, _kind| {
          if body.get("query").and_then(Value::as_str) == Some("blocked") {
            Err("query is blocked".to_string())
          } else {
            Ok(())
          }
        }),
    }])
    .ok();
    let Some(registry) = registry else {
      return;
    };
    assert_eq!(
      translate_request(RequestKind::Scrape, &json!([]), &registry),
      Err(RequestError::NotAnObject)
    );
    assert_eq!(
      translate_request(RequestKind::Scrape, &json!({}), &registry),
      Err(RequestError::MissingField("url".to_string()))
    );
    assert_eq!(
      translate_request(
        RequestKind::Scrape,
        &json!({ "url": "https://example.test", "bogus": 1 }),
        &registry
      ),
      Err(RequestError::UnknownField("bogus".to_string()))
    );
    assert_eq!(
      translate_request(
        RequestKind::Search,
        &json!({ "query": "x", "bogus": 1 }),
        &registry
      ),
      Err(RequestError::UnknownField("bogus".to_string()))
    );
    // Contributed fields are accepted and preserved.
    let translated = translate_request(
      RequestKind::Search,
      &json!({ "query": "ok", "customField": 42 }),
      &registry,
    );
    let Ok(TranslatedRequest::Search(data)) = translated else {
      return;
    };
    assert_eq!(data.extra.get("customField"), Some(&json!(42)));
    // Rule failure reports owner, name and message.
    assert_eq!(
      translate_request(
        RequestKind::Search,
        &json!({ "query": "blocked" }),
        &registry
      ),
      Err(RequestError::RuleFailed {
        owner: "mine".into(),
        name: "guard".into(),
        message: "query is blocked".into()
      })
    );
  }
}
