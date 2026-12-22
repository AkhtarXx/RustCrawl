//! The CODE|JSON form stored in Firecrawl job failure reasons.

use serde_json::{Map, Value};
use std::borrow::Cow;

const MAX_BYTES: usize = 90 * 1024;
const SHORTENED_LENGTH: usize = 4096;
const UNKNOWN_CODE: &str = "UNKNOWN_ERROR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportedFailure {
  pub code: String,
  /// Extra fields are carried across versions, including unknown codes.
  pub payload: Map<String, Value>,
}

fn valid_code(code: &str) -> bool {
  !code.is_empty() && !code.contains('|') && !code.chars().any(char::is_whitespace)
}

fn shortened(text: &str) -> Cow<'_, str> {
  let mut units = 0;
  for (index, ch) in text.char_indices() {
    units += ch.len_utf16();
    if units > SHORTENED_LENGTH {
      return Cow::Owned(format!("{}... [truncated]", &text[..index]));
    }
  }
  Cow::Borrowed(text)
}

impl TransportedFailure {
  pub fn parse(reason: &str) -> Option<Self> {
    let (code, json) = reason.split_once('|')?;
    if !valid_code(code) {
      return None;
    }
    let payload: Map<String, Value> = serde_json::from_str(json).ok()?;
    payload.get("message")?.as_str()?;
    Some(Self {
      code: code.to_owned(),
      payload,
    })
  }

  pub fn for_message(code: &str, message: &str) -> Self {
    let payload = Map::from_iter([("message".to_owned(), Value::String(message.to_owned()))]);
    Self {
      code: code.to_owned(),
      payload,
    }
  }

  /// Render a decodable reason that every queue backend can store whole.
  pub fn serialize(mut self) -> String {
    let render = |code: &str, fields: &Map<String, Value>| {
      let fields = serde_json::to_string(fields)
        .unwrap_or_else(|_| r#"{"message":"The thrown value could not be read"}"#.to_owned());
      format!("{code}|{fields}")
    };
    if valid_code(&self.code) && self.payload.get("message").is_some_and(Value::is_string) {
      let serialized = render(&self.code, &self.payload);
      if serialized.len() <= MAX_BYTES {
        return serialized;
      }
      for key in ["stack", "message"] {
        if let Some(Value::String(text)) = self.payload.get_mut(key) {
          *text = shortened(text).into_owned();
        }
        let serialized = render(&self.code, &self.payload);
        if serialized.len() <= MAX_BYTES {
          return serialized;
        }
      }
      self.payload.remove("cause");
      let serialized = render(&self.code, &self.payload);
      if serialized.len() <= MAX_BYTES {
        return serialized;
      }
      for value in self.payload.values_mut() {
        if let Value::String(text) = value {
          *text = shortened(text).into_owned();
        }
      }
      let serialized = render(&self.code, &self.payload);
      if serialized.len() <= MAX_BYTES {
        return serialized;
      }
    }
    let message = self
      .payload
      .get("message")
      .and_then(Value::as_str)
      .unwrap_or("The thrown value could not be read");
    let mut fallback = Self::for_message(UNKNOWN_CODE, shortened(message).as_ref());
    if let Some(stack) = self.payload.get("stack").and_then(Value::as_str) {
      fallback
        .payload
        .insert("stack".into(), Value::String(shortened(stack).into_owned()));
    }
    render(&fallback.code, &fallback.payload)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn queue_reason_keeps_unknown_codes_and_structured_causes() {
    let raw = r#"FUTURE|{"message":"value|message","cause":{"code":"provider"}} "#;
    let error = TransportedFailure::parse(raw).expect("valid error");
    assert_eq!(error.code, "FUTURE");
    assert_eq!(error.payload["cause"]["code"], "provider");
    assert_eq!(
      TransportedFailure::parse(&error.clone().serialize()),
      Some(error)
    );
    assert!(TransportedFailure::parse(r#"not a code|{"message":"plain"}"#).is_none());
  }

  #[test]
  fn queue_reason_stays_intact_after_utf16_shortening_and_utf8_escaping() {
    let long = format!("{}😀{}", "x".repeat(4095), "\0".repeat(35000));
    let error = TransportedFailure::for_message("SCRAPE_TIMEOUT", &long);
    let wire = error.serialize();
    assert!(wire.len() <= MAX_BYTES);
    let decoded = TransportedFailure::parse(&wire).expect("valid error");
    assert_eq!(decoded.code, "SCRAPE_TIMEOUT");
    assert_eq!(
      decoded.payload["message"],
      format!("{}... [truncated]", "x".repeat(4095))
    );
  }
}
