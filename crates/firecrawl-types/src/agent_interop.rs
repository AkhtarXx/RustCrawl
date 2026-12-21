//! Optional metadata for trusted server integrations. Parsing a value does
//! not grant access to higher concurrency, a cache or special billing.
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentInterop {
  pub should_bill: Option<bool>,
  pub request_id: Option<String>,
  pub boost_concurrency: Option<bool>,
}

/// Malformed optional fields are omitted independently of valid siblings.
pub fn read_agent_interop(body: &Value) -> Option<AgentInterop> {
  let fields = body.get("__agentInterop")?.as_object()?;
  Some(AgentInterop {
    should_bill: fields.get("shouldBill").and_then(Value::as_bool),
    request_id: fields
      .get("requestId")
      .and_then(Value::as_str)
      .map(str::to_owned),
    boost_concurrency: fields.get("boostConcurrency").and_then(Value::as_bool),
  })
}

#[derive(Clone, Copy, Debug)]
pub enum BooleanField {
  AgentIndexOnly,
  Lockdown,
  ExperimentalCache,
  DomainTools,
  Highlights,
  UseIndex,
  IgnoreCache,
}
impl BooleanField {
  pub fn read(self, source: &Value) -> Option<bool> {
    source
      .get(match self {
        Self::AgentIndexOnly => "agentIndexOnly",
        Self::Lockdown => "lockdown",
        Self::ExperimentalCache => "__experimental_cache",
        Self::DomainTools => "domainTools",
        Self::Highlights => "highlights",
        Self::UseIndex => "useIndex",
        Self::IgnoreCache => "ignoreCache",
      })?
      .as_bool()
  }
  pub fn enabled(self, source: &Value) -> bool {
    self.read(source) == Some(true)
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Highlights {
  Enabled(bool),
  Options { max_characters: Option<u64> },
}

pub fn read_search_highlights(source: &Value) -> Option<Highlights> {
  let value = source.get("highlights")?;
  if let Some(on) = value.as_bool() {
    return Some(Highlights::Enabled(on));
  }
  let max_characters = match value.as_object()?.get("maxCharacters") {
    None => None,
    Some(value) => Some(
      value
        .as_u64()
        .filter(|v| (1..=9_007_199_254_740_991).contains(v))?,
    ),
  };
  Some(Highlights::Options { max_characters })
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  #[test]
  fn fields_are_soft_optional_and_cannot_coerce_strings() {
    let input = json!({"__agentInterop":{"requestId":"job", "boostConcurrency":"true","shouldBill":false},
      "ignoreCache":true, "useIndex":"true"});
    assert_eq!(
      read_agent_interop(&input),
      Some(AgentInterop {
        request_id: Some("job".into()),
        should_bill: Some(false),
        boost_concurrency: None
      })
    );
    assert!(BooleanField::IgnoreCache.enabled(&input));
    assert!(!BooleanField::UseIndex.enabled(&input));
    assert!(read_agent_interop(&json!({"__agentInterop":[]})).is_none());
  }
  #[test]
  fn highlights_validate_booleans_and_positive_integer_limits() {
    for invalid in [json!(null), json!(0), json!(-1), json!(2.5), json!("7")] {
      assert!(read_search_highlights(&json!({"highlights":{"maxCharacters":invalid}})).is_none());
    }
    assert_eq!(
      read_search_highlights(&json!({"highlights":false})),
      Some(Highlights::Enabled(false))
    );
    assert_eq!(
      read_search_highlights(&json!({"highlights":{"maxCharacters":7}})),
      Some(Highlights::Options {
        max_characters: Some(7)
      })
    );
    assert_eq!(
      read_search_highlights(&json!({"highlights":{}})),
      Some(Highlights::Options {
        max_characters: None
      })
    );
  }
}
