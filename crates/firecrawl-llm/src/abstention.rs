//! Optional scalar abstention for strict JSON output, ported from
//! `apps/api/src/scraper/scrapeURL/transformers/optionalScalarAbstention.ts`.
//!
//! Strict structured outputs force every property into `required`, so a model
//! cannot omit an optional scalar it does not know. In `enforce` mode the
//! eligible top-level optional non-nullable scalar fields are widened to
//! accept `null` on the wire and synthetic nulls are stripped from the
//! result (missing field); caller-declared nulls, `0`, `false`, `""` and
//! required fields are preserved. In `shadow` mode the served baseline call
//! is untouched and an eligible, sampled detached candidate call runs with
//! the widened schema, logging shape-only telemetry. Shadow eligibility is a
//! fail-closed per-request gate (ZDR, Safe Mode/lockdown, restricted data
//! policy, negotiated team flags, unresolved org/DB-auth requests).
//!
//! Nested optional scalars, implicit bare maps, recursive/`$ref` schemas,
//! root arrays, enums/consts/unions/nullable declarations and booleans are
//! never eligible, matching the original's explicit top-level scalar scope.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value};

/// `JsonOptionalAbstentionMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonOptionalAbstentionMode {
  Off,
  Shadow,
  Enforce,
}

impl JsonOptionalAbstentionMode {
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Off => "off",
      Self::Shadow => "shadow",
      Self::Enforce => "enforce",
    }
  }
}

/// `DEFAULT_JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO`.
pub const DEFAULT_JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO: f64 = 0.01;

/// `getJsonOptionalAbstentionMode` parsed from a raw environment value.
pub fn parse_json_optional_abstention_mode(raw: Option<&str>) -> JsonOptionalAbstentionMode {
  match raw
    .map(|value| value.trim().to_ascii_lowercase())
    .as_deref()
  {
    Some("off") => JsonOptionalAbstentionMode::Off,
    Some("shadow") => JsonOptionalAbstentionMode::Shadow,
    Some("enforce") => JsonOptionalAbstentionMode::Enforce,
    _ => JsonOptionalAbstentionMode::Off,
  }
}

/// `getJsonOptionalAbstentionMode` from `JSON_OPTIONAL_ABSTENTION_MODE`.
pub fn get_json_optional_abstention_mode() -> JsonOptionalAbstentionMode {
  let raw = std::env::var("JSON_OPTIONAL_ABSTENTION_MODE").ok();
  parse_json_optional_abstention_mode(raw.as_deref())
}

/// `getJsonOptionalAbstentionShadowSampleRatio` parsed from a raw value:
/// default 0.01, non-finite/invalid -> default, clamped to `[0, 1]`.
pub fn parse_json_optional_abstention_shadow_sample_ratio(raw: Option<&str>) -> f64 {
  let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
    return DEFAULT_JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO;
  };
  let Ok(parsed) = raw.parse::<f64>() else {
    return DEFAULT_JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO;
  };
  if !parsed.is_finite() {
    return DEFAULT_JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO;
  }
  if parsed <= 0.0 {
    return 0.0;
  }
  if parsed >= 1.0 {
    return 1.0;
  }
  parsed
}

/// `getJsonOptionalAbstentionShadowSampleRatio` from
/// `JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO`.
pub fn get_json_optional_abstention_shadow_sample_ratio() -> f64 {
  let raw = std::env::var("JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO").ok();
  parse_json_optional_abstention_shadow_sample_ratio(raw.as_deref())
}

/// `PreparedOptionalScalarSchema`.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedOptionalScalarSchema {
  pub wire_schema: Value,
  pub eligible_fields: Vec<String>,
}

fn is_json_object(value: Option<&Value>) -> bool {
  matches!(value, Some(Value::Object(_)))
}

/// `hasSchemaReferences`: any `$ref`, `$defs` or `definitions` key anywhere
/// in the schema tree (property names under `properties` are not schema
/// nodes and do not count).
fn has_schema_references(node: &Value) -> bool {
  match node {
    Value::Object(map) => {
      if map.contains_key("$ref") || map.contains_key("$defs") || map.contains_key("definitions") {
        return true;
      }
      if let Some(Value::Object(properties)) = map.get("properties")
        && properties.values().any(has_schema_references)
      {
        return true;
      }
      if let Some(items) = map.get("items") {
        match items {
          Value::Array(entries) => {
            if entries.iter().any(has_schema_references) {
              return true;
            }
          }
          other if has_schema_references(other) => return true,
          _ => {}
        }
      }
      for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(branches)) = map.get(key)
          && branches.iter().any(has_schema_references)
        {
          return true;
        }
      }
      if let Some(not) = map.get("not")
        && has_schema_references(not)
      {
        return true;
      }
      if let Some(additional) = map.get("additionalProperties")
        && has_schema_references(additional)
      {
        return true;
      }
      false
    }
    Value::Array(items) => items.iter().any(has_schema_references),
    _ => false,
  }
}

/// `isExplicitTypelessRootObject`: a typeless root is an explicit object
/// schema only when every key is one of the allowed root schema keywords.
fn is_explicit_typeless_root_object(node: &Map<String, Value>) -> bool {
  let Some(Value::Object(properties)) = node.get("properties") else {
    return false;
  };
  if properties.get("type").and_then(Value::as_str).is_some() {
    return false;
  }
  node.iter().all(|(key, value)| match key.as_str() {
    "$schema" | "$id" | "$comment" | "title" | "description" => value.is_string(),
    "required" => value.is_array(),
    "additionalProperties" => value.is_boolean(),
    "properties" => value.is_object(),
    _ => false,
  })
}

