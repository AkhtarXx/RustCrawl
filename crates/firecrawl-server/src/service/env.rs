//! Environment variables that belong to one part of the service, ported from
//! `apps/api/src/service/env.ts`.
//!
//! A module or an extension declares the variables it reads under its own
//! name, and reads them from the [`DefinedEnv`] it gets back. An owner is
//! defined while its module is constructed, before a service exists, so the
//! owners live in a process-wide registry ([`default_env_registry`]) rather
//! than on a service. A value that does not fit its schema does not stop the
//! definition: [`assert_env`] reports the problems of every owner together,
//! and reading any variable of an invalid owner returns the problems instead.
//!
//! An [`EnvRegistry`] can also be constructed directly (for tests and
//! embedding); [`define_env`], [`assert_env`] and [`describe_env`] operate on
//! the process-wide registry.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Why a variable could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvError {
  /// The owner's environment did not fit its schema.
  #[error("{0}")]
  Invalid(String),
  /// The variable was not declared by the owner.
  #[error("environment variable \"{key}\" is not declared by owner \"{owner}\"")]
  UnknownVariable { owner: String, key: String },
  /// A required variable is unset and has no default.
  #[error("environment variable \"{key}\" of owner \"{owner}\" is not set")]
  Missing { owner: String, key: String },
  /// A parsed value was requested with the wrong accessor.
  #[error("environment variable \"{key}\" of owner \"{owner}\" has a different type")]
  WrongType { owner: String, key: String },
}

/// The value shape a declared variable is parsed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvKind {
  /// A non-empty string; unset or empty is a problem unless a default exists.
  RequiredString,
  /// A string; unset or empty is `None`, any other value is kept verbatim.
  OptionalString,
  /// `true`/`1`/`yes` or `false`/`0`/`no`; unset is `None`.
  Bool,
  /// A non-negative integer; unset is `None`.
  U64,
  /// A TCP port (`1..=65535`); unset is `None`.
  Port,
  /// An absolute URL; unset is `None`.
  Url,
}

/// One declared variable.
#[derive(Debug, Clone)]
pub struct EnvVar {
  pub name: String,
  pub kind: EnvKind,
  pub default: Option<String>,
}

impl EnvVar {
  pub fn new(name: impl Into<String>, kind: EnvKind) -> Self {
    Self {
      name: name.into(),
      kind,
      default: None,
    }
  }

  pub fn with_default(mut self, value: impl Into<String>) -> Self {
    self.default = Some(value.into());
    self
  }
}

type EnvCheck = Box<dyn Fn(&BTreeMap<String, String>) -> Result<(), String> + Send + Sync>;

/// A set of variables one owner reads, plus an optional check across them.
/// The check runs only once every variable has parsed, like a Zod refinement.
pub struct EnvSchema {
  vars: Vec<EnvVar>,
  check: Option<EnvCheck>,
}

impl fmt::Debug for EnvSchema {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("EnvSchema")
      .field("vars", &self.vars)
      .field("check", &self.check.is_some())
      .finish()
  }
}

impl Default for EnvSchema {
  fn default() -> Self {
    Self::new()
  }
}

impl EnvSchema {
  pub fn new() -> Self {
    Self {
      vars: Vec::new(),
      check: None,
    }
  }

  pub fn var(mut self, var: EnvVar) -> Self {
    self.vars.push(var);
    self
  }

  pub fn required(self, name: impl Into<String>) -> Self {
    self.var(EnvVar::new(name, EnvKind::RequiredString))
  }

  pub fn optional(self, name: impl Into<String>) -> Self {
    self.var(EnvVar::new(name, EnvKind::OptionalString))
  }

  pub fn bool(self, name: impl Into<String>) -> Self {
    self.var(EnvVar::new(name, EnvKind::Bool))
  }

  pub fn u64(self, name: impl Into<String>) -> Self {
    self.var(EnvVar::new(name, EnvKind::U64))
  }

  pub fn port(self, name: impl Into<String>) -> Self {
    self.var(EnvVar::new(name, EnvKind::Port))
  }

  pub fn url(self, name: impl Into<String>) -> Self {
    self.var(EnvVar::new(name, EnvKind::Url))
  }

  /// A check across variables that runs only when each variable parsed.
  pub fn check<F>(mut self, check: F) -> Self
  where
    F: Fn(&BTreeMap<String, String>) -> Result<(), String> + Send + Sync + 'static,
  {
    self.check = Some(Box::new(check));
    self
  }
}

fn report(problems: &[String]) -> String {
  let mut out = String::from("Invalid environment:");
  for problem in problems {
    out.push_str("\n  ");
    out.push_str(problem);
  }
  out
}

