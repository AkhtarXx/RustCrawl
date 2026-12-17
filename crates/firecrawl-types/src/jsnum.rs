//! JSON number coercion with JS `Number` semantics, for fields the original
//! types as `z.number()` — a schema-valid body may carry `5`, `5.0`, or even
//! `"5"`, and round-tripping through serde_json keeps integral values as
//! floats. These deserializers accept all of those where the port stores an
//! integer.

use serde::{Deserialize, Deserializer, de::Error as _};

/// Coerces a JSON value to `u32` the way the original's `Number(x)` paths do:
/// integers and integral floats pass through, fractional values truncate
/// (JS's `Number -> |0` coercion), numeric strings parse, anything else is
/// a type error. Out-of-range values saturate to `u32::MAX` like a JS
/// `>>> 0` wrap (they cannot be negative: negatives fail instead).
fn u32_from_value(value: serde_json::Value) -> Result<u32, String> {
  match value {
    serde_json::Value::Number(number) => {
      if let Some(int) = number.as_u64() {
        u32::try_from(int).map_err(|_| format!("number out of range: {int}"))
      } else if let Some(float) = number.as_f64() {
        if !float.is_finite() || float < 0.0 {
          Err(format!("not a valid count: {float}"))
        } else {
          let truncated = float.trunc();
          if truncated >= u32::MAX as f64 {
            Ok(u32::MAX)
          } else {
            Ok(truncated as u32)
          }
        }
      } else {
        Err("not a finite number".to_string())
      }
    }
    serde_json::Value::String(text) => {
      let trimmed = text.trim();
      let parsed: f64 = trimmed
        .parse()
        .map_err(|_| format!("not a number: {text}"))?;
      let truncated = parsed.trunc();
      if parsed < 0.0 || !parsed.is_finite() {
        Err(format!("not a valid count: {text}"))
      } else if truncated >= u32::MAX as f64 {
        Ok(u32::MAX)
      } else {
        Ok(truncated as u32)
      }
    }
    other => Err(format!("expected a number, got {other}")),
  }
}

/// `#[serde(deserialize_with = "firecrawl_types::jsnum::u32")]`
pub fn u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
  D: Deserializer<'de>,
{
  let value = serde_json::Value::deserialize(deserializer)?;
  u32_from_value(value).map_err(D::Error::custom)
}

/// Tolerant `Option<u32>`: `null`, absent, and any
/// [`u32`]-acceptable value.
pub fn option_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
  D: Deserializer<'de>,
{
  let value = Option::<serde_json::Value>::deserialize(deserializer)?;
  match value {
    None => Ok(None),
    Some(value) => u32_from_value(value).map(Some).map_err(D::Error::custom),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde::Deserialize;

  #[derive(Debug, Deserialize)]
  struct Fixture {
    #[serde(deserialize_with = "u32")]
    count: u32,
    #[serde(default, deserialize_with = "option_u32")]
    maybe: Option<u32>,
  }

  #[test]
  fn accepts_js_number_spellings() {
    let a: Fixture = serde_json::from_str(r#"{"count": 5}"#).expect("int");
    let b: Fixture = serde_json::from_str(r#"{"count": 5.0}"#).expect("float");
    let c: Fixture = serde_json::from_str(r#"{"count": "5"}"#).expect("string");
    let d: Fixture = serde_json::from_str(r#"{"count": 5.9, "maybe": 30.0}"#).expect("frac");
    assert_eq!((a.count, b.count, c.count, d.count), (5, 5, 5, 5));
    assert_eq!(d.maybe, Some(30));
  }

  #[test]
  fn rejects_non_numbers() {
    assert!(serde_json::from_str::<Fixture>(r#"{"count": "abc"}"#).is_err());
    assert!(serde_json::from_str::<Fixture>(r#"{"count": -1}"#).is_err());
    assert!(serde_json::from_str::<Fixture>(r#"{"count": null}"#).is_err());
  }
}
