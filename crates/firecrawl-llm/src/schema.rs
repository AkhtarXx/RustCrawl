//! Schema normalization for OpenAI strict structured outputs.
//!
//! Ports `apps/api/src/lib/openai-strict-schema.ts` (the mechanical schema
//! repair that runs before an extraction call, plus the violation check used
//! to refuse unsupported schemas), and the request-time
//! `normalizeSchemaForOpenAI` / `validateSchemaForOpenAI` pair plus
//! `OPENAI_SCHEMA_ERROR_MESSAGE` from `apps/api/src/controllers/v2/types.ts`
//! (they run on the raw `json` format's `schema` field at request parse
//! time). The `removeDefaultProperty` / `normalizeSchema` / recursive-schema
//! detection helpers from `transformers/llmExtract.ts` also live here, since
//! every consumer is schema logic.
//!
//! `serde_json` with `preserve_order` keeps object key order stable, so the
//! normalization steps mutate keys in the same positions the original's
//! spread operators did.

use serde_json::{Map, Value, json};

/// The JSON Schema type names strict mode accepts (`JSON_SCHEMA_TYPES`).
const JSON_SCHEMA_TYPES: [&str; 7] = [
  "string", "number", "integer", "boolean", "object", "array", "null",
];

/// Keywords strict mode rejects wherever they appear.
const UNSUPPORTED_KEYWORDS: [&str; 8] = [
  "allOf",
  "oneOf",
  "not",
  "if",
  "then",
  "else",
  "dependentRequired",
  "dependentSchemas",
];

/// Annotations that can sit next to the fields of a bare root map.
const ROOT_ANNOTATIONS: [&str; 3] = ["$schema", "$id", "$comment"];

/// `typeIncludes`: the type is the name, or a list containing it.
pub fn type_includes(ty: Option<&Value>, name: &str) -> bool {
  match ty {
    Some(Value::Array(items)) => items.iter().any(|entry| entry.as_str() == Some(name)),
    Some(single) => single.as_str() == Some(name),
    None => false,
  }
}

fn lowercase_type(ty: &Value) -> Value {
  match ty {
    Value::String(name) => Value::String(name.to_ascii_lowercase()),
    Value::Array(items) => Value::Array(
      items
        .iter()
        .map(|entry| match entry.as_str() {
          Some(name) => Value::String(name.to_ascii_lowercase()),
          None => entry.clone(),
        })
        .collect(),
    ),
    other => other.clone(),
  }
}

fn is_json_object(value: Option<&Value>) -> bool {
  matches!(value, Some(Value::Object(_)))
}

/// JavaScript truthiness of a JSON value, used by `$defs` presence checks.
pub(crate) fn json_truthy(value: Option<&Value>) -> bool {
  match value {
    None | Some(Value::Null) => false,
    Some(Value::Bool(flag)) => *flag,
    Some(Value::Number(number)) => number.as_f64().map(|f| f != 0.0).unwrap_or(false),
    Some(Value::String(text)) => !text.is_empty(),
    Some(Value::Array(_)) | Some(Value::Object(_)) => true,
  }
}

/// Whether a typeless root is a schema rather than a bare map of property
/// names to schemas: every key is a schema keyword holding the kind of value
/// that keyword takes.
fn is_typeless_root_schema(node: &Map<String, Value>) -> bool {
  let Some(Value::Object(properties)) = node.get("properties") else {
    return false;
  };
  if properties.get("type").and_then(Value::as_str).is_some() {
    return false;
  }
  node.iter().all(|(key, value)| match key.as_str() {
    "$schema" | "$id" | "$comment" | "title" | "description" => value.as_str().is_some(),
    "required" => value.is_array(),
    "additionalProperties" => value.is_boolean(),
    "properties" | "$defs" | "definitions" => is_json_object(Some(value)),
    _ => false,
  })
}

/// Lowercases type names ("String" -> "string"), turns oneOf into anyOf, and
/// fills in a missing type when properties/items make it unambiguous.
/// Returns a new schema; the input is not modified.
///
/// Ported from `normalizeSchemaKeywords` in `lib/openai-strict-schema.ts`.
/// The original takes `unknown` (and returns undefined for non-JSON input);
/// a `serde_json::Value` is always JSON, so the signature takes `&Value`.
pub fn normalize_schema_keywords(schema: &Value) -> Value {
  normalize_node(schema, true)
}

fn normalize_node(node: &Value, is_root: bool) -> Value {
  let Value::Object(source) = node else {
    return node.clone();
  };
  let mut out = source.clone();

  if out.contains_key("type") {
    let lowered = out.get("type").map(lowercase_type).unwrap_or(Value::Null);
    out.insert("type".into(), lowered);
  }

  if matches!(out.get("oneOf"), Some(Value::Array(_)))
    && !out.contains_key("anyOf")
    && let Some(one_of) = out.remove("oneOf")
  {
    out.insert("anyOf".into(), one_of);
  }

  let out_properties = out.get("properties").cloned();
  let has_properties = is_json_object(out_properties.as_ref());
  let out_items = out.get("items").cloned();
  let has_items = is_json_object(out_items.as_ref());

  // The typeless-root case and a non-root object with properties both
  // become object schemas, like the original's condition list.
  if !out.contains_key("type") {
    if (is_root && is_typeless_root_schema(&out)) || (!is_root && has_properties) {
      out.insert("type".into(), json!("object"));
    } else if !is_root && has_items {
      out.insert("type".into(), json!("array"));
    }
  }

  if let Some(Value::Object(properties)) = out_properties {
    let normalized = properties
      .iter()
      .map(|(key, value)| (key.clone(), normalize_node(value, false)))
      .collect::<Map<String, Value>>();
    out.insert("properties".into(), Value::Object(normalized));
  }
  if let Some(items) = out_items
    && matches!(items, Value::Object(_))
  {
    out.insert("items".into(), normalize_node(&items, false));
  }
  if let Some(Value::Array(any_of)) = out.get("anyOf").cloned() {
    let normalized = any_of
      .iter()
      .map(|entry| normalize_node(entry, false))
      .collect::<Vec<Value>>();
    out.insert("anyOf".into(), Value::Array(normalized));
  }
  // Strict mode closes every object (additionalProperties: false), so keys
  // beyond "properties" never come back; a schema for them is dropped here
  // rather than validated.
  if let Some(additional) = out.get("additionalProperties").cloned()
    && matches!(additional, Value::Object(_))
  {
    let replacement = if has_properties {
      Value::Bool(false)
    } else {
      normalize_node(&additional, false)
    };
    out.insert("additionalProperties".into(), replacement);
  }
  for defs_key in ["$defs", "definitions"] {
    if let Some(Value::Object(defs)) = out.get(defs_key).cloned() {
      let normalized = defs
        .iter()
        .map(|(key, value)| (key.clone(), normalize_node(value, false)))
        .collect::<Map<String, Value>>();
      out.insert(defs_key.into(), Value::Object(normalized));
    }
  }

  Value::Object(out)
}