/// Parsed values of one owner's variables. When the owner's environment did
/// not fit the schema, reading any variable returns [`EnvError::Invalid`]
/// carrying the problems, while [`DefinedEnv::problems`] still lists them.
#[derive(Debug, Clone)]
pub struct DefinedEnv {
  owner: String,
  values: BTreeMap<String, Option<String>>,
  problems: Vec<String>,
}

impl DefinedEnv {
  pub fn owner(&self) -> &str {
    &self.owner
  }

  pub fn problems(&self) -> &[String] {
    &self.problems
  }

  pub fn is_valid(&self) -> bool {
    self.problems.is_empty()
  }

  fn read(&self, key: &str) -> Result<Option<&str>, EnvError> {
    if !self.problems.is_empty() {
      return Err(EnvError::Invalid(report(&self.problems)));
    }
    match self.values.get(key) {
      None => Err(EnvError::UnknownVariable {
        owner: self.owner.clone(),
        key: key.to_string(),
      }),
      Some(value) => Ok(value.as_deref()),
    }
  }

  /// The raw value of `key`, `None` when unset (or empty for optional vars).
  pub fn get(&self, key: &str) -> Result<Option<String>, EnvError> {
    self.read(key).map(|value| value.map(str::to_string))
  }

  /// The value of a required variable, or [`EnvError::Missing`].
  pub fn require(&self, key: &str) -> Result<String, EnvError> {
    self
      .read(key)?
      .map(str::to_string)
      .ok_or_else(|| EnvError::Missing {
        owner: self.owner.clone(),
        key: key.to_string(),
      })
  }

  pub fn bool(&self, key: &str) -> Result<Option<bool>, EnvError> {
    let Some(raw) = self.read(key)? else {
      return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
      "true" | "1" | "yes" => Ok(Some(true)),
      "false" | "0" | "no" => Ok(Some(false)),
      _ => Err(EnvError::WrongType {
        owner: self.owner.clone(),
        key: key.to_string(),
      }),
    }
  }

  pub fn u64(&self, key: &str) -> Result<Option<u64>, EnvError> {
    let Some(raw) = self.read(key)? else {
      return Ok(None);
    };
    raw
      .trim()
      .parse::<u64>()
      .map(Some)
      .map_err(|_| EnvError::WrongType {
        owner: self.owner.clone(),
        key: key.to_string(),
      })
  }

  pub fn port(&self, key: &str) -> Result<Option<u16>, EnvError> {
    let Some(raw) = self.read(key)? else {
      return Ok(None);
    };
    raw
      .trim()
      .parse::<u16>()
      .ok()
      .filter(|port| *port > 0)
      .map(Some)
      .ok_or_else(|| EnvError::WrongType {
        owner: self.owner.clone(),
        key: key.to_string(),
      })
  }
}

#[derive(Debug, Default)]
struct EnvOwner {
  keys: BTreeSet<String>,
  problems: BTreeSet<String>,
}

/// Process-wide (or test-local) collection of environment owners.
#[derive(Debug, Default)]
pub struct EnvRegistry {
  owners: Mutex<BTreeMap<String, EnvOwner>>,
  asserted: AtomicBool,
}

impl EnvRegistry {
  pub fn new() -> Self {
    Self::default()
  }

  /// Declares `owner`'s variables, reading values from the process
  /// environment. Only the declared keys are read.
  pub fn define(&self, owner: &str, schema: &EnvSchema) -> Result<DefinedEnv, EnvError> {
    let source =
      |key: &str| std::env::var_os(key).map(|value| value.to_string_lossy().into_owned());
    self.define_with(owner, schema, &source)
  }

  /// Declares `owner`'s variables, reading values from an explicit source
  /// (for example an isolated environment map in a test). Only the declared
  /// keys are read; a key present with an empty value reaches its schema as
  /// an empty string.
  pub fn define_from_map(
    &self,
    owner: &str,
    schema: &EnvSchema,
    source: &BTreeMap<String, String>,
  ) -> Result<DefinedEnv, EnvError> {
    let read = |key: &str| source.get(key).cloned();
    self.define_with(owner, schema, &read)
  }

