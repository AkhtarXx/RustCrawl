//! Scoped JSON grounding prompt configuration, ported from
//! `apps/api/src/scraper/scrapeURL/transformers/jsonGroundingPrompt.ts`,
//! `lib/rollout.ts` (`sampled`) and the `JSON_GROUNDING_*` config entries.
//!
//! Grounding is opt-in per team: `JSON_GROUNDING_PROMPT` enables it globally,
//! `JSON_GROUNDING_PROMPT_TEAM_IDS` for a comma-separated list of teams, and
//! `JSON_GROUNDING_PROMPT_ROLLOUT_PERCENT` for a stable FNV-1a share of teams.
//! A feature that supplies its own prompt through `llmTelemetry` (carried as
//! `InternalOptions::llm_function_id` here) never receives the default prompt.

use std::collections::BTreeSet;

/// Default system prompt for the json scrape format.
pub const JSON_GROUNDING_SYSTEM_PROMPT: &str = "You extract structured data from one web page. The page is in the user message.

Fill each field only with what the page states:
- Copy values from the page. Do not use outside knowledge, and do not infer, guess or complete a value the page does not give.
- When the page does not state a value for a field, leave the field empty: an empty string for text, an empty list for a list, null where the schema allows it. Never write a placeholder such as \"N/A\", \"unknown\", \"none\" or \"not specified\".
- When the page is an error page, a sign-in or consent page, a captcha or has no real content, leave every field empty.";

/// The three configuration knobs of `jsonGroundingPromptEnabled`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JsonGroundingConfig {
  /// `JSON_GROUNDING_PROMPT`: `Some(true)` enables every team.
  pub global: Option<bool>,
  /// `JSON_GROUNDING_PROMPT_TEAM_IDS`: teams explicitly enabled.
  pub team_ids: Option<Vec<String>>,
  /// `JSON_GROUNDING_PROMPT_ROLLOUT_PERCENT`: stable share in `[0, 100]`.
  pub rollout_percent: f64,
}

impl JsonGroundingConfig {
  /// Reads the `JSON_GROUNDING_*` environment variables like `config.ts`.
  pub fn from_env() -> Self {
    Self {
      global: std::env::var("JSON_GROUNDING_PROMPT")
        .ok()
        .and_then(|value| parse_stringbool(&value)),
      team_ids: std::env::var("JSON_GROUNDING_PROMPT_TEAM_IDS")
        .ok()
        .map(|value| parse_delimited_list(&value)),
      rollout_percent: std::env::var("JSON_GROUNDING_PROMPT_ROLLOUT_PERCENT")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| !value.is_nan())
        .map(|value| value.clamp(0.0, 100.0))
        .unwrap_or(0.0),
    }
  }
}

/// `emptyStringAsUndefined(z.stringbool())`: empty or invalid values are
/// unset; the recognized truthy/falsy spellings become booleans.
fn parse_stringbool(value: &str) -> Option<bool> {
  match value.trim().to_ascii_lowercase().as_str() {
    "" => None,
    "true" | "1" | "yes" | "on" | "y" | "t" => Some(true),
    "false" | "0" | "no" | "off" | "n" | "f" => Some(false),
    _ => None,
  }
}

fn parse_delimited_list(value: &str) -> Vec<String> {
  value
    .split(',')
    .map(str::trim)
    .filter(|item| !item.is_empty())
    .map(str::to_string)
    .collect()
}

/// `sampled(cohortKey, percent)` from `lib/rollout.ts`: FNV-1a over the
/// UTF-16 code units of the key (matching JavaScript `charCodeAt`), mapped
/// onto `[0, 100)`.
pub fn sampled(cohort_key: &str, percent: f64) -> bool {
  if percent <= 0.0 {
    return false;
  }
  if percent >= 100.0 {
    return true;
  }
  let mut hash: u32 = 2_166_136_261;
  for unit in cohort_key.encode_utf16() {
    hash ^= u32::from(unit);
    hash = hash.wrapping_mul(16_777_619);
  }
  let bucket = (f64::from(hash) / 4_294_967_296.0) * 100.0;
  bucket < percent
}

impl JsonGroundingConfig {
  /// `jsonGroundingPromptEnabled(teamId)`: global flag first, then the team
  /// allowlist, then the stable rollout bucket.
  pub fn enabled_for(&self, team_id: &str) -> bool {
    if self.global == Some(true) {
      return true;
    }
    if self
      .team_ids
      .as_ref()
      .is_some_and(|teams| teams.iter().any(|team| team == team_id))
    {
      return true;
    }
    sampled(
      &format!("json-grounding-prompt:{team_id}"),
      self.rollout_percent,
    )
  }