fn get_eligible_wire_scalar_type(prop_schema: &Value) -> Option<Vec<Value>> {
  let map = prop_schema.as_object()?;
  for blocked in [
    "$ref",
    "enum",
    "const",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "properties",
    "items",
  ] {
    if map.contains_key(blocked) {
      return None;
    }
  }
  if map.get("nullable").and_then(Value::as_bool) == Some(true) {
    return None;
  }

  const ELIGIBLE_SCALAR_TYPES: [&str; 3] = ["string", "number", "integer"];
  let raw_type = map.get("type")?;
  match raw_type {
    Value::String(single) => {
      let lower = single.to_ascii_lowercase();
      ELIGIBLE_SCALAR_TYPES
        .contains(&lower.as_str())
        .then(|| vec![Value::String(lower), Value::String("null".to_string())])
    }
    Value::Array(entries) if !entries.is_empty() => {
      let mut normalized: Vec<String> = Vec::new();
      for entry in entries {
        let Some(text) = entry.as_str() else {
          return None;
        };
        let lower = text.to_ascii_lowercase();
        if !ELIGIBLE_SCALAR_TYPES.contains(&lower.as_str()) {
          return None;
        }
        if !normalized.contains(&lower) {
          normalized.push(lower);
        }
      }
      normalized.push("null".to_string());
      Some(normalized.into_iter().map(Value::String).collect())
    }
    _ => None,
  }
}

/// `prepareOptionalScalarAbstentionSchema`: identifies explicit top-level
/// optional non-nullable scalar fields before strict structured-output
/// normalization forces every property into `required`, and returns a cloned
/// wire schema that allows null for only those fields. The caller schema is
/// not mutated.
pub fn prepare_optional_scalar_abstention_schema(
  schema: Option<&Value>,
) -> Option<PreparedOptionalScalarSchema> {
  let schema = schema?;
  if schema.is_null() {
    return None;
  }
  let root = schema.as_object()?;

  if ["anyOf", "oneOf", "allOf", "not"]
    .iter()
    .any(|key| root.contains_key(*key))
    || has_schema_references(schema)
  {
    return None;
  }

  let is_explicit_object = match root.get("type") {
    Some(Value::String(kind)) => {
      kind.eq_ignore_ascii_case("object") && is_json_object(root.get("properties"))
    }
    None => is_explicit_typeless_root_object(root),
    _ => false,
  };
  if !is_explicit_object {
    return None;
  }
  let Some(Value::Object(properties)) = root.get("properties") else {
    return None;
  };

  let required: Vec<&str> = root
    .get("required")
    .and_then(Value::as_array)
    .map(|entries| {
      entries
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<&str>>()
    })
    .unwrap_or_default();

  let mut eligible_fields: Vec<String> = Vec::new();
  let mut wire_properties = Map::new();
  for (key, prop_value) in properties {
    if required.contains(&key.as_str()) {
      wire_properties.insert(key.clone(), prop_value.clone());
      continue;
    }
    match get_eligible_wire_scalar_type(prop_value) {
      Some(wire_type) => {
        eligible_fields.push(key.clone());
        let mut widened = prop_value.as_object().cloned().unwrap_or_default();
        widened.insert("type".into(), Value::Array(wire_type));
        wire_properties.insert(key.clone(), Value::Object(widened));
      }
      None => {
        wire_properties.insert(key.clone(), prop_value.clone());
      }
    }
  }
  if eligible_fields.is_empty() {
    return None;
  }

  let mut wire_schema = root.clone();
  wire_schema.insert("properties".into(), Value::Object(wire_properties));
  Some(PreparedOptionalScalarSchema {
    wire_schema: Value::Object(wire_schema),
    eligible_fields,
  })
}

/// `stripSyntheticOptionalScalarNulls`: strips top-level null values only
/// for fields that were synthetically made nullable on the wire, preserving
/// caller-declared nulls, `0`, `false`, `""` and required fields untouched.
pub fn strip_synthetic_optional_scalar_nulls(data: Value, eligible_fields: &[String]) -> Value {
  if eligible_fields.is_empty() {
    return data;
  }
  let Value::Object(mut map) = data else {
    return data;
  };
  for key in eligible_fields {
    if map.get(key).is_some_and(Value::is_null) {
      map.remove(key);
    }
  }
  Value::Object(map)
}

/// `OptionalScalarShadowTelemetry`: shape-only counts, no values/URLs/prompts.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionalScalarShadowTelemetry {
  pub canonical_log: String,
  pub mode: String,
  pub eligible_optional_scalars: usize,
  pub baseline_filled: usize,
  pub candidate_omitted_nulls: usize,
  pub baseline_zeros_became_null: usize,
  pub candidate_error: bool,
  pub shadow_ms: f64,
}