/// `normalizeSchemaKeywords`, plus turning a bare map of property names to
/// schemas into an object schema. Its `$defs` (a map of definitions, not a
/// schema) moves to the root of that object schema.
///
/// Ported from `toRootSchema` in `lib/openai-strict-schema.ts`.
pub fn to_root_schema(schema: Option<&Value>) -> Option<Value> {
  let schema = schema?;
  let Value::Object(source) = schema else {
    return Some(normalize_node(schema, true));
  };

  let is_bare_root = !source.contains_key("type")
    && !source.contains_key("anyOf")
    && !source.contains_key("oneOf")
    && !source.contains_key("$ref")
    && !is_typeless_root_schema(source);
  if !is_bare_root {
    return Some(normalize_node(schema, true));
  }

  let defs = source.get("$defs");
  let has_defs = match defs {
    Some(Value::Object(defs_object)) => defs_object.get("type").and_then(Value::as_str).is_none(),
    _ => false,
  };

  let mut wrapped = Map::new();
  wrapped.insert("type".into(), json!("object"));
  let mut properties = Map::new();
  let mut required = Vec::new();
  for (key, value) in source {
    if key.as_str() == "$defs" && has_defs {
      continue;
    }
    if ROOT_ANNOTATIONS.contains(&key.as_str()) {
      continue;
    }
    properties.insert(key.clone(), value.clone());
    required.push(Value::String(key.clone()));
  }
  wrapped.insert("properties".into(), Value::Object(properties));
  wrapped.insert("required".into(), Value::Array(required));
  wrapped.insert("additionalProperties".into(), Value::Bool(false));
  if has_defs && let Some(defs) = defs {
    wrapped.insert("$defs".into(), defs.clone());
  }
  Some(normalize_node(&Value::Object(wrapped), true))
}

/// `JSON.stringify(value) ?? String(value)`, truncated to 60 characters.
fn describe(value: &Value) -> String {
  let json = serde_json::to_string(value).unwrap_or_else(|_| value.to_string());
  if json.chars().count() > 60 {
    let prefix: String = json.chars().take(57).collect();
    format!("{prefix}...")
  } else {
    json
  }
}

fn child_path(path: &str, segment: &str) -> String {
  if path.is_empty() {
    segment.to_string()
  } else {
    format!("{path}.{segment}")
  }
}

/// A human-readable description of the first construct in the schema that
/// OpenAI strict structured outputs rejects, or `None` if none was found.
/// The schema is normalized with [`normalize_schema_keywords`] first, so
/// anything that function fixes is not reported.
///
/// Ported from `findStrictSchemaViolation` in `lib/openai-strict-schema.ts`.
/// `None`-typed input accepts both "no schema" and JSON `null`, which the
/// original accepts (`schema === undefined || schema === null`).
pub fn find_strict_schema_violation(schema: Option<&Value>) -> Option<String> {
  let schema = schema?;
  if schema.is_null() {
    return None;
  }
  let Value::Object(_) = schema else {
    return Some(format!(
      "Invalid JSON schema: expected an object, got {}.",
      describe(schema)
    ));
  };
  let root = to_root_schema(Some(schema)).unwrap_or(Value::Null);
  let Value::Object(root_map) = &root else {
    return Some(format!(
      "Invalid JSON schema: expected an object, got {}.",
      describe(&root)
    ));
  };

  // Structured outputs need an object at the root; JSON extraction wraps a
  // root array in one, but nothing else.
  if !root_map.contains_key("$ref") {
    if root_map.contains_key("anyOf") {
      return Some(
        "Invalid JSON schema: the root must be an object or array schema, not \"anyOf\"."
          .to_string(),
      );
    }
    if !type_includes(root_map.get("type"), "object")
      && !type_includes(root_map.get("type"), "array")
    {
      return Some(format!(
        "Invalid JSON schema: the root must be an object or array schema, got type {}.",
        describe(root_map.get("type").unwrap_or(&Value::Null))
      ));
    }
  }

  check_node(&root, "")
}

fn check_node(raw_node: &Value, path: &str) -> Option<String> {
  let at = if path.is_empty() {
    String::new()
  } else {
    format!(" at \"{path}\"")
  };
  let Value::Object(node) = raw_node else {
    return Some(format!(
      "Invalid JSON schema{at}: expected a schema object, got {}.",
      describe(raw_node)
    ));
  };

  for keyword in UNSUPPORTED_KEYWORDS {
    if node.contains_key(keyword) {
      return Some(format!(
        "Invalid JSON schema{at}: \"{keyword}\" is not supported for JSON extraction."
      ));
    }
  }

  // A reference takes its type from the definition it points to, which is
  // checked where it is declared.
  let is_reference = node.contains_key("$ref");
  if !is_reference
    && !node.contains_key("type")
    && !node.contains_key("anyOf")
    && !node.contains_key("enum")
    && !node.contains_key("const")
  {
    return Some(format!("Invalid JSON schema{at}: missing \"type\"."));
  }

  if let Some(ty) = node.get("type") {
    let types: Vec<&Value> = match ty {
      Value::Array(list) => list.iter().collect(),
      single => vec![single],
    };
    let invalid = types.iter().find(|entry| {
      !entry
        .as_str()
        .is_some_and(|name| JSON_SCHEMA_TYPES.contains(&name))
    });
    if types.is_empty() || invalid.is_some() {
      return Some(format!(
        "Invalid JSON schema{at}: \"type\" must be one of {}, got {}.",
        JSON_SCHEMA_TYPES.join(", "),
        describe(ty)
      ));
    }
  }

  let node_items = node.get("items");
  let has_items = is_json_object(node_items);
  if !is_reference && type_includes(node.get("type"), "array") && !has_items {
    return Some(match node_items {
      None => format!("Invalid JSON schema{at}: arrays must define \"items\"."),
      Some(items) => format!(
        "Invalid JSON schema{at}: \"items\" must be a single schema object, got {}.",
        describe(items)
      ),
    });
  }

  if type_includes(node.get("type"), "object")
    && !node.contains_key("properties")
    && is_json_object(node.get("additionalProperties"))
  {
    return Some(format!(
      "Invalid JSON schema{at}: objects must list their \"properties\"; a dictionary described only by \"additionalProperties\" is not supported for JSON extraction."
    ));
  }

  if let Some(properties) = node.get("properties") {
    if !is_json_object(Some(properties)) {
      return Some(format!(
        "Invalid JSON schema{at}: \"properties\" must be an object, got {}.",
        describe(properties)
      ));
    }
    if let Value::Object(properties) = properties {
      for (key, value) in properties {
        if let Some(violation) = check_node(value, &child_path(path, &format!("properties.{key}")))
        {
          return Some(violation);
        }
      }
    }
  }

  if has_items
    && let Some(items) = node_items
    && let Some(violation) = check_node(items, &child_path(path, "items"))
  {
    return Some(violation);
  }

  if let Some(any_of) = node.get("anyOf") {
    if !any_of.is_array() {
      return Some(format!(
        "Invalid JSON schema{at}: \"anyOf\" must be an array, got {}.",
        describe(any_of)
      ));
    }
    if let Some(Value::Array(entries)) = node.get("anyOf") {
      for (index, entry) in entries.iter().enumerate() {
        if let Some(violation) = check_node(entry, &child_path(path, &format!("anyOf.{index}"))) {
          return Some(violation);
        }
      }
    }
  }

  for defs_key in ["$defs", "definitions"] {
    if let Some(Value::Object(defs)) = node.get(defs_key) {
      for (key, value) in defs {
        if let Some(violation) = check_node(value, &child_path(path, &format!("{defs_key}.{key}")))
        {
          return Some(violation);
        }
      }
    }
  }

  None
}

