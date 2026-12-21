//! Optional scalar abstention for strict JSON output. Only the model-facing
//! schema changes. Caller-provided nullable fields retain their original nulls.
use serde_json::{Map, Value};

fn references(schema: &Value) -> bool {
  match schema {
    Value::Object(obj) => obj.iter().any(|(k, v)| {
      matches!(k.as_str(), "$ref" | "$recursiveRef" | "$dynamicRef") || references(v)
    }),
    Value::Array(items) => items.iter().any(references),
    _ => false,
  }
}

fn object_root(map: &Map<String, Value>) -> bool {
  match map.get("type") {
    Some(v) => v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("object")),
    None => map.iter().all(|(k, v)| match k.as_str() {
      "$schema" | "$id" | "$comment" | "title" | "description" => v.is_string(),
      "required" => v.is_array(),
      "properties" => v.is_object() && !v.get("type").is_some_and(Value::is_string),
      "additionalProperties" => v.is_boolean(),
      _ => false,
    }),
  }
}

fn wire_type(field: &Value) -> Option<Value> {
  let map = field.as_object()?;
  if [
    "$ref",
    "enum",
    "const",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "properties",
    "items",
  ]
  .iter()
  .any(|k| map.contains_key(*k))
    || map.get("nullable").and_then(Value::as_bool) == Some(true)
  {
    return None;
  }
  let types = match map.get("type")? {
    Value::Array(values) if !values.is_empty() => values.as_slice(),
    v => std::slice::from_ref(v),
  };
  let mut normalized = Vec::new();
  for item in types {
    let ty = item.as_str()?.to_ascii_lowercase();
    if !matches!(ty.as_str(), "string" | "number" | "integer") {
      return None;
    }
    let ty = Value::String(ty);
    if !normalized.contains(&ty) {
      normalized.push(ty);
    }
  }
  normalized.push(Value::from("null"));
  Some(Value::Array(normalized))
}

pub(crate) fn prepare(schema: &mut Value) -> Vec<String> {
  let mut keys = Vec::new();
  if references(schema) {
    return keys;
  }
  let Some(root) = schema.as_object_mut() else {
    return keys;
  };
  if !object_root(root)
    || ["anyOf", "oneOf", "allOf", "not"]
      .iter()
      .any(|k| root.contains_key(*k))
  {
    return keys;
  }
  let required = root
    .get("required")
    .and_then(Value::as_array)
    .cloned()
    .unwrap_or_default();
  if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
    for (key, field) in properties {
      if !required.iter().any(|v| v.as_str() == Some(key))
        && let Some(ty) = wire_type(field)
        && let Some(t) = field.get_mut("type")
      {
        *t = ty;
        keys.push(key.clone());
      }
    }
  }
  keys
}

pub(crate) fn restore(value: &mut Value, keys: &[String]) {
  if let Some(obj) = value.as_object_mut() {
    for key in keys {
      if obj.get(key).is_some_and(Value::is_null) {
        obj.remove(key);
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn removes_only_synthetic_nulls() {
    let mut schema = json!({"type":"object","required":["title"],"properties":{
      "title":{"type":"string"},"score":{"type":"number"},"price":{"type":["integer","number"]},
      "comment":{"type":["string","null"]},"tag":{"type":"string","enum":["x"]},"paid":{"type":"boolean"}
    }});
    let keys = prepare(&mut schema);
    assert_eq!(keys.len(), 2);
    assert_eq!(
      schema.pointer("/properties/score/type"),
      Some(&json!(["number", "null"]))
    );
    assert_eq!(
      schema.pointer("/properties/price/type"),
      Some(&json!(["integer", "number", "null"]))
    );
    let mut data =
      json!({"title":"Notes","score":null,"price":0,"comment":null,"tag":"x","paid":false});
    restore(&mut data, &keys);
    assert_eq!(
      data,
      json!({"title":"Notes","price":0,"comment":null,"tag":"x","paid":false})
    );
  }
  #[test]
  fn skips_references_compositions_and_nested_types() {
    for mut schema in [
      json!({"properties":{"name":{"type":"string"},"child":{"$ref":"#/$defs/X"}}}),
      json!({"type":"object","anyOf":[],"properties":{"name":{"type":"string"}}}),
      json!({"properties":{"child":{"type":"object","properties":{"name":{"type":"string"}}}}}),
    ] {
      let original = schema.clone();
      assert!(prepare(&mut schema).is_empty());
      assert_eq!(schema, original);
    }
  }
}