/// `buildOptionalScalarShadowTelemetry`.
pub fn build_optional_scalar_shadow_telemetry(
  eligible_fields: &[String],
  baseline: Option<&Value>,
  candidate: Option<&Value>,
  candidate_error: bool,
  shadow_ms: f64,
) -> OptionalScalarShadowTelemetry {
  let baseline_obj = baseline.and_then(Value::as_object);
  let candidate_obj = if candidate_error {
    None
  } else {
    candidate.and_then(Value::as_object)
  };
  let effective_candidate_error = candidate_error || candidate_obj.is_none();

  let mut baseline_filled = 0usize;
  let mut candidate_omitted_nulls = 0usize;
  let mut baseline_zeros_became_null = 0usize;

  for key in eligible_fields {
    let baseline_val = baseline_obj.and_then(|object| object.get(key));
    if baseline_val.is_some_and(|value| !value.is_null()) {
      baseline_filled = baseline_filled.saturating_add(1);
    }
    if let Some(candidate_map) = candidate_obj
      && candidate_map.get(key).is_some_and(Value::is_null)
    {
      candidate_omitted_nulls = candidate_omitted_nulls.saturating_add(1);
      if baseline_val
        .and_then(Value::as_f64)
        .is_some_and(|value| value == 0.0)
      {
        baseline_zeros_became_null = baseline_zeros_became_null.saturating_add(1);
      }
    }
  }

  OptionalScalarShadowTelemetry {
    canonical_log: "json_optional_abstention_shadow".to_string(),
    mode: "shadow".to_string(),
    eligible_optional_scalars: eligible_fields.len(),
    baseline_filled,
    candidate_omitted_nulls,
    baseline_zeros_became_null,
    candidate_error: effective_candidate_error,
    shadow_ms,
  }
}

/// Per-request inputs of the fail-closed shadow eligibility gate. Mirrors
/// the fields `isOptionalScalarAbstentionShadowEligible` reads from
/// `options`, `internalOptions`, `ctx` and the active ZDR context.
#[derive(Debug, Clone, Default)]
pub struct OptionalScalarShadowEligibilityInput<'a> {
  pub options: Option<&'a Value>,
  pub zero_data_retention: bool,
  pub safe_mode: Option<&'a Value>,
  pub team_flags: Option<&'a Value>,
  pub org_id: Option<&'a str>,
  pub plan_class: Option<&'a Value>,
  pub ctx: Option<&'a Value>,
  pub is_zero_data_retention_active: bool,
}

fn has_non_null(value: Option<&Value>) -> bool {
  value.is_some_and(|value| !value.is_null())
}

fn is_disallowed_plan_class(value: Option<&Value>) -> bool {
  match value {
    None | Some(Value::Null) => false,
    Some(Value::String(plan)) => plan != "free" && plan != "self_serve",
    Some(_) => true,
  }
}

fn has_data_source_access_terms(value: Option<&Value>) -> bool {
  match value {
    None | Some(Value::Null) => false,
    Some(Value::Object(map)) => !map.is_empty(),
    Some(_) => true,
  }
}

fn valid_optional_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, ()> {
  match map.get(key) {
    None => Ok(None),
    Some(Value::Bool(value)) => Ok(Some(*value)),
    Some(_) => Err(()),
  }
}

fn valid_optional_string<'a>(
  map: &'a Map<String, Value>,
  key: &str,
) -> Result<Option<&'a str>, ()> {
  match map.get(key) {
    None => Ok(None),
    Some(Value::String(value)) => Ok(Some(value.as_str())),
    Some(_) => Err(()),
  }
}

fn is_restricted_retention(value: Option<&Value>) -> Result<bool, ()> {
  let Some(value) = value else {
    return Ok(false);
  };
  if value.is_null() {
    return Ok(false);
  }
  let Some(map) = value.as_object() else {
    return Err(());
  };
  let lockdown = valid_optional_bool(map, "lockdown")?;
  let scrape = valid_optional_string(map, "scrape")?;
  let search = valid_optional_string(map, "search")?;
  let alexandria = valid_optional_string(map, "alexandria")?;
  Ok(
    lockdown == Some(true)
      || scrape.is_some_and(|value| value != "disabled")
      || search.is_some_and(|value| value != "disabled")
      || alexandria.is_some_and(|value| value != "disabled"),
  )
}

/// `isRestrictedDataPolicy`: malformed policies fail closed.
fn is_restricted_data_policy(value: Option<&Value>) -> bool {
  let Some(value) = value.filter(|value| !value.is_null()) else {
    return false;
  };
  let Some(map) = value.as_object() else {
    return true;
  };
  let parsed = (|| -> Result<bool, ()> {
    let region = valid_optional_string(map, "region")?;
    let dpa = valid_optional_bool(map, "dpaRestricted")?;
    let training = valid_optional_bool(map, "trainingRestricted")?;
    let processing = valid_optional_bool(map, "processingRestricted")?;
    let reserved = valid_optional_bool(map, "reservedCapacity")?;
    let safe_mode = valid_optional_bool(map, "safeMode")?;
    let ai_disabled = valid_optional_bool(map, "aiFeaturesDisabled")?;
    let retention_restricted = is_restricted_retention(map.get("retention"))?;
    Ok(
      dpa == Some(true)
        || training == Some(true)
        || processing == Some(true)
        || reserved == Some(true)
        || safe_mode == Some(true)
        || ai_disabled == Some(true)
        || has_non_null(map.get("dataRetentionDays"))
        || has_non_null(map.get("allowedVendors"))
        || has_non_null(map.get("allowedSubprocessors"))
        || region.is_some_and(|region| region != "any")
        || retention_restricted,
    )
  })();
  parsed.unwrap_or(true)
}

fn safe_mode_config_lockdown(value: Option<&Value>) -> Result<bool, ()> {
  let Some(value) = value else {
    return Ok(false);
  };
  if value.is_null() {
    return Ok(false);
  }
  let Some(map) = value.as_object() else {
    return Err(());
  };
  Ok(valid_optional_bool(map, "lockdown")? == Some(true))
}