// --- controllers/v2/types.ts: request-time schema handling ------------------

/// The recursive `additionalProperties` / `required` fixing that
/// `jsonFormatWithOptions` applies to the `schema` field of the `json` format
/// at request parse time. `$ref` nodes are preserved as-is, and a `$defs` map
/// is normalized entry by entry.
///
/// Ported from `normalizeSchemaForOpenAI` in `controllers/v2/types.ts`
/// (lines 118-234). The original also guards against in-memory object
/// cycles with a `WeakSet`; `serde_json::Value` is a tree, so cycles cannot
/// occur and the guard is not ported.
pub fn normalize_schema_for_openai(schema: Option<&Value>) -> Option<Value> {
  Some(normalize_openai_node(schema?))
}

fn normalize_openai_node(node: &Value) -> Value {
  match node {
    Value::Array(items) => Value::Array(items.iter().map(normalize_openai_node).collect()),
    Value::Object(source) => normalize_openai_object(source),
    other => other.clone(),
  }
}

fn normalize_openai_object(source: &Map<String, Value>) -> Value {
  // Handle $ref recursion — preserve as-is for OpenAI compatibility.
  if source.contains_key("$ref") {
    return Value::Object(source.clone());
  }

  if let Some(defs) = source.get("$defs") {
    let mut processed_rest = Map::new();
    for (key, value) in source {
      if key.as_str() == "$defs" {
        continue;
      }
      let normalized = match value {
        Value::Object(inner) if !inner.contains_key("$ref") => normalize_openai_node(value),
        Value::Array(_) => normalize_openai_node(value),
        _ => value.clone(),
      };
      processed_rest.insert(key.clone(), normalized);
    }
    let mut normalized_defs = Map::new();
    if let Value::Object(defs_object) = defs {
      for (key, value) in defs_object {
        normalized_defs.insert(key.clone(), normalize_openai_node(value));
      }
    }
    let mut out = processed_rest;
    out.insert("$defs".into(), Value::Object(normalized_defs));
    return Value::Object(out);
  }

  let mut normalized = source.clone();
  if type_is_object(&normalized)
    && normalized.contains_key("properties")
    && normalized.contains_key("additionalProperties")
  {
    normalized.remove("additionalProperties");
  }

  if type_is_object(&normalized)
    && normalized.contains_key("required")
    && normalized.contains_key("properties")
  {
    match (normalized.get("required"), normalized.get("properties")) {
      (Some(Value::Array(required)), Some(Value::Object(raw_properties))) => {
        let valid_required: Vec<Value> = required
          .iter()
          .filter(|field| matches!(field, Value::String(name) if raw_properties.contains_key(name)))
          .cloned()
          .collect();
        if !valid_required.is_empty() {
          normalized.insert("required".into(), Value::Array(valid_required));
        } else {
          normalized.remove("required");
        }
      }
      _ => {
        normalized.remove("required");
      }
    }
  }

  for (key, value) in source {
    if !normalized.contains_key(key) {
      continue;
    }
    if key.as_str() == "required" && value.is_array() {
      continue;
    }
    let recursable = match value {
      Value::Object(inner) if !inner.contains_key("$ref") => true,
      Value::Array(_) => true,
      _ => false,
    };
    if recursable {
      normalized.insert(key.clone(), normalize_openai_node(value));
    }
  }

  Value::Object(normalized)
}

/// Whether the node's `type` is exactly the string "object" (a strict
/// equality, like `obj.type === "object"` in the original).
fn type_is_object(node: &Map<String, Value>) -> bool {
  node.get("type").and_then(Value::as_str) == Some("object")
}

/// Whether the schema is one OpenAI can consume: no `type: "object"` node
/// without `properties`/`patternProperties` while carrying
/// `additionalProperties: true` (a schema-less dictionary). `$ref` subtrees
/// are skipped, as in the original.
///
/// Ported from `validateSchemaForOpenAI` in `controllers/v2/types.ts`
/// (lines 236-297). Non-JSON input is accepted (`true`), matching the
/// original's `rootJsonSchema.safeParse` failure path.
pub fn validate_schema_for_openai(schema: Option<&Value>) -> bool {
  let Some(schema) = schema else {
    return true;
  };
  !has_invalid_structure(schema)
}

fn has_invalid_structure(obj: &Value) -> bool {
  match obj {
    Value::Array(items) => items.iter().any(|value| match value {
      Value::Object(inner) if !inner.contains_key("$ref") => has_invalid_structure(value),
      Value::Array(_) => has_invalid_structure(value),
      _ => false,
    }),
    Value::Object(map) => {
      if map.contains_key("$ref") {
        return false;
      }
      if type_is_object(map)
        && !map.contains_key("properties")
        && !map.contains_key("patternProperties")
        && map.get("additionalProperties") == Some(&Value::Bool(true))
      {
        return true;
      }
      map.values().any(|value| match value {
        Value::Object(inner) if !inner.contains_key("$ref") => has_invalid_structure(value),
        Value::Array(_) => has_invalid_structure(value),
        _ => false,
      })
    }
    _ => false,
  }
}

/// The refine message attached to the `json` format's `schema` field.
pub const OPENAI_SCHEMA_ERROR_MESSAGE: &str = "Schema contains invalid structure for OpenAI: object type with no 'properties' defined but 'additionalProperties: true' (schema-less dictionary not supported by OpenAI). Please define specific properties for your object. Note: Recursive schemas using '$ref' are supported.";

// --- transformers/llmExtract.ts schema helpers ------------------------------

/// `removeDefaultProperty` from `transformers/llmExtract.ts`: recursively
/// drops the unsupported keywords before the schema is normalized.
pub fn remove_default_property(schema: &Value) -> Value {
  match schema {
    Value::Array(items) => Value::Array(items.iter().map(remove_default_property).collect()),
    Value::Object(source) => {
      let mut rest = Map::new();
      for (key, value) in source {
        if key_is_unsupported(key) {
          continue;
        }
        match value {
          Value::Array(items) => {
            rest.insert(
              key.clone(),
              Value::Array(items.iter().map(remove_default_property).collect()),
            );
          }
          Value::Object(_) => {
            rest.insert(key.clone(), remove_default_property(value));
          }
          _ => {
            rest.insert(key.clone(), value.clone());
          }
        }
      }
      Value::Object(rest)
    }
    other => other.clone(),
  }
}

/// `UNSUPPORTED_SCHEMA_KEYS` membership: unsupported global, object, string,
/// number and array keywords that strict mode ignores or rejects, copied from
/// the original set in `transformers/llmExtract.ts`.
fn key_is_unsupported(key: &str) -> bool {
  matches!(
    key,
    "default"
      | "patternProperties"
      | "unevaluatedProperties"
      | "propertyNames"
      | "minProperties"
      | "maxProperties"
      | "minLength"
      | "maxLength"
      | "pattern"
      | "format"
      | "minimum"
      | "maximum"
      | "multipleOf"
      | "unevaluatedItems"
      | "contains"
      | "minContains"
      | "maxContains"
      | "minItems"
      | "maxItems"
      | "uniqueItems"
  )
}