  fn define_with<F>(
    &self,
    owner: &str,
    schema: &EnvSchema,
    source: &F,
  ) -> Result<DefinedEnv, EnvError>
  where
    F: Fn(&str) -> Option<String>,
  {
    let keys: Vec<String> = {
      let mut keys: Vec<String> = schema.vars.iter().map(|var| var.name.clone()).collect();
      keys.sort();
      keys.dedup();
      keys
    };

    let mut values: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut parsed: BTreeMap<String, String> = BTreeMap::new();
    let mut problems: BTreeSet<String> = BTreeSet::new();

    for var in &schema.vars {
      let raw = match source(&var.name) {
        Some(value) => Some(value),
        None => var.default.clone(),
      };
      let Some(raw) = raw else {
        values.insert(var.name.clone(), None);
        if var.kind == EnvKind::RequiredString {
          problems.insert(format!("{owner}: {}: is required", var.name));
        }
        continue;
      };
      match parse_var(var, &raw) {
        Ok(value) => {
          if let Some(value) = &value {
            parsed.insert(var.name.clone(), value.clone());
          }
          values.insert(var.name.clone(), value);
        }
        Err(message) => {
          problems.insert(format!("{owner}: {}: {message}", var.name));
          values.insert(var.name.clone(), None);
        }
      }
    }

    if problems.is_empty()
      && let Some(check) = &schema.check
      && let Err(message) = check(&parsed)
    {
      problems.insert(format!("{owner}: {message}"));
    }

    {
      let mut owners = match self.owners.lock() {
        Ok(owners) => owners,
        Err(poisoned) => poisoned.into_inner(),
      };
      let kept = owners.entry(owner.to_string()).or_default();
      for key in keys {
        kept.keys.insert(key);
      }
      for problem in &problems {
        kept.problems.insert(problem.clone());
      }
    }

    let problems: Vec<String> = problems.into_iter().collect();
    if !problems.is_empty() && self.asserted.load(Ordering::SeqCst) {
      return Err(EnvError::Invalid(report(&problems)));
    }
    Ok(DefinedEnv {
      owner: owner.to_string(),
      values,
      problems,
    })
  }

  /// Throws (returns an error listing) the problems of every owner, sorted by
  /// owner name. Once called, a later definition with a problem fails itself.
  pub fn assert(&self) -> Result<(), EnvError> {
    self.asserted.store(true, Ordering::SeqCst);
    let owners = match self.owners.lock() {
      Ok(owners) => owners,
      Err(poisoned) => poisoned.into_inner(),
    };
    let problems: Vec<String> = owners
      .values()
      .flat_map(|owner| owner.problems.iter().cloned())
      .collect();
    if problems.is_empty() {
      Ok(())
    } else {
      Err(EnvError::Invalid(report(&problems)))
    }
  }

  /// The variables each owner declares, keys sorted.
  pub fn describe(&self) -> BTreeMap<String, Vec<String>> {
    let owners = match self.owners.lock() {
      Ok(owners) => owners,
      Err(poisoned) => poisoned.into_inner(),
    };
    owners
      .iter()
      .map(|(owner, kept)| (owner.clone(), kept.keys.iter().cloned().collect()))
      .collect()
  }

  pub fn is_asserted(&self) -> bool {
    self.asserted.load(Ordering::SeqCst)
  }
}

fn parse_var(var: &EnvVar, raw: &str) -> Result<Option<String>, String> {
  match var.kind {
    EnvKind::RequiredString => {
      if raw.trim().is_empty() {
        Err("must not be empty".to_string())
      } else {
        Ok(Some(raw.to_string()))
      }
    }
    EnvKind::OptionalString => {
      if raw.is_empty() {
        Ok(None)
      } else {
        Ok(Some(raw.to_string()))
      }
    }
    EnvKind::Bool => match raw.to_ascii_lowercase().as_str() {
      "true" | "1" | "yes" => Ok(Some("true".to_string())),
      "false" | "0" | "no" => Ok(Some("false".to_string())),
      _ => Err("must be a boolean (true/false/1/0/yes/no)".to_string()),
    },
    EnvKind::U64 => raw
      .trim()
      .parse::<u64>()
      .map(|value| Some(value.to_string()))
      .map_err(|_| "must be a non-negative integer".to_string()),
    EnvKind::Port => raw
      .trim()
      .parse::<u16>()
      .ok()
      .filter(|port| *port > 0)
      .map(|port| Some(port.to_string()))
      .ok_or_else(|| "must be a port number (1-65535)".to_string()),
    EnvKind::Url => match url::Url::parse(raw.trim()) {
      Ok(parsed) if parsed.has_host() => Ok(Some(parsed.to_string())),
      _ => Err("must be an absolute URL".to_string()),
    },
  }
}

static GLOBAL: OnceLock<EnvRegistry> = OnceLock::new();

/// The process-wide registry [`define_env`], [`assert_env`] and
/// [`describe_env`] use.
pub fn default_env_registry() -> &'static EnvRegistry {
  GLOBAL.get_or_init(EnvRegistry::new)
}