/// `isRestrictedTeamFlags`: malformed flags fail closed.
fn is_restricted_team_flags(value: Option<&Value>) -> bool {
  let Some(value) = value.filter(|value| !value.is_null()) else {
    return false;
  };
  let Some(map) = value.as_object() else {
    return true;
  };
  let parsed = (|| -> Result<bool, ()> {
    let force_zdr = valid_optional_bool(map, "forceZDR")?;
    let allow_zdr = valid_optional_bool(map, "allowZDR")?;
    let scrape_zdr = valid_optional_string(map, "scrapeZDR")?;
    let search_zdr = valid_optional_string(map, "searchZDR")?;
    let alexandria_zdr = valid_optional_string(map, "alexandriaZDR")?;
    let dpa = valid_optional_bool(map, "dpaRestricted")?;
    let training = valid_optional_bool(map, "trainingRestricted")?;
    let processing = valid_optional_bool(map, "processingRestricted")?;
    let us_only = valid_optional_bool(map, "usOnly")?;
    let disable_ai = valid_optional_bool(map, "disableAiFeatures")?;
    let reserved = valid_optional_bool(map, "reservedCapacity")?;
    let safe_mode = valid_optional_bool(map, "safeMode")?;
    let signed_contract = valid_optional_bool(map, "signedContract")?;
    let lockdown = safe_mode_config_lockdown(map.get("safeModeConfig"))?;
    Ok(
      force_zdr == Some(true)
        || allow_zdr == Some(true)
        || scrape_zdr.is_some_and(|value| value != "disabled")
        || search_zdr.is_some_and(|value| value != "disabled")
        || alexandria_zdr.is_some_and(|value| value != "disabled")
        || dpa == Some(true)
        || training == Some(true)
        || processing == Some(true)
        || us_only == Some(true)
        || disable_ai == Some(true)
        || has_non_null(map.get("trainingExcluded"))
        || reserved == Some(true)
        || safe_mode == Some(true)
        || lockdown
        || signed_contract == Some(true)
        || has_non_null(map.get("enterprisePilot"))
        || has_data_source_access_terms(map.get("organizationDataSourceAccess"))
        || has_non_null(map.get("dataRetentionDays"))
        || has_non_null(map.get("allowedSubprocessors")),
    )
  })();
  parsed.unwrap_or(true)
}

fn runtime_options_blocked(value: &Value) -> bool {
  let Some(map) = value.as_object() else {
    return true;
  };
  let lockdown = match valid_optional_bool(map, "lockdown") {
    Ok(value) => value == Some(true),
    Err(()) => true,
  };
  let safe_mode = map.get("safeMode");
  lockdown || safe_mode.is_some_and(|value| !value.is_null() && *value != Value::Bool(false))
}

/// The parsed runtime `ctx` fields the gate reads.
struct RuntimeCtx<'a> {
  zero_data_retention: Option<bool>,
  lockdown: Option<bool>,
  us_only: Option<bool>,
  plan_class: Option<&'a Value>,
  data_policy: Option<&'a Value>,
  flags: Option<&'a Value>,
  policy_present: bool,
  policy_safe_mode: Option<&'a Value>,
  policy_plan_class: Option<&'a Value>,
  policy_flags: Option<&'a Value>,
}

fn parse_runtime_ctx(value: &Value) -> Result<RuntimeCtx<'_>, ()> {
  let map = value.as_object().ok_or(())?;
  let zero_data_retention = valid_optional_bool(map, "zeroDataRetention")?;
  let lockdown = valid_optional_bool(map, "lockdown")?;
  let us_only = valid_optional_bool(map, "usOnly")?;
  let plan_class = map.get("plan_class");
  let data_policy = map.get("dataPolicy");
  let flags = map.get("flags");
  let mut policy_present = false;
  let mut policy_safe_mode = None;
  let mut policy_plan_class = None;
  let mut policy_flags = None;
  if let Some(policy) = map.get("policy")
    && !policy.is_null()
  {
    let policy_map = policy.as_object().ok_or(())?;
    policy_present = true;
    policy_safe_mode = policy_map.get("safeMode");
    policy_plan_class = policy_map.get("planClass");
    policy_flags = policy_map.get("flags");
  }
  Ok(RuntimeCtx {
    zero_data_retention,
    lockdown,
    us_only,
    plan_class,
    data_policy,
    flags,
    policy_present,
    policy_safe_mode,
    policy_plan_class,
    policy_flags,
  })
}

/// `isOptionalScalarAbstentionShadowEligible`: fail-closed eligibility gate
/// for detached optional-scalar shadow calls. Blocks ZDR, Safe Mode/lockdown,
/// restricted data policies, negotiated terms, and unresolved org/DB-auth
/// requests where team flags were omitted.
pub fn is_optional_scalar_abstention_shadow_eligible(
  input: &OptionalScalarShadowEligibilityInput<'_>,
  env: &BTreeMap<String, String>,
) -> bool {
  if input.is_zero_data_retention_active || input.zero_data_retention {
    return false;
  }
  if input
    .safe_mode
    .is_some_and(|value| !value.is_null() && *value != Value::Bool(false))
  {
    return false;
  }
  if let Some(options) = input.options
    && runtime_options_blocked(options)
  {
    return false;
  }
  if is_disallowed_plan_class(input.plan_class) {
    return false;
  }

  let mut runtime_ctx_flags: Option<&Value> = None;
  let mut runtime_policy_flags: Option<&Value> = None;
  if let Some(ctx) = input.ctx {
    let Ok(parsed) = parse_runtime_ctx(ctx) else {
      return false;
    };
    if parsed.zero_data_retention == Some(true)
      || parsed.lockdown == Some(true)
      || parsed.us_only == Some(true)
      || is_disallowed_plan_class(parsed.plan_class)
      || is_restricted_data_policy(parsed.data_policy)
    {
      return false;
    }
    if parsed.policy_present {
      if has_non_null(parsed.policy_safe_mode) || is_disallowed_plan_class(parsed.policy_plan_class)
      {
        return false;
      }
      runtime_policy_flags = parsed.policy_flags;
    }
    runtime_ctx_flags = parsed.flags;
  }

  let flag_sources = [input.team_flags, runtime_ctx_flags, runtime_policy_flags];
  let db_auth = env
    .get("USE_DB_AUTHENTICATION")
    .is_some_and(|value| value == "true");
  if flag_sources.iter().all(Option::is_none) && (input.org_id.is_some() || db_auth) {
    return false;
  }
  for flags in flag_sources {
    if is_restricted_team_flags(flags) {
      return false;
    }
  }
  true
}