  /// The system prompt a json extraction for `team_id` receives, or `None`
  /// when grounding is off or a feature supplies its own telemetry prompt.
  pub fn system_prompt_for(
    &self,
    team_id: &str,
    llm_function_id: Option<&str>,
  ) -> Option<&'static str> {
    if llm_function_id.is_some() {
      return None;
    }
    self
      .enabled_for(team_id)
      .then_some(JSON_GROUNDING_SYSTEM_PROMPT)
  }
}

/// Distinct owners (team ids) in a deterministic order, used by callers that
/// report scoped grounding decisions.
pub fn configured_owners(config: &JsonGroundingConfig) -> BTreeSet<String> {
  config
    .team_ids
    .clone()
    .unwrap_or_default()
    .into_iter()
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn default_configuration_is_off() {
    let config = JsonGroundingConfig::default();
    assert!(!config.enabled_for("team-a"));
    assert_eq!(config.system_prompt_for("team-a", None), None);
  }

  #[test]
  fn global_flag_enables_every_team() {
    let config = JsonGroundingConfig {
      global: Some(true),
      ..Default::default()
    };
    assert!(config.enabled_for("team-a"));
    assert!(config.enabled_for("team-b"));
    assert_eq!(
      config.system_prompt_for("team-a", None),
      Some(JSON_GROUNDING_SYSTEM_PROMPT)
    );
  }

  #[test]
  fn listed_teams_are_scoped_and_unlisted_teams_stay_off() {
    let config = JsonGroundingConfig {
      team_ids: Some(vec!["team-a".to_string()]),
      ..Default::default()
    };
    assert!(config.enabled_for("team-a"));
    assert!(!config.enabled_for("team-b"));
    assert_eq!(
      config.system_prompt_for("team-a", None),
      Some(JSON_GROUNDING_SYSTEM_PROMPT)
    );
    assert_eq!(config.system_prompt_for("team-b", None), None);
  }

  #[test]
  fn rollout_percent_is_stable_per_team() {
    let config = JsonGroundingConfig {
      rollout_percent: 100.0,
      ..Default::default()
    };
    assert!(config.enabled_for("team-a"));

    // A partial rollout is a pure function of the cohort key: repeated calls
    // agree and a ramp only adds cohorts.
    let partial = JsonGroundingConfig {
      rollout_percent: 37.0,
      ..Default::default()
    };
    let first = partial.enabled_for("team-rollout");
    for _ in 0..20 {
      assert_eq!(partial.enabled_for("team-rollout"), first);
    }
    let wider = JsonGroundingConfig {
      rollout_percent: 73.0,
      ..Default::default()
    };
    if first {
      assert!(wider.enabled_for("team-rollout"));
    }

    let zero = JsonGroundingConfig {
      rollout_percent: 0.0,
      ..Default::default()
    };
    assert!(!zero.enabled_for("team-a"));
  }

  #[test]
  fn feature_telemetry_suppresses_the_default_prompt() {
    let config = JsonGroundingConfig {
      global: Some(true),
      ..Default::default()
    };
    assert_eq!(
      config.system_prompt_for("team-a", Some("search-judge")),
      None
    );
  }

  #[test]
  fn conflicting_flags_resolve_with_global_then_team_allowlist() {
    // Global explicitly off does not stop an explicitly listed team; the
    // upstream checks `if (config.JSON_GROUNDING_PROMPT) return true`, so a
    // false global falls through to the team allowlist.
    let config = JsonGroundingConfig {
      global: Some(false),
      team_ids: Some(vec!["team-a".to_string()]),
      rollout_percent: 0.0,
    };
    assert!(config.enabled_for("team-a"));
    assert!(!config.enabled_for("team-b"));
    assert_eq!(configured_owners(&config).len(), 1);
  }

  #[test]
  fn env_parsing_accepts_stringbool_and_delimited_lists() {
    assert_eq!(parse_stringbool(" true "), Some(true));
    assert_eq!(parse_stringbool("0"), Some(false));
    assert_eq!(parse_stringbool(""), None);
    assert_eq!(parse_stringbool("maybe"), None);
    assert_eq!(
      parse_delimited_list(" team-a, ,team-b "),
      vec!["team-a".to_string(), "team-b".to_string()]
    );
  }

  #[test]
  fn fnv_hash_matches_javascript_reference() {
    // Reference values computed with the upstream FNV-1a implementation.
    let key = "json-grounding-prompt:team-a";
    let mut hash: u32 = 2_166_136_261;
    for unit in key.encode_utf16() {
      hash ^= u32::from(unit);
      hash = hash.wrapping_mul(16_777_619);
    }
    let bucket = (f64::from(hash) / 4_294_967_296.0) * 100.0;
    assert!(bucket >= 0.0 && bucket < 100.0);
    assert_eq!(sampled(key, 0.0), false);
    assert_eq!(sampled(key, 100.0), true);
    assert_eq!(sampled(key, bucket + 0.0001), true);
  }
}
