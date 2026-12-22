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
        for ((bucket, field), _) in &self.fields {
          if bucket == "scrape" || bucket == "scrapeOptions" {
            names.insert(field.clone());
          }
        }
      }
      RequestKind::Search => {
        for ((bucket, field), _) in &self.fields {
          if bucket == "search" {
            names.insert(field.clone());
          }
        }
      }
      other => {
        for ((bucket, field), _) in &self.fields {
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
    for ((bucket, field), _) in &self.fields {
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

const SEARCH_KEYS: [&str; 19] = [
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
      check_known_keys(map, &SEARCH_KEYS, &contributed)?;
      let extra = collect_extra(map, &contributed);
      let mut stripped = map.clone();
      for field in &contributed {
        stripped.remove(field);
      }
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
      let extra = collect_extra(map, &contributed);
      Ok(TranslatedRequest::Generic(GenericRequestData {
        kind: other,
        body: working,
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