/// Convenience wrapper reading `USE_DB_AUTHENTICATION` from the process env.
pub fn is_optional_scalar_abstention_shadow_eligible_from_env(
  input: &OptionalScalarShadowEligibilityInput<'_>,
) -> bool {
  let mut env = BTreeMap::new();
  if let Ok(value) = std::env::var("USE_DB_AUTHENTICATION") {
    env.insert("USE_DB_AUTHENTICATION".to_string(), value);
  }
  is_optional_scalar_abstention_shadow_eligible(input, &env)
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
      .iter()
      .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
      .collect()
  }

  #[test]
  fn mode_parses_case_insensitively_and_defaults_off() {
    assert_eq!(
      parse_json_optional_abstention_mode(None),
      JsonOptionalAbstentionMode::Off
    );
    assert_eq!(
      parse_json_optional_abstention_mode(Some("invalid")),
      JsonOptionalAbstentionMode::Off
    );
    assert_eq!(
      parse_json_optional_abstention_mode(Some("  SHADOW  ")),
      JsonOptionalAbstentionMode::Shadow
    );
    assert_eq!(
      parse_json_optional_abstention_mode(Some(" Enforce ")),
      JsonOptionalAbstentionMode::Enforce
    );
    assert_eq!(
      parse_json_optional_abstention_mode(Some("off")),
      JsonOptionalAbstentionMode::Off
    );
  }

  #[test]
  fn shadow_sample_ratio_defaults_clamps_and_rejects_non_finite() {
    let default = DEFAULT_JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO;
    assert_eq!(default, 0.01);
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(None),
      default
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("")),
      default
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("not-a-number")),
      default
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("Infinity")),
      default
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("NaN")),
      default
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("-0.5")),
      0.0
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("0")),
      0.0
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("0.25")),
      0.25
    );
    assert_eq!(
      parse_json_optional_abstention_shadow_sample_ratio(Some("2")),
      1.0
    );
  }

  #[test]
  fn prepare_records_only_top_level_optional_non_nullable_scalars() {
    let input = json!({
      "type": "object",
      "properties": {
        "name": { "type": "string" },
        "price": { "type": "number", "description": "Current offer price" },
        "quantity": { "type": "integer" },
        "inStock": { "type": "boolean" },
        "subtitle": { "type": "String" },
        "mixedScalar": { "type": ["string", "number"] },
        "declaredNullable": { "type": ["number", "null"] },
        "anyOfNullable": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
        "openApiNullable": { "type": "string", "nullable": true },
        "status": { "type": "string", "enum": ["open", "closed"] },
        "fixedTag": { "type": "string", "const": "v1" },
        "tags": { "type": "array", "items": { "type": "string" } },
        "nested": {
          "type": "object",
          "properties": { "optionalChild": { "type": "number" } }
        }
      },
      "required": ["name"]
    });
    let snapshot = input.clone();
    let prepared = prepare_optional_scalar_abstention_schema(Some(&input)).expect("prepared");
    assert_eq!(
      prepared.eligible_fields,
      vec!["price", "quantity", "subtitle", "mixedScalar"]
    );
    assert_eq!(
      prepared.wire_schema,
      json!({
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "price": { "type": ["number", "null"], "description": "Current offer price" },
          "quantity": { "type": ["integer", "null"] },
          "inStock": { "type": "boolean" },
          "subtitle": { "type": ["string", "null"] },
          "mixedScalar": { "type": ["string", "number", "null"] },
          "declaredNullable": { "type": ["number", "null"] },
          "anyOfNullable": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
          "openApiNullable": { "type": "string", "nullable": true },
          "status": { "type": "string", "enum": ["open", "closed"] },
          "fixedTag": { "type": "string", "const": "v1" },
          "tags": { "type": "array", "items": { "type": "string" } },
          "nested": {
            "type": "object",
            "properties": { "optionalChild": { "type": "number" } }
          }
        },
        "required": ["name"]
      })
    );
    // Caller schema must not be mutated.
    assert_eq!(input, snapshot);
    // Keyword/type rules only; required-coverage is enforced by strict normalization.
    assert_eq!(
      crate::schema::find_strict_schema_violation(Some(&prepared.wire_schema)),
      None
    );
  }

  #[test]
  fn prepare_handles_no_required_and_typeless_root_object_schemas() {
    let no_required = prepare_optional_scalar_abstention_schema(Some(&json!({
      "type": "object",
      "properties": { "price": { "type": "number" } }
    })))
    .expect("prepared");
    assert_eq!(no_required.eligible_fields, vec!["price"]);

    let typeless = json!({
      "title": "Product",
      "properties": {
        "name": { "type": "string" },
        "price": { "type": "number" }
      },
      "required": ["name"]
    });
    let prepared = prepare_optional_scalar_abstention_schema(Some(&typeless)).expect("prepared");
    assert_eq!(prepared.eligible_fields, vec!["price"]);
    assert_eq!(
      crate::schema::find_strict_schema_violation(Some(&prepared.wire_schema)),
      None
    );
  }

  #[test]
  fn prepare_excludes_references_implicit_maps_arrays_and_zero_eligible() {
    for schema in [
      json!({
        "type": "object",
        "properties": {
          "price": { "type": "number" },
          "node": { "$ref": "#/$defs/node" }
        },
        "$defs": { "node": { "type": "object", "properties": { "label": { "type": "string" } } } }
      }),
      json!({
        "type": "object",
        "properties": { "price": { "type": "number" } },
        "definitions": { "item": { "type": "string" } }
      }),
      json!({
        "name": { "type": "string" },
        "price": { "type": "number" }
      }),
      json!({
        "title": { "type": "string" },
        "properties": { "type": "array", "items": { "type": "string" } }
      }),
      json!({
        "type": "array",
        "items": { "type": "object", "properties": { "price": { "type": "number" } } }
      }),
      json!({
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "notes": { "type": ["string", "null"] },
          "tags": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["name"]
      }),
      json!(null),
    ] {
      assert!(
        prepare_optional_scalar_abstention_schema(Some(&schema)).is_none(),
        "unexpectedly prepared: {schema}"
      );
    }
    assert!(prepare_optional_scalar_abstention_schema(None).is_none());
  }

  #[test]
  fn property_named_definitions_is_not_misclassified_as_a_schema_keyword() {
    let prepared = prepare_optional_scalar_abstention_schema(Some(&json!({
      "type": "object",
      "properties": {
        "word": { "type": "string" },
        "pronunciation": { "type": "string" },
        "definitions": { "type": "array", "items": { "type": "string" } }
      },
      "required": ["word"]
    })))
    .expect("prepared");
    assert_eq!(prepared.eligible_fields, vec!["pronunciation"]);
  }

  #[test]
  fn booleans_and_boolean_mixed_types_are_not_eligible() {
    assert!(
      prepare_optional_scalar_abstention_schema(Some(&json!({
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "inStock": { "type": "boolean" },
          "flagOrText": { "type": ["boolean", "string"] }
        },
        "required": ["name"]
      })))
      .is_none()
    );
  }

  #[test]
  fn strip_removes_only_synthetic_nulls_and_preserves_values_and_nested_nulls() {
    let raw = json!({
      "name": "Widget",
      "price": null,
      "discount": 0,
      "inStock": false,
      "subtitle": "",
      "declaredNullable": null,
      "status": "open",
      "tags": ["sale"],
      "nested": { "child": null }
    });
    let keys = vec![
      "price".to_string(),
      "discount".to_string(),
      "subtitle".to_string(),
    ];
    let stripped = strip_synthetic_optional_scalar_nulls(raw.clone(), &keys);
    assert_eq!(
      stripped,
      json!({
        "name": "Widget",
        "discount": 0,
        "inStock": false,
        "subtitle": "",
        "declaredNullable": null,
        "status": "open",
        "tags": ["sale"],
        "nested": { "child": null }
      })
    );
    assert_eq!(
      stripped.as_object().map(|map| map.contains_key("price")),
      Some(false)
    );
    assert!(raw.get("price").is_some_and(Value::is_null));
  }

  #[test]
  fn strip_handles_all_synthetic_nulls_and_non_objects() {
    let keys = vec!["price".to_string(), "subtitle".to_string()];
    assert_eq!(
      strip_synthetic_optional_scalar_nulls(json!({"price": null, "subtitle": null}), &keys),
      json!({})
    );
    assert_eq!(
      strip_synthetic_optional_scalar_nulls(json!([1, 2]), &keys),
      json!([1, 2])
    );
    assert_eq!(
      strip_synthetic_optional_scalar_nulls(Value::Null, &keys),
      Value::Null
    );
    assert_eq!(
      strip_synthetic_optional_scalar_nulls(json!({"price": null}), &[]),
      json!({"price": null})
    );
  }

  #[test]
  fn shadow_telemetry_counts_baseline_zeros_becoming_null() {
    let fields: Vec<String> = ["price", "shipping", "subtitle"]
      .iter()
      .map(|key| (*key).to_string())
      .collect();
    let baseline = json!({
      "name": "Widget",
      "price": 0,
      "shipping": 0,
      "subtitle": "guessed",
      "inStock": false
    });
    let candidate = json!({
      "name": "Widget",
      "price": null,
      "shipping": 0,
      "subtitle": null,
      "inStock": false
    });
    let telemetry = build_optional_scalar_shadow_telemetry(
      &fields,
      Some(&baseline),
      Some(&candidate),
      false,
      42.5,
    );
    assert_eq!(
      telemetry,
      OptionalScalarShadowTelemetry {
        canonical_log: "json_optional_abstention_shadow".to_string(),
        mode: "shadow".to_string(),
        eligible_optional_scalars: 3,
        baseline_filled: 3,
        candidate_omitted_nulls: 2,
        baseline_zeros_became_null: 1,
        candidate_error: false,
        shadow_ms: 42.5,
      }
    );
    let serialized = serde_json::to_value(&telemetry).unwrap_or(Value::Null);
    assert_eq!(
      serialized.get("canonicalLog"),
      Some(&json!("json_optional_abstention_shadow"))
    );
    assert_eq!(serialized.get("baselineZerosBecameNull"), Some(&json!(1)));
    assert_eq!(serialized.get("shadowMs"), Some(&json!(42.5)));
  }

  #[test]
  fn shadow_telemetry_zeros_deltas_and_flags_error_on_candidate_failure() {
    let fields = vec!["price".to_string(), "subtitle".to_string()];
    let baseline = json!({"price": 0, "subtitle": "placeholder"});
    let telemetry =
      build_optional_scalar_shadow_telemetry(&fields, Some(&baseline), None, true, 12.3);
    assert_eq!(
      telemetry,
      OptionalScalarShadowTelemetry {
        canonical_log: "json_optional_abstention_shadow".to_string(),
        mode: "shadow".to_string(),
        eligible_optional_scalars: 2,
        baseline_filled: 2,
        candidate_omitted_nulls: 0,
        baseline_zeros_became_null: 0,
        candidate_error: true,
        shadow_ms: 12.3,
      }
    );
    // A non-object candidate also counts as an error.
    let telemetry = build_optional_scalar_shadow_telemetry(
      &fields,
      Some(&baseline),
      Some(&json!([1, 2])),
      false,
      1.0,
    );
    assert!(telemetry.candidate_error);
  }

  #[test]
  fn shadow_eligibility_allows_self_hosted_and_resolved_db_auth() {
    let input = OptionalScalarShadowEligibilityInput {
      zero_data_retention: false,
      org_id: None,
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    let input = OptionalScalarShadowEligibilityInput {
      zero_data_retention: false,
      org_id: Some("org-1"),
      team_flags: Some(&Value::Null),
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[("USE_DB_AUTHENTICATION", "true")])
    ));
  }

  #[test]
  fn shadow_eligibility_blocks_direct_zdr_lockdown_and_safe_mode() {
    let base_ctx = json!({"teamId": "team-1", "zeroDataRetention": false});
    let base_flags = Value::Null;
    let base = OptionalScalarShadowEligibilityInput {
      zero_data_retention: false,
      org_id: None,
      team_flags: Some(&base_flags),
      ctx: Some(&base_ctx),
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &base,
      &env(&[])
    ));

    let zdr = OptionalScalarShadowEligibilityInput {
      zero_data_retention: true,
      ..base.clone()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &zdr,
      &env(&[])
    ));

    let active = OptionalScalarShadowEligibilityInput {
      is_zero_data_retention_active: true,
      ..base.clone()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &active,
      &env(&[])
    ));

    let ctx_zdr = json!({"teamId": "team-1", "zeroDataRetention": true});
    let input = OptionalScalarShadowEligibilityInput {
      ctx: Some(&ctx_zdr),
      ..base.clone()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    let ctx_lockdown = json!({"teamId": "team-1", "zeroDataRetention": false, "lockdown": true});
    let input = OptionalScalarShadowEligibilityInput {
      ctx: Some(&ctx_lockdown),
      ..base.clone()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    let ctx_us_only = json!({"teamId": "team-1", "zeroDataRetention": false, "usOnly": true});
    let input = OptionalScalarShadowEligibilityInput {
      ctx: Some(&ctx_us_only),
      ..base.clone()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    let safe_mode = json!({"lockdown": true});
    let input = OptionalScalarShadowEligibilityInput {
      safe_mode: Some(&safe_mode),
      ..base.clone()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    for options in [json!({"lockdown": true}), json!({"safeMode": true})] {
      let input = OptionalScalarShadowEligibilityInput {
        options: Some(&options),
        ..base.clone()
      };
      assert!(!is_optional_scalar_abstention_shadow_eligible(
        &input,
        &env(&[])
      ));
    }
    // safeMode: false and null are allowed.
    for options in [json!({"safeMode": false}), json!({"safeMode": null})] {
      let input = OptionalScalarShadowEligibilityInput {
        options: Some(&options),
        ..base.clone()
      };
      assert!(is_optional_scalar_abstention_shadow_eligible(
        &input,
        &env(&[])
      ));
    }
    // Malformed options fail closed.
    let options = json!(["not", "an", "object"]);
    let input = OptionalScalarShadowEligibilityInput {
      options: Some(&options),
      ..base
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));
  }

  #[test]
  fn shadow_eligibility_blocks_restricted_team_flags_policies_and_plan_classes() {
    let ctx = json!({"teamId": "team-1", "zeroDataRetention": false});
    let restricted_flags = [
      json!({"forceZDR": true}),
      json!({"allowZDR": true}),
      json!({"scrapeZDR": "forced"}),
      json!({"scrapeZDR": "allowed"}),
      json!({"searchZDR": "forced"}),
      json!({"alexandriaZDR": "forced"}),
      json!({"dpaRestricted": true}),
      json!({"trainingRestricted": true}),
      json!({"usOnly": true}),
      json!({"disableAiFeatures": true}),
      json!({"trainingExcluded": "partner_tenant"}),
      json!({"reservedCapacity": true}),
      json!({"safeMode": true}),
      json!({"safeModeConfig": {"lockdown": true}}),
      json!({"signedContract": true}),
      json!({"enterprisePilot": {"startDate": "2026-01-01"}}),
      json!({"organizationDataSourceAccess": {"sourceA": {"status": "enabled", "termsKey": "v1"}}}),
      json!({"dataRetentionDays": 7}),
      json!({"allowedSubprocessors": ["openai"]}),
      json!({"processingRestricted": true}),
    ];
    for flags in &restricted_flags {
      let input = OptionalScalarShadowEligibilityInput {
        zero_data_retention: false,
        org_id: Some("org-1"),
        team_flags: Some(flags),
        ctx: Some(&ctx),
        ..Default::default()
      };
      assert!(
        !is_optional_scalar_abstention_shadow_eligible(&input, &env(&[])),
        "flags should be restricted: {flags}"
      );
    }
    // Malformed flags fail closed.
    for flags in [
      json!({"usOnly": "yes"}),
      json!("restricted"),
      json!({"scrapeZDR": 1}),
    ] {
      let input = OptionalScalarShadowEligibilityInput {
        org_id: Some("org-1"),
        team_flags: Some(&flags),
        ctx: Some(&ctx),
        ..Default::default()
      };
      assert!(!is_optional_scalar_abstention_shadow_eligible(
        &input,
        &env(&[])
      ));
    }
    // Empty organizationDataSourceAccess is unrestricted.
    let flags = json!({"organizationDataSourceAccess": {}});
    let input = OptionalScalarShadowEligibilityInput {
      org_id: Some("org-1"),
      team_flags: Some(&flags),
      ctx: Some(&ctx),
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    for data_policy in [
      json!({"region": "us"}),
      json!({"allowedVendors": ["openai"]}),
      json!({"region": "any", "aiFeaturesDisabled": true}),
      json!({"retention": {"scrape": "enabled"}}),
      json!({"retention": {"lockdown": true}}),
    ] {
      let ctx = json!({
        "teamId": "team-1",
        "zeroDataRetention": false,
        "dataPolicy": data_policy
      });
      let input = OptionalScalarShadowEligibilityInput {
        org_id: Some("org-1"),
        team_flags: Some(&Value::Null),
        ctx: Some(&ctx),
        ..Default::default()
      };
      assert!(!is_optional_scalar_abstention_shadow_eligible(
        &input,
        &env(&[])
      ));
    }
    // region "any" with disabled retention is unrestricted.
    let ctx = json!({
      "teamId": "team-1",
      "zeroDataRetention": false,
      "dataPolicy": {"region": "any", "retention": {"scrape": "disabled"}}
    });
    let input = OptionalScalarShadowEligibilityInput {
      org_id: Some("org-1"),
      team_flags: Some(&Value::Null),
      ctx: Some(&ctx),
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    for ctx in [
      json!({"teamId": "team-1", "policy": {"planClass": "contract", "safeMode": null}}),
      json!({"teamId": "team-1", "plan_class": "contract"}),
    ] {
      let input = OptionalScalarShadowEligibilityInput {
        org_id: Some("org-1"),
        team_flags: Some(&Value::Null),
        ctx: Some(&ctx),
        ..Default::default()
      };
      assert!(!is_optional_scalar_abstention_shadow_eligible(
        &input,
        &env(&[])
      ));
    }
    let ctx = json!({"teamId": "team-1", "policy": {"planClass": "self_serve", "safeMode": null}});
    let input = OptionalScalarShadowEligibilityInput {
      org_id: Some("org-1"),
      team_flags: Some(&Value::Null),
      ctx: Some(&ctx),
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));

    let plan_class = json!("contract");
    let input = OptionalScalarShadowEligibilityInput {
      org_id: Some("org-1"),
      team_flags: Some(&Value::Null),
      plan_class: Some(&plan_class),
      ..Default::default()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));
  }

  #[test]
  fn shadow_eligibility_fails_closed_for_unresolved_org_or_db_auth() {
    let ctx = json!({"teamId": "team-1", "zeroDataRetention": false});
    let input = OptionalScalarShadowEligibilityInput {
      zero_data_retention: false,
      org_id: Some("org-1"),
      ctx: Some(&ctx),
      ..Default::default()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));
    let input = OptionalScalarShadowEligibilityInput {
      zero_data_retention: false,
      org_id: None,
      ctx: Some(&ctx),
      ..Default::default()
    };
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[("USE_DB_AUTHENTICATION", "true")])
    ));
    // Flags from the runtime ctx satisfy the "flags were snapshotted" check.
    let ctx_with_flags = json!({
      "teamId": "team-1",
      "zeroDataRetention": false,
      "flags": {"usOnly": false}
    });
    let input = OptionalScalarShadowEligibilityInput {
      org_id: Some("org-1"),
      ctx: Some(&ctx_with_flags),
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &input,
      &env(&[])
    ));
  }

  #[test]
  fn two_owners_are_scoped_independently() {
    // Owner A: unrestricted self-serve org with snapshotted empty flags.
    // Owner B: contract org with restricted flags.
    let flags_a = json!({"usOnly": false});
    let ctx_a = json!({"teamId": "team-a", "zeroDataRetention": false});
    let input_a = OptionalScalarShadowEligibilityInput {
      org_id: Some("org-a"),
      team_flags: Some(&flags_a),
      ctx: Some(&ctx_a),
      ..Default::default()
    };
    let flags_b = json!({"dpaRestricted": true});
    let ctx_b = json!({"teamId": "team-b", "zeroDataRetention": false});
    let input_b = OptionalScalarShadowEligibilityInput {
      org_id: Some("org-b"),
      team_flags: Some(&flags_b),
      ctx: Some(&ctx_b),
      ..Default::default()
    };
    assert!(is_optional_scalar_abstention_shadow_eligible(
      &input_a,
      &env(&[])
    ));
    assert!(!is_optional_scalar_abstention_shadow_eligible(
      &input_b,
      &env(&[])
    ));

    // Each owner's wire schema/result transformation is independent.
    let schema = json!({
      "type": "object",
      "properties": {
        "name": { "type": "string" },
        "price": { "type": "number" }
      },
      "required": ["name"]
    });
    let prepared_a = prepare_optional_scalar_abstention_schema(Some(&schema)).expect("prepared");
    let result_a = strip_synthetic_optional_scalar_nulls(
      json!({"name": "A", "price": null}),
      &prepared_a.eligible_fields,
    );
    let result_b = json!({"name": "B", "price": null});
    assert_eq!(result_a, json!({"name": "A"}));
    assert_eq!(result_b, json!({"name": "B", "price": null}));
  }
}