/// `normalizeSchema` from `transformers/llmExtract.ts`: recurses through
/// `$defs` / `anyOf` / `oneOf` / `allOf` / `not`, and for object nodes
/// rewrites `required` to every property key and forces
/// `additionalProperties: false` (what strict structured outputs require).
/// Array nodes normalize their `items`.
pub fn normalize_schema(schema: &Value) -> Value {
  let Value::Object(source) = schema else {
    return schema.clone();
  };
  let mut normalized = source.clone();

  if let Some(Value::Object(defs)) = normalized.get("$defs").cloned() {
    let cleaned = defs
      .iter()
      .map(|(name, sub)| (name.clone(), normalize_schema(sub)))
      .collect::<Map<String, Value>>();
    normalized.insert("$defs".into(), Value::Object(cleaned));
  }
  for key in ["anyOf", "oneOf", "allOf"] {
    if let Some(Value::Array(items)) = normalized.get(key).cloned() {
      let mapped = items.iter().map(normalize_schema).collect::<Vec<Value>>();
      normalized.insert(key.into(), Value::Array(mapped));
    }
  }
  if let Some(not) = normalized.get("not").cloned()
    && !not.is_null()
  {
    normalized.insert("not".into(), normalize_schema(&not));
  }

  if type_includes(normalized.get("type"), "object") {
    let empty = Map::new();
    let properties = match normalized.get("properties") {
      Some(Value::Object(properties)) => properties,
      _ => &empty,
    };
    let normalized_properties = properties
      .iter()
      .map(|(key, value)| (key.clone(), normalize_schema(value)))
      .collect::<Map<String, Value>>();
    let required = properties
      .keys()
      .map(|key| Value::String(key.clone()))
      .collect::<Vec<Value>>();
    let mut out = normalized;
    out.insert("properties".into(), Value::Object(normalized_properties));
    out.insert("required".into(), Value::Array(required));
    out.insert("additionalProperties".into(), Value::Bool(false));
    Value::Object(out)
  } else if type_includes(normalized.get("type"), "array") {
    if let Some(items) = normalized.get("items") {
      normalized.insert("items".into(), normalize_schema(items));
    }
    Value::Object(normalized)
  } else {
    Value::Object(normalized)
  }
}

/// `detectRecursiveSchema` from `transformers/llmExtract.ts`: a schema is
/// recursive when it mentions `$ref`/`#/$defs/`/`#/definitions/` anywhere, or
/// carries a truthy `$defs`/`definitions` map.
pub fn detect_recursive_schema(schema: Option<&Value>) -> bool {
  let Some(schema) = schema else {
    return false;
  };
  if !schema.is_object() {
    return false;
  }
  let schema_string = serde_json::to_string(schema).unwrap_or_default();
  let has_refs = schema_string.contains("\"$ref\"")
    || schema_string.contains("#/$defs/")
    || schema_string.contains("#/definitions/");
  let has_defs = json_truthy(schema.get("$defs")) || json_truthy(schema.get("definitions"));
  has_refs || has_defs
}

// --- client-side structured-output validation --------------------------------

/// The JSON Schema type of a value, as strict structured outputs name it.
fn value_type_name(value: &Value) -> &'static str {
  match value {
    Value::Null => "null",
    Value::Bool(_) => "boolean",
    Value::Number(number) => {
      if number.is_i64() || number.is_u64() {
        "integer"
      } else {
        "number"
      }
    }
    Value::String(_) => "string",
    Value::Array(_) => "array",
    Value::Object(_) => "object",
  }
}

fn number_is_integer(number: &serde_json::Number) -> bool {
  number.is_i64()
    || number.is_u64()
    || number
      .as_f64()
      .is_some_and(|value| value.is_finite() && value.fract() == 0.0)
}

fn matches_type(value: &Value, expected: &str) -> bool {
  match expected.to_ascii_lowercase().as_str() {
    "string" => value.is_string(),
    "number" => value.is_number(),
    "integer" => value.as_number().is_some_and(number_is_integer),
    "boolean" => value.is_boolean(),
    "object" => value.is_object(),
    "array" => value.is_array(),
    "null" => value.is_null(),
    _ => true,
  }
}

fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
  let pointer = reference.strip_prefix("#/")?;
  let mut current = root;
  for segment in pointer.split('/') {
    let segment = segment.replace("~1", "/").replace("~0", "~");
    match current {
      Value::Object(map) => current = map.get(&segment)?,
      Value::Array(items) => current = items.get(segment.parse::<usize>().ok()?)?,
      _ => return None,
    }
  }
  Some(current)
}

/// Validates a parsed model response against the (normalized) JSON Schema
/// the original passed to `generateObject`. This is the client-side
/// validation the AI SDK performed through `jsonSchema(normalizedJsonSchema)`
/// and that the initial port skipped (it only parsed the JSON text).
///
/// Supports the strict structured-output subset: `type` (single or array),
/// `nullable`, `properties`, `required`, `additionalProperties`, `items`,
/// `anyOf` / `oneOf`, `enum`, `const` and local `$ref`s into `$defs` /
/// `definitions`. Unknown keywords are ignored, matching the tolerant Zod
/// JSON-schema conversion.
pub fn validate_json_schema(schema: &Value, value: &Value) -> Result<(), String> {
  validate_json_schema_at(schema, schema, value, "", 0)
}