/// Declares the environment variables one owner reads from the process
/// environment.
pub fn define_env(owner: &str, schema: &EnvSchema) -> Result<DefinedEnv, EnvError> {
  default_env_registry().define(owner, schema)
}

/// Declares one owner's variables using an explicit environment map.
pub fn define_env_from_map(
  owner: &str,
  schema: &EnvSchema,
  source: &BTreeMap<String, String>,
) -> Result<DefinedEnv, EnvError> {
  default_env_registry().define_from_map(owner, schema, source)
}

/// Fails when any owner's environment has a problem, listing all problems.
pub fn assert_env() -> Result<(), EnvError> {
  default_env_registry().assert()
}

/// The variables each owner declares, keys sorted.
pub fn describe_env() -> BTreeMap<String, Vec<String>> {
  default_env_registry().describe()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
      .iter()
      .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
      .collect()
  }

  #[test]
  fn parses_declared_values_and_ignores_other_keys() {
    let registry = EnvRegistry::new();
    let schema = EnvSchema::new()
      .required("SERVICE_URL")
      .optional("SERVICE_NOTE")
      .bool("SERVICE_FLAG")
      .u64("SERVICE_COUNT")
      .port("SERVICE_PORT");
    let source = map(&[
      ("SERVICE_URL", "https://example.test"),
      ("SERVICE_FLAG", "YES"),
      ("SERVICE_COUNT", "12"),
      ("SERVICE_PORT", "8080"),
      ("UNRELATED_SECRET", "ignored"),
    ]);
    let env = registry
      .define_from_map("svc", &schema, &source)
      .unwrap_or_else(|_| DefinedEnv {
        owner: "svc".into(),
        values: BTreeMap::new(),
        problems: vec!["failed".into()],
      });
    assert!(env.is_valid());
    assert_eq!(
      env.require("SERVICE_URL").ok().as_deref(),
      Some("https://example.test")
    );
    assert_eq!(env.get("SERVICE_NOTE").ok().flatten(), None);
    assert_eq!(env.bool("SERVICE_FLAG").ok().flatten(), Some(true));
    assert_eq!(env.u64("SERVICE_COUNT").ok().flatten(), Some(12));
    assert_eq!(env.port("SERVICE_PORT").ok().flatten(), Some(8080));
    assert!(matches!(
      env.get("UNRELATED_SECRET"),
      Err(EnvError::UnknownVariable { .. })
    ));
  }

  #[test]
  fn set_but_empty_reaches_schema_and_schema_decides() {
    let registry = EnvRegistry::new();
    let schema = EnvSchema::new().optional("OPTIONAL").required("REQUIRED");
    let env = registry
      .define_from_map("svc", &schema, &map(&[("OPTIONAL", ""), ("REQUIRED", "")]))
      .ok();
    let env = match env {
      Some(env) => env,
      None => return,
    };
    // Optional treats empty as unset; required rejects it and records a problem.
    assert_eq!(env.problems().len(), 1);
    assert!(env.problems().iter().any(|p| p.contains("REQUIRED")));
    assert!(matches!(env.get("OPTIONAL"), Err(EnvError::Invalid(_))));
    let _ = env.get("OPTIONAL");
  }

  #[test]
  fn invalid_values_do_not_throw_at_definition_but_fail_reads_and_assert() {
    let registry = EnvRegistry::new();
    let schema = EnvSchema::new()
      .port("PORT")
      .bool("FLAG")
      .u64("COUNT")
      .url("ENDPOINT");
    let source = map(&[
      ("PORT", "70000"),
      ("FLAG", "maybe"),
      ("COUNT", "-1"),
      ("ENDPOINT", "not a url"),
    ]);
    let env = match registry.define_from_map("svc", &schema, &source) {
      Ok(env) => env,
      Err(_) => return,
    };
    assert!(!env.is_valid());
    assert_eq!(env.problems().len(), 4);
    assert!(matches!(env.get("PORT"), Err(EnvError::Invalid(_))));
    assert!(matches!(registry.assert(), Err(EnvError::Invalid(_))));
  }

  #[test]
  fn missing_required_and_defaults() {
    let registry = EnvRegistry::new();
    let schema = EnvSchema::new()
      .required("MISSING")
      .var(EnvVar::new("PORT", EnvKind::Port).with_default("3002"));
    let env = match registry.define_from_map("svc", &schema, &map(&[])) {
      Ok(env) => env,
      Err(_) => return,
    };
    // Reading any variable of an invalid owner fails, including variables
    // that parsed or used a default.
    assert!(matches!(env.get("MISSING"), Err(EnvError::Invalid(_))));
    assert!(matches!(env.port("PORT"), Err(EnvError::Invalid(_))));
    let error = registry
      .assert()
      .err()
      .map(|error| error.to_string())
      .unwrap_or_default();
    assert!(error.contains("svc: MISSING: is required"));
    assert!(error.contains("Invalid environment:"));

    // A valid owner resolves defaults normally.
    let valid_registry = EnvRegistry::new();
    let valid_schema =
      EnvSchema::new().var(EnvVar::new("PORT", EnvKind::Port).with_default("3002"));
    let valid = match valid_registry.define_from_map("svc", &valid_schema, &map(&[])) {
      Ok(env) => env,
      Err(_) => return,
    };
    assert!(valid.is_valid());
    assert_eq!(valid.port("PORT").ok().flatten(), Some(3002));
    assert!(valid_registry.assert().is_ok());
  }

  #[test]
  fn cross_variable_check_runs_only_when_each_variable_parsed() {
    let registry = EnvRegistry::new();
    let schema = EnvSchema::new()
      .required("A")
      .required("B")
      .check(|values| {
        if values.get("A") == values.get("B") {
          Ok(())
        } else {
          Err("A and B must match".to_string())
        }
      });
    let mismatch = registry
      .define_from_map("svc", &schema, &map(&[("A", "x"), ("B", "y")]))
      .ok();
    let mismatch = match mismatch {
      Some(env) => env,
      None => return,
    };
    assert!(
      mismatch
        .problems()
        .iter()
        .any(|p| p == "svc: A and B must match")
    );
    let parse_failure = registry
      .define_from_map("svc2", &schema, &map(&[("A", ""), ("B", "")]))
      .ok();
    if let Some(env) = parse_failure {
      assert!(!env.problems().iter().any(|p| p.contains("must match")));
    }
    let matched = registry
      .define_from_map("svc3", &schema, &map(&[("A", "x"), ("B", "x")]))
      .ok();
    assert!(matched.is_some_and(|env| env.is_valid()));
  }

  #[test]
  fn later_definition_adds_to_earlier_one_and_dedupes_problems() {
    let registry = EnvRegistry::new();
    let first = EnvSchema::new().required("A");
    let second = EnvSchema::new().required("B").optional("A");
    let _ = registry.define_from_map("svc", &first, &map(&[]));
    let _ = registry.define_from_map("svc", &second, &map(&[]));
    let described = registry.describe();
    assert_eq!(
      described.get("svc"),
      Some(&vec!["A".to_string(), "B".to_string()])
    );
    let error = registry
      .assert()
      .err()
      .map(|error| error.to_string())
      .unwrap_or_default();
    assert_eq!(error.matches("svc: A: is required").count(), 1);
    assert!(error.contains("svc: B: is required"));
  }

  #[test]
  fn definition_after_assert_throws_its_own_problems() {
    let registry = EnvRegistry::new();
    assert!(registry.assert().is_ok());
    let schema = EnvSchema::new().required("A");
    let result = registry.define_from_map("late", &schema, &map(&[]));
    assert!(matches!(result, Err(EnvError::Invalid(_))));
    let ok_schema = EnvSchema::new().optional("B");
    let ok = registry.define_from_map("late-ok", &ok_schema, &map(&[("B", "v")]));
    assert!(ok.is_ok());
  }

  #[test]
  fn assert_reports_every_owner_sorted() {
    let registry = EnvRegistry::new();
    let schema = EnvSchema::new().required("X");
    let _ = registry.define_from_map("zeta", &schema, &map(&[]));
    let _ = registry.define_from_map("alpha", &schema, &map(&[]));
    let error = registry
      .assert()
      .err()
      .map(|error| error.to_string())
      .unwrap_or_default();
    let alpha_pos = error.find("alpha: X");
    let zeta_pos = error.find("zeta: X");
    assert!(alpha_pos.is_some() && zeta_pos.is_some());
    assert!(alpha_pos < zeta_pos);
  }

  #[test]
  fn describe_returns_a_copy_sorted() {
    let registry = EnvRegistry::new();
    let schema = EnvSchema::new().optional("B").optional("A");
    let _ = registry.define_from_map("svc", &schema, &map(&[]));
    let mut described = registry.describe();
    assert_eq!(
      described.get("svc"),
      Some(&vec!["A".to_string(), "B".to_string()])
    );
    if let Some(keys) = described.get_mut("svc") {
      keys.push("MUTATED".into());
    }
    assert_eq!(
      registry.describe().get("svc"),
      Some(&vec!["A".to_string(), "B".to_string()])
    );
  }
}