fn validate_json_schema_at(
  root: &Value,
  schema: &Value,
  value: &Value,
  path: &str,
  depth: usize,
) -> Result<(), String> {
  if depth > 64 {
    return Ok(());
  }
  let Value::Object(node) = schema else {
    return Ok(());
  };
  let at = if path.is_empty() {
    "root".to_string()
  } else {
    path.to_string()
  };

  if let Some(Value::String(reference)) = node.get("$ref") {
    if let Some(target) = resolve_local_ref(root, reference) {
      validate_json_schema_at(root, target, value, path, depth.saturating_add(1))?;
    }
    return Ok(());
  }

  if node.get("nullable").and_then(Value::as_bool) == Some(true) && value.is_null() {
    return Ok(());
  }

  if let Some(constant) = node.get("const")
    && value != constant
  {
    return Err(format!(
      "at \"{at}\": expected constant {}, got {}",
      describe(constant),
      describe(value)
    ));
  }
  if let Some(Value::Array(options)) = node.get("enum")
    && !options.contains(value)
  {
    return Err(format!(
      "at \"{at}\": value {} is not one of the allowed enum values",
      describe(value)
    ));
  }

  if let Some(any_of) = node.get("anyOf") {
    let Value::Array(branches) = any_of else {
      return Err(format!("at \"{at}\": anyOf must be an array"));
    };
    let mut last_error = String::new();
    let mut matched = false;
    for (index, branch) in branches.iter().enumerate() {
      match validate_json_schema_at(
        root,
        branch,
        value,
        &child_path(path, &format!("anyOf.{index}")),
        depth.saturating_add(1),
      ) {
        Ok(()) => {
          matched = true;
          break;
        }
        Err(error) => last_error = error,
      }
    }
    if !matched {
      return Err(if last_error.is_empty() {
        format!("at \"{at}\": value did not match any anyOf branch")
      } else {
        format!("at \"{at}\": value did not match any anyOf branch ({last_error})")
      });
    }
  }

  if let Some(one_of) = node.get("oneOf") {
    let Value::Array(branches) = one_of else {
      return Err(format!("at \"{at}\": oneOf must be an array"));
    };
    let matches = branches
      .iter()
      .enumerate()
      .filter(|(index, branch)| {
        validate_json_schema_at(
          root,
          branch,
          value,
          &child_path(path, &format!("oneOf.{index}")),
          depth.saturating_add(1),
        )
        .is_ok()
      })
      .count();
    if matches != 1 {
      return Err(format!(
        "at \"{at}\": value matched {matches} oneOf branches, expected exactly 1"
      ));
    }
  }

  if let Some(expected) = node.get("type") {
    let types: Vec<&str> = match expected {
      Value::String(name) => vec![name.as_str()],
      Value::Array(entries) => entries.iter().filter_map(Value::as_str).collect(),
      _ => Vec::new(),
    };
    if !types.is_empty() && !types.iter().any(|name| matches_type(value, name)) {
      return Err(format!(
        "at \"{at}\": expected type {}, got {}",
        describe(expected),
        value_type_name(value)
      ));
    }
  }

  match value {
    Value::Object(map) => {
      if let Some(Value::Array(required)) = node.get("required") {
        for field in required {
          if let Some(field) = field.as_str()
            && !map.contains_key(field)
          {
            return Err(format!(
              "at \"{at}\": missing required property \"{field}\""
            ));
          }
        }
      }
      let properties = node.get("properties").and_then(Value::as_object);
      if let Some(properties) = properties {
        for (key, field_schema) in properties {
          if let Some(field_value) = map.get(key)
            && let Err(error) = validate_json_schema_at(
              root,
              field_schema,
              field_value,
              &child_path(path, &format!("properties.{key}")),
              depth.saturating_add(1),
            )
          {
            return Err(error);
          }
        }
      }
      match node.get("additionalProperties") {
        Some(Value::Bool(false)) => {
          for key in map.keys() {
            let known = properties.is_some_and(|properties| properties.contains_key(key));
            if !known {
              return Err(format!(
                "at \"{at}\": unexpected property \"{key}\" (additionalProperties is false)"
              ));
            }
          }
        }
        Some(extra @ Value::Object(_)) => {
          for (key, field_value) in map {
            let known = properties.is_some_and(|properties| properties.contains_key(key));
            if !known
              && let Err(error) = validate_json_schema_at(
                root,
                extra,
                field_value,
                &child_path(path, &format!("properties.{key}")),
                depth.saturating_add(1),
              )
            {
              return Err(error);
            }
          }
        }
        _ => {}
      }
    }
    Value::Array(items) => match node.get("items") {
      Some(Value::Object(_)) => {
        if let Some(item_schema) = node.get("items") {
          for (index, item) in items.iter().enumerate() {
            validate_json_schema_at(
              root,
              item_schema,
              item,
              &child_path(path, &format!("items[{index}]")),
              depth.saturating_add(1),
            )?;
          }
        }
      }
      Some(Value::Array(tuple_schemas)) => {
        for (index, item) in items.iter().enumerate() {
          if let Some(item_schema) = tuple_schemas.get(index) {
            validate_json_schema_at(
              root,
              item_schema,
              item,
              &child_path(path, &format!("items[{index}]")),
              depth.saturating_add(1),
            )?;
          }
        }
      }
      _ => {}
    },
    _ => {}
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  // --- normalizeSchemaKeywords (openai-strict-schema.test.ts) --------------

  #[test]
  fn lowercases_type_names_including_nested_and_nullable_ones() {
    let result = normalize_schema_keywords(&json!({
      "type": "Object",
      "properties": {
        "name": { "type": "String" },
        "count": { "type": ["Integer", "null"] },
        "tags": { "type": "Array", "items": { "type": "String" } },
      },
    }));
    assert_eq!(
      result,
      json!({
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "count": { "type": ["integer", "null"] },
          "tags": { "type": "array", "items": { "type": "string" } },
        },
      })
    );
  }

  #[test]
  fn turns_one_of_into_any_of() {
    let result = normalize_schema_keywords(&json!({
      "type": "object",
      "properties": {
        "slot": { "oneOf": [{ "type": "string" }, { "type": "Number" }] },
      },
    }));
    assert_eq!(
      result.get("properties").and_then(|p| p.get("slot")),
      Some(&json!({ "anyOf": [{ "type": "string" }, { "type": "number" }] }))
    );
  }

  #[test]
  fn infers_a_missing_type_from_properties_or_items_below_the_root() {
    let result = normalize_schema_keywords(&json!({
      "type": "object",
      "properties": {
        "identity": { "properties": { "name": { "type": "string" } } },
        "list": { "items": { "type": "string" } },
      },
    }));
    assert_eq!(
      result
        .get("properties")
        .and_then(|p| p.get("identity"))
        .and_then(|node| node.get("type")),
      Some(&json!("object"))
    );
    assert_eq!(
      result
        .get("properties")
        .and_then(|p| p.get("list"))
        .and_then(|node| node.get("type")),
      Some(&json!("array"))
    );
  }

  #[test]
  fn leaves_a_root_map_of_property_names_alone_even_with_an_items_field() {
    let schema = json!({
      "items": { "type": "array", "items": { "type": "string" } },
      "total": { "type": "number" },
    });
    assert_eq!(normalize_schema_keywords(&schema), schema);
  }

  #[test]
  fn infers_object_for_a_typeless_root_that_only_uses_schema_keywords() {
    let result = normalize_schema_keywords(&json!({
      "$schema": "http://json-schema.org/draft-07/schema#",
      "properties": { "name": { "type": "string" } },
      "required": ["name"],
    }));
    assert_eq!(result.get("type"), Some(&json!("object")));
  }

  #[test]
  fn drops_additional_properties_schemas_next_to_properties() {
    let result = normalize_schema_keywords(&json!({
      "type": "object",
      "properties": { "name": { "type": "string" } },
      "additionalProperties": { "type": "array" },
    }));
    assert_eq!(result.get("additionalProperties"), Some(&json!(false)));
  }

  #[test]
  fn does_not_modify_its_input() {
    let schema = json!({ "type": "String" });
    let _ = normalize_schema_keywords(&schema);
    assert_eq!(schema.get("type"), Some(&json!("String")));
  }

  // --- toRootSchema (openai-strict-schema.test.ts) -------------------------

  #[test]
  fn turns_a_bare_map_into_an_object_schema_skipping_schema_annotation() {
    assert_eq!(
      to_root_schema(Some(&json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "name": { "type": "String" },
      }))),
      Some(json!({
        "type": "object",
        "properties": { "name": { "type": "string" } },
        "required": ["name"],
        "additionalProperties": false,
      }))
    );
  }

  #[test]
  fn keeps_dollar_named_fields_and_moves_defs_to_the_root() {
    assert_eq!(
      to_root_schema(Some(&json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$metadata": { "type": "string" },
        "item": { "$ref": "#/$defs/item" },
        "$defs": { "item": { "type": "object", "properties": {} } },
      }))),
      Some(json!({
        "type": "object",
        "properties": {
          "$metadata": { "type": "string" },
          "item": { "$ref": "#/$defs/item" },
        },
        "required": ["$metadata", "item"],
        "additionalProperties": false,
        "$defs": { "item": { "type": "object", "properties": {} } },
      }))
    );
  }

  #[test]
  fn treats_a_field_named_properties_as_a_field() {
    let result = to_root_schema(Some(&json!({
      "title": { "type": "string" },
      "properties": {
        "type": "array",
        "items": { "type": "object", "properties": { "price": { "type": "number" } } },
      },
    })))
    .unwrap_or(Value::Null);
    assert_eq!(result.get("type"), Some(&json!("object")));
    let properties = result.get("properties").unwrap_or(&Value::Null);
    let keys: Vec<&String> = properties
      .as_object()
      .map(|map| map.keys().collect())
      .unwrap_or_default();
    assert_eq!(keys, ["title", "properties"]);
    assert_eq!(
      properties
        .get("properties")
        .and_then(|field| field.get("type")),
      Some(&json!("array"))
    );
  }

  #[test]
  fn keeps_a_typeless_root_schema_a_schema() {
    assert_eq!(
      to_root_schema(Some(&json!({
        "title": "Listing",
        "properties": { "price": { "type": "number" } },
        "required": ["price"],
      }))),
      Some(json!({
        "title": "Listing",
        "type": "object",
        "properties": { "price": { "type": "number" } },
        "required": ["price"],
      }))
    );
  }

  // --- findStrictSchemaViolation (openai-strict-schema.test.ts) -----------

  #[test]
  fn accepts_a_plain_object_schema() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "title": { "type": "string" },
          "tags": { "type": "array", "items": { "type": "string" } },
          "status": { "type": "string", "enum": ["open", "closed"] },
          "price": { "anyOf": [{ "type": "number" }, { "type": "null" }] },
        },
        "required": ["title"],
      }))),
      None
    );
  }

  #[test]
  fn accepts_undefined_and_null() {
    assert_eq!(find_strict_schema_violation(None), None);
    assert_eq!(find_strict_schema_violation(Some(&Value::Null)), None);
  }

  #[test]
  fn accepts_what_normalize_schema_keywords_fixes() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "name": { "type": "String" },
          "slot": { "oneOf": [{ "type": "string" }, { "type": "integer" }] },
          "identity": { "properties": { "value": { "type": "string" } } },
        },
      }))),
      None
    );
  }

  #[test]
  fn accepts_a_root_map_of_property_names_to_schemas() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "judgments": {
          "type": "array",
          "items": {
            "type": "object",
            "properties": { "citation": { "type": "string" } },
          },
        },
      }))),
      None
    );
  }

  #[test]
  fn accepts_a_bare_map_with_a_field_named_properties() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "title": { "type": "string" },
        "properties": { "type": "array", "items": { "type": "string" } },
      }))),
      None
    );
  }

  #[test]
  fn accepts_nullable_root_arrays() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": ["array", "null"],
        "items": { "type": "string" },
      }))),
      None
    );
  }

  #[test]
  fn rejects_roots_that_are_neither_objects_nor_arrays() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({ "type": "string" }))),
      Some(
        "Invalid JSON schema: the root must be an object or array schema, got type \"string\"."
          .to_string()
      )
    );
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "anyOf": [{ "type": "object", "properties": {} }, { "type": "null" }],
      }))),
      Some(
        "Invalid JSON schema: the root must be an object or array schema, not \"anyOf\"."
          .to_string()
      )
    );
  }

  #[test]
  fn checks_definitions_behind_a_root_ref() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "$ref": "#/$defs/listing",
        "$defs": {
          "listing": {
            "type": "object",
            "properties": { "photos": { "type": "array" } },
          },
        },
      }))),
      Some(
        "Invalid JSON schema at \"$defs.listing.properties.photos\": arrays must define \"items\"."
          .to_string()
      )
    );
  }

  #[test]
  fn checks_keywords_next_to_a_ref() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": { "node": { "$ref": "#/$defs/node", "allOf": [] } },
        "$defs": { "node": { "type": "object", "properties": {} } },
      }))),
      Some(
        "Invalid JSON schema at \"properties.node\": \"allOf\" is not supported for JSON extraction."
          .to_string()
      )
    );
  }

  #[test]
  fn accepts_recursive_schemas_using_ref() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": { "root": { "$ref": "#/$defs/node" } },
        "$defs": {
          "node": {
            "type": "object",
            "properties": {
              "children": { "type": "array", "items": { "$ref": "#/$defs/node" } },
            },
          },
        },
      }))),
      None
    );
  }

  #[test]
  fn rejects_arrays_without_items_naming_the_path() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "centers": {
            "type": "array",
            "items": {
              "type": "object",
              "properties": { "professionals": { "type": "array" } },
            },
          },
        },
      }))),
      Some(
        "Invalid JSON schema at \"properties.centers.items.properties.professionals\": arrays must define \"items\"."
          .to_string()
      )
    );
  }

  #[test]
  fn rejects_tuple_style_items() {
    let violation = find_strict_schema_violation(Some(&json!({
      "type": "object",
      "properties": {
        "row": { "type": "array", "items": [{ "type": "string" }, { "type": "number" }] },
      },
    })));
    assert!(
      violation
        .as_deref()
        .is_some_and(|message| message.contains("\"items\" must be a single schema object")),
      "unexpected violation: {violation:?}"
    );
  }

  #[test]
  fn rejects_unsupported_keywords() {
    for keyword in [
      "allOf",
      "not",
      "if",
      "then",
      "else",
      "dependentRequired",
      "dependentSchemas",
    ] {
      let mut schema = json!({
        "type": "object",
        "properties": {
          "data": { "type": "object", "properties": {} },
        },
      });
      if let Some(Value::Object(properties)) = schema.get_mut("properties")
        && let Some(Value::Object(data)) = properties.get_mut("data")
      {
        data.insert(keyword.to_string(), Value::Array(Vec::new()));
      }
      assert_eq!(
        find_strict_schema_violation(Some(&schema)),
        Some(format!(
          "Invalid JSON schema at \"properties.data\": \"{keyword}\" is not supported for JSON extraction."
        ))
      );
    }
  }

  #[test]
  fn rejects_one_of_when_any_of_is_also_present() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "slot": {
            "anyOf": [{ "type": "string" }],
            "oneOf": [{ "type": "number" }],
          },
        },
      }))),
      Some(
        "Invalid JSON schema at \"properties.slot\": \"oneOf\" is not supported for JSON extraction."
          .to_string()
      )
    );
  }

  #[test]
  fn rejects_non_object_properties_and_non_array_any_of() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": { "data": { "type": "object", "properties": ["a", "b"] } },
      }))),
      Some(
        "Invalid JSON schema at \"properties.data\": \"properties\" must be an object, got [\"a\",\"b\"]."
          .to_string()
      )
    );
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": { "slot": { "anyOf": { "type": "string" } } },
      }))),
      Some(
        "Invalid JSON schema at \"properties.slot\": \"anyOf\" must be an array, got {\"type\":\"string\"}."
          .to_string()
      )
    );
  }

  #[test]
  fn ignores_additional_properties_schemas_next_to_properties() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": { "name": { "type": "string" } },
        "additionalProperties": { "type": "array" },
      }))),
      None
    );
  }

  #[test]
  fn rejects_typed_dictionaries() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "prices": { "type": "object", "additionalProperties": { "type": "number" } },
        },
      }))),
      Some(
        "Invalid JSON schema at \"properties.prices\": objects must list their \"properties\"; a dictionary described only by \"additionalProperties\" is not supported for JSON extraction."
          .to_string()
      )
    );
  }

  #[test]
  fn rejects_type_names_that_are_not_json_schema_types() {
    let violation = find_strict_schema_violation(Some(&json!({
      "type": "object",
      "properties": { "level": { "type": "enum", "enum": ["a", "b"] } },
    })));
    assert!(
      violation
        .as_deref()
        .is_some_and(|message| message.contains("\"type\" must be one of"))
    );
    let violation = find_strict_schema_violation(Some(&json!({
      "type": "object",
      "properties": { "title": { "type": { "type": "string" } } },
    })));
    assert!(
      violation
        .as_deref()
        .is_some_and(|message| message.contains("\"type\" must be one of"))
    );
  }

  #[test]
  fn rejects_shorthand_property_values() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({ "status": "string", "price": "string" }))),
      Some(
        "Invalid JSON schema at \"properties.status\": expected a schema object, got \"string\"."
          .to_string()
      )
    );
  }

  #[test]
  fn rejects_nested_schemas_without_a_type() {
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": { "metadata": {} },
      }))),
      Some("Invalid JSON schema at \"properties.metadata\": missing \"type\".".to_string())
    );
  }

  // --- normalizeSchemaForOpenAI / validateSchemaForOpenAI ------------------

  #[test]
  fn normalize_schema_for_openai_fixes_required_and_additional_properties() {
    let result = normalize_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": { "a": { "type": "string" }, "b": { "type": "number" } },
      "required": ["a", "missing"],
      "additionalProperties": true,
    })))
    .unwrap_or(Value::Null);
    assert_eq!(result.get("required"), Some(&json!(["a"])));
    assert!(result.get("additionalProperties").is_none());
  }

  #[test]
  fn normalize_schema_for_openai_drops_a_required_no_property_has() {
    let result = normalize_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": { "a": { "type": "string" } },
      "required": ["zzz"],
    })))
    .unwrap_or(Value::Null);
    assert!(result.get("required").is_none());
  }

  #[test]
  fn normalize_schema_for_openai_preserves_ref_nodes() {
    let result = normalize_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": { "node": { "$ref": "#/$defs/node", "description": "x" } },
      "required": ["node"],
    })))
    .unwrap_or(Value::Null);
    assert_eq!(
      result.get("properties").and_then(|p| p.get("node")),
      Some(&json!({ "$ref": "#/$defs/node", "description": "x" }))
    );
  }

  #[test]
  fn normalize_schema_for_openai_normalizes_defs_entries() {
    let result = normalize_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": { "a": { "type": "string" } },
      "$defs": {
        "node": {
          "type": "object",
          "properties": { "b": { "type": "string" } },
          "required": ["ghost"],
        },
      },
    })))
    .unwrap_or(Value::Null);
    // the def's required list references no property, so it is dropped
    assert_eq!(
      result.get("$defs").and_then(|d| d.get("node")),
      Some(&json!({
        "type": "object",
        "properties": { "b": { "type": "string" } },
      }))
    );
  }

  #[test]
  fn normalize_schema_for_openai_keeps_non_object_types() {
    let input = json!({ "type": "array", "items": { "type": "string" } });
    assert_eq!(normalize_schema_for_openai(Some(&input)), Some(input));
    assert_eq!(normalize_schema_for_openai(None), None);
  }

  #[test]
  fn validate_schema_for_openai_rejects_schema_less_dictionaries() {
    assert!(!validate_schema_for_openai(Some(&json!({
      "type": "object",
      "additionalProperties": true,
    }))));
    assert!(!validate_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": {
        "nested": { "type": "object", "additionalProperties": true },
      },
    }))));
  }

  #[test]
  fn validate_schema_for_openai_accepts_supported_and_missing_schemas() {
    assert!(validate_schema_for_openai(None));
    assert!(validate_schema_for_openai(Some(&Value::Null)));
    assert!(validate_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": { "a": { "type": "string" } },
    }))));
    // $ref subtrees are skipped; the definition itself is still checked.
    assert!(validate_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": { "n": { "$ref": "#/$defs/n" } },
      "$defs": { "n": { "type": "object", "properties": { "x": { "type": "string" } } } },
    }))));
    assert!(!validate_schema_for_openai(Some(&json!({
      "type": "object",
      "properties": { "n": { "$ref": "#/$defs/n" } },
      "$defs": { "n": { "type": "object", "additionalProperties": true } },
    }))));
    // patternProperties counts as properties.
    assert!(validate_schema_for_openai(Some(&json!({
      "type": "object",
      "patternProperties": { ".": { "type": "string" } },
      "additionalProperties": true,
    }))));
  }

  // --- llmExtract.ts helpers ------------------------------------------------

  #[test]
  fn remove_default_property_strips_unsupported_keywords() {
    let result = remove_default_property(&json!({
      "type": "object",
      "properties": {
        "a": { "type": "string", "default": "x", "format": "date" },
        "b": { "type": "number", "minimum": 0 },
      },
      "default": {},
    }));
    assert_eq!(
      result,
      json!({
        "type": "object",
        "properties": {
          "a": { "type": "string" },
          "b": { "type": "number" },
        },
      })
    );
  }

  #[test]
  fn normalize_schema_requires_every_property_and_closes_objects() {
    let result = normalize_schema(&json!({
      "type": "object",
      "properties": {
        "a": { "type": "string" },
        "nested": { "type": "object", "properties": { "b": { "type": "number" } } },
      },
    }));
    assert_eq!(
      result,
      json!({
        "type": "object",
        "properties": {
          "a": { "type": "string" },
          "nested": {
            "type": "object",
            "properties": { "b": { "type": "number" } },
            "required": ["b"],
            "additionalProperties": false,
          },
        },
        "required": ["a", "nested"],
        "additionalProperties": false,
      })
    );
  }

  #[test]
  fn normalize_schema_normalizes_array_items() {
    let result = normalize_schema(&json!({
      "type": "array",
      "items": { "type": "object", "properties": { "a": { "type": "string" } } },
    }));
    assert_eq!(
      result.get("items").and_then(|i| i.get("required")),
      Some(&json!(["a"]))
    );
  }

  #[test]
  fn detect_recursive_schema_flags_refs_and_defs() {
    assert!(!detect_recursive_schema(None));
    assert!(!detect_recursive_schema(Some(&json!({ "type": "object" }))));
    assert!(detect_recursive_schema(Some(&json!({
      "type": "object",
      "properties": { "a": { "$ref": "#/$defs/x" } },
    }))));
    assert!(detect_recursive_schema(Some(&json!({
      "type": "object",
      "properties": {},
      "$defs": { "x": { "type": "string" } },
    }))));
  }

  // --- requested fixture coverage: nested optional, nullable, union, unsupported

  #[test]
  fn nested_optional_fields_are_normalized_and_validated() {
    let input = json!({
      "type": "object",
      "properties": {
        "name": { "type": "string" },
        "address": {
          "type": "object",
          "properties": {
            "city": { "type": "string" },
            "zip": { "type": "string" },
          },
          "required": ["city"],
        },
      },
      "required": ["name"],
    });
    // Strict conversion makes every nested property required and closes every object.
    let normalized = normalize_schema(&input);
    assert_eq!(
      normalized,
      json!({
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "address": {
            "type": "object",
            "properties": {
              "city": { "type": "string" },
              "zip": { "type": "string" },
            },
            "required": ["city", "zip"],
            "additionalProperties": false,
          },
        },
        "required": ["name", "address"],
        "additionalProperties": false,
      })
    );
    assert_eq!(find_strict_schema_violation(Some(&normalized)), None);

    // Client validation enforces the strict normalized schema.
    assert!(
      validate_json_schema(
        &normalized,
        &json!({"name": "Ada", "address": {"city": "London", "zip": "N1"}})
      )
      .is_ok()
    );
    let missing_nested_optional = validate_json_schema(
      &normalized,
      &json!({"name": "Ada", "address": {"city": "London"}}),
    )
    .expect_err("missing nested optional must fail strict validation");
    assert!(
      missing_nested_optional.contains("properties.address")
        && missing_nested_optional.contains("zip"),
      "unexpected: {missing_nested_optional}"
    );
    let extra_nested = validate_json_schema(
      &normalized,
      &json!({"name": "Ada", "address": {"city": "London", "zip": "N1", "country": "UK"}}),
    )
    .expect_err("extra nested property must fail strict validation");
    assert!(
      extra_nested.contains("unexpected property \"country\""),
      "unexpected: {extra_nested}"
    );
  }

  #[test]
  fn nullable_and_null_unions_are_preserved_and_validated() {
    // normalizeSchemaKeywords lowercases and keeps type arrays intact.
    let schema = json!({
      "type": "Object",
      "properties": {
        "title": { "type": ["String", "Null"] },
        "openApi": { "type": "String", "nullable": true },
        "address": {
          "type": ["object", "null"],
          "properties": { "city": { "type": "string" } }
        }
      },
      "required": ["title"],
    });
    let keywords = normalize_schema_keywords(&schema);
    assert_eq!(
      keywords.pointer("/properties/title/type"),
      Some(&json!(["string", "null"]))
    );
    let normalized = normalize_schema(&keywords);
    assert_eq!(
      normalized.pointer("/properties/address/required"),
      Some(&json!(["city"]))
    );
    assert_eq!(
      normalized.pointer("/properties/address/additionalProperties"),
      Some(&json!(false))
    );
    assert_eq!(find_strict_schema_violation(Some(&normalized)), None);

    assert!(
      validate_json_schema(
        &normalized,
        &json!({"title": null, "openApi": "x", "address": null})
      )
      .is_ok()
    );
    assert!(
      validate_json_schema(
        &normalized,
        &json!({"title": "Listing", "openApi": "x", "address": {"city": "Paris"}})
      )
      .is_ok()
    );
    let wrong = validate_json_schema(
      &normalized,
      &json!({"title": 3, "openApi": "x", "address": null}),
    )
    .expect_err("number is not a nullable string");
    assert!(
      wrong.contains("expected type [\"string\",\"null\"]"),
      "unexpected: {wrong}"
    );
    // Nullable root arrays are accepted by strict mode and validate items.
    let root_array = json!({
      "type": ["array", "null"],
      "items": { "type": "string" },
    });
    assert_eq!(find_strict_schema_violation(Some(&root_array)), None);
    assert!(validate_json_schema(&root_array, &json!(null)).is_ok());
    assert!(validate_json_schema(&root_array, &json!(["a", "b"])).is_ok());
    assert!(validate_json_schema(&root_array, &json!(["a", 2])).is_err());
  }

  #[test]
  fn unions_are_converted_to_any_of_and_validated_with_paths() {
    let schema = json!({
      "type": "object",
      "properties": {
        "slot": { "oneOf": [{ "type": "String" }, { "type": "Number" }] },
        "price": { "anyOf": [{ "type": "number" }, { "type": "null" }] },
      },
    });
    let keywords = normalize_schema_keywords(&schema);
    assert_eq!(
      keywords.pointer("/properties/slot"),
      Some(&json!({"anyOf": [{"type": "string"}, {"type": "number"}]}))
    );
    assert_eq!(find_strict_schema_violation(Some(&keywords)), None);
    assert!(validate_json_schema(&keywords, &json!({"slot": "a", "price": null})).is_ok());
    assert!(validate_json_schema(&keywords, &json!({"slot": 2, "price": 1.5})).is_ok());
    let invalid = validate_json_schema(&keywords, &json!({"slot": true, "price": 1}))
      .expect_err("boolean is not in the string|number union");
    assert!(invalid.contains("anyOf"), "unexpected: {invalid}");

    // A root union is rejected outright by strict mode.
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "anyOf": [{ "type": "object", "properties": {} }, { "type": "null" }],
      }))),
      Some(
        "Invalid JSON schema: the root must be an object or array schema, not \"anyOf\"."
          .to_string()
      )
    );
    // A union branch violation is reported with its anyOf path.
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "slot": {
            "anyOf": [
              { "type": "string" },
              { "type": "object", "properties": { "n": { "type": "array" } } },
            ],
          },
        },
      }))),
      Some(
        "Invalid JSON schema at \"properties.slot.anyOf.1.properties.n\": arrays must define \"items\"."
          .to_string()
      )
    );
  }

  #[test]
  fn unsupported_schema_constructs_are_refused_with_the_upstream_message() {
    // allOf / not / if-then-else / dependencies / typed dictionaries / tuple items.
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "name": { "type": "string" },
          "data": { "type": "object", "properties": {}, "allOf": [{ "type": "object" }] },
        },
      }))),
      Some(
        "Invalid JSON schema at \"properties.data\": \"allOf\" is not supported for JSON extraction."
          .to_string()
      )
    );
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "prices": { "type": "object", "additionalProperties": { "type": "number" } },
        },
      }))),
      Some(
        "Invalid JSON schema at \"properties.prices\": objects must list their \"properties\"; a dictionary described only by \"additionalProperties\" is not supported for JSON extraction."
          .to_string()
      )
    );
    assert_eq!(
      find_strict_schema_violation(Some(&json!({
        "type": "object",
        "properties": {
          "row": { "type": "array", "items": [{ "type": "string" }] },
        },
      }))),
      Some(
        "Invalid JSON schema at \"properties.row\": \"items\" must be a single schema object, got [{\"type\":\"string\"}]."
          .to_string()
      )
    );
    // Validator ignores unknown/annotation keywords just like the SDK conversion.
    assert!(
      validate_json_schema(
        &json!({
          "type": "object",
          "properties": { "a": { "type": "string", "description": "x", "format": "date" } },
          "required": ["a"],
          "additionalProperties": false,
        }),
        &json!({"a": "2026-01-01"})
      )
      .is_ok()
    );
  }

  #[test]
  fn validator_resolves_local_refs_and_checks_numbers() {
    let schema = json!({
      "type": "object",
      "properties": {
        "node": { "$ref": "#/$defs/node" },
        "count": { "type": "integer" },
        "status": { "type": "string", "enum": ["open", "closed"] },
      },
      "required": ["node", "count", "status"],
      "$defs": {
        "node": {
          "type": "object",
          "properties": { "label": { "type": "string" } },
          "required": ["label"],
          "additionalProperties": false,
        },
      },
    });
    assert!(
      validate_json_schema(
        &schema,
        &json!({"node": {"label": "x"}, "count": 2, "status": "open"})
      )
      .is_ok()
    );
    assert!(
      validate_json_schema(
        &schema,
        &json!({"node": {"label": "x"}, "count": 2.5, "status": "open"})
      )
      .is_err()
    );
    assert!(
      validate_json_schema(
        &schema,
        &json!({"node": {"label": 1}, "count": 2, "status": "open"})
      )
      .is_err()
    );
    assert!(
      validate_json_schema(
        &schema,
        &json!({"node": {"label": "x"}, "count": 2, "status": "unknown"})
      )
      .is_err()
    );
  }
}
