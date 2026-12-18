//! Scrape request options, ported from `controllers/v2/types.ts`
//! (`scrapeOptionFields`, the format/action schemas and their refinements).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const MAX_ACTIONS: usize = 50;
pub const ACTIONS_MAX_WAIT_TIME: u64 = 60;

/// One requested output format. Accepts both `"markdown"` and
/// `{"type": "markdown"}` on the wire, exactly like the original zod
/// preprocessing does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
  tag = "type",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
pub enum Format {
  Markdown,
  Html,
  RawHtml,
  RawBase64,
  Links,
  Images,
  Summary,
  /// JSON extraction with an optional JSON schema and prompt.
  Json {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    /// Deprecated: lifted into the top-level `checkPromptInjection` at parse
    /// time (`liftCheckPromptInjection`); kept so old payloads still parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check_prompt_injection: Option<bool>,
  },
  Screenshot {
    #[serde(default)]
    full_page: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewport: Option<Viewport>,
  },
  Attributes {
    selectors: Vec<AttributeSelector>,
  },
  Question {
    question: String,
  },
  /// Legacy name for [`Format::Question`].
  Query {
    prompt: String,
    #[serde(default = "default_query_mode")]
    mode: QueryMode,
  },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueryMode {
  Freeform,
  DirectQuote,
}

fn default_query_mode() -> QueryMode {
  QueryMode::Freeform
}

impl Format {
  /// The wire name of this format type.
  pub const fn kind(&self) -> &'static str {
    match self {
      Self::Markdown { .. } => "markdown",
      Self::Html => "html",
      Self::RawHtml => "rawHtml",
      Self::RawBase64 => "rawBase64",
      Self::Links => "links",
      Self::Images => "images",
      Self::Summary => "summary",
      Self::Json { .. } => "json",
      Self::Screenshot { .. } => "screenshot",
      Self::Attributes { .. } => "attributes",
      Self::Question { .. } => "question",
      Self::Query { .. } => "query",
    }
  }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Viewport {
  pub width: u32,
  pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttributeSelector {
  pub selector: String,
  pub attribute: String,
}

/// Browser actions, ported from `actionSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
  tag = "type",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
pub enum Action {
  Wait {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    milliseconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selector: Option<String>,
  },
  Click {
    selector: String,
    #[serde(default)]
    all: bool,
  },
  Screenshot {
    #[serde(default)]
    full_page: bool,
    quality: Option<u8>,
    viewport: Option<Viewport>,
  },
  Write {
    text: String,
  },
  Press {
    key: String,
  },
  Scroll {
    #[serde(default = "default_scroll_direction")]
    direction: ScrollDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selector: Option<String>,
  },
  Scrape,
  ExecuteJavascript {
    script: String,
  },
  Pdf {
    #[serde(default)]
    landscape: bool,
    #[serde(default = "default_pdf_scale")]
    scale: f64,
    #[serde(default = "default_pdf_format")]
    format: PdfFormat,
  },
}

impl Action {
  /// The wait-time refinement of `actionSchema`: a `wait` action needs exactly
  /// one of `milliseconds` or `selector`.
  pub fn validate(&self) -> Result<(), String> {
    match self {
      Self::Wait {
        milliseconds,
        selector,
      } => match (milliseconds, selector) {
        (Some(_), None) | (None, Some(_)) => Ok(()),
        _ => Err("Either 'milliseconds' or 'selector' must be provided, but not both.".to_string()),
      },
      _ => Ok(()),
    }
  }
}

fn default_scroll_direction() -> ScrollDirection {
  ScrollDirection::Down
}

fn default_pdf_scale() -> f64 {
  1.0
}

fn default_pdf_format() -> PdfFormat {
  PdfFormat::Letter
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
  Up,
  Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PdfFormat {
  #[serde(rename = "A0")]
  A0,
  #[serde(rename = "A1")]
  A1,
  #[serde(rename = "A2")]
  A2,
  #[serde(rename = "A3")]
  A3,
  #[serde(rename = "A4")]
  A4,
  #[serde(rename = "A5")]
  A5,
  #[serde(rename = "A6")]
  A6,
  #[serde(rename = "Letter")]
  Letter,
  #[serde(rename = "Legal")]
  Legal,
  #[serde(rename = "Tabloid")]
  Tabloid,
  #[serde(rename = "Ledger")]
  Ledger,
}

/// PDF and raster image parser configuration, with shorthand and object forms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
  tag = "type",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
pub enum Parser {
  Pdf {
    #[serde(default = "default_pdf_mode")]
    mode: PdfMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_pages: Option<u32>,
  },
  Image,
}

/// Mirrors `z.union([z.literal("pdf"), pdfParserWithOptions])`.
fn deserialize_parsers<'de, D>(deserializer: D) -> Result<Option<Vec<Parser>>, D::Error>
where
  D: serde::Deserializer<'de>,
{
  #[derive(Deserialize)]
  #[serde(untagged)]
  enum RawParser {
    Tagged(Parser),
    Shorthand(ParserShorthand),
  }

  #[derive(Deserialize)]
  enum ParserShorthand {
    #[serde(rename = "pdf")]
    Pdf,
    #[serde(rename = "image")]
    Image,
  }

  let raw = Vec::<RawParser>::deserialize(deserializer)?;
  Ok(Some(
    raw
      .into_iter()
      .map(|entry| match entry {
        RawParser::Tagged(parser) => parser,
        RawParser::Shorthand(ParserShorthand::Pdf) => Parser::Pdf {
          mode: PdfMode::Auto,
          max_pages: None,
        },
        RawParser::Shorthand(ParserShorthand::Image) => Parser::Image,
      })
      .collect(),
  ))
}

fn default_pdf_mode() -> PdfMode {
  PdfMode::Auto
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PdfMode {
  Fast,
  Auto,
}

/// Geolocation, from `locationSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub country: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub languages: Option<Vec<String>>,
}

/// Scrape options, field-for-field from `scrapeOptionFields`. Deserialization
/// applies the same defaults as the original zod schema; call
/// [`ScrapeOptions::validate`] afterwards for the refinement rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScrapeOptions {
  #[serde(deserialize_with = "deserialize_formats")]
  pub formats: Vec<Format>,
  #[serde(
    deserialize_with = "deserialize_parsers",
    skip_serializing_if = "Option::is_none"
  )]
  pub parsers: Option<Vec<Parser>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub headers: Option<BTreeMap<String, String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub include_tags: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub exclude_tags: Option<Vec<String>>,
  pub only_main_content: bool,
  pub only_clean_content: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub timeout: Option<u64>,
  pub wait_for: u64,
  pub mobile: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub actions: Option<Vec<Action>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub location: Option<Location>,
  pub skip_tls_verification: bool,
  pub remove_base64_images: bool,
  pub fast_mode: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub use_mock: Option<String>,
  pub block_ads: bool,
  pub proxy: ProxyMode,
  pub check_prompt_injection: bool,
}

impl Default for ScrapeOptions {
  fn default() -> Self {
    Self {
      formats: vec![Format::Markdown],
      headers: None,
      include_tags: None,
      exclude_tags: None,
      only_main_content: true,
      only_clean_content: false,
      timeout: None,
      wait_for: 0,
      mobile: false,
      parsers: None,
      actions: None,
      location: None,
      skip_tls_verification: false,
      remove_base64_images: true,
      fast_mode: false,
      use_mock: None,
      block_ads: true,
      proxy: ProxyMode::Auto,
      check_prompt_injection: false,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
  Basic,
  Auto,
}

impl ScrapeOptions {
  /// Every key `scrapeOptionFields` accepts. The original's schema is strict,
  /// so request bodies are checked against this list.
  pub const KEYS: &'static [&'static str] = &[
    "formats",
    "headers",
    "includeTags",
    "excludeTags",
    "onlyMainContent",
    "onlyCleanContent",
    "timeout",
    "waitFor",
    "mobile",
    "parsers",
    "actions",
    "location",
    "skipTlsVerification",
    "removeBase64Images",
    "fastMode",
    "useMock",
    "blockAds",
    "proxy",
    "checkPromptInjection",
  ];

  /// `extractTransform`: the request-time adjustments after validation. The
  /// old SDK default of 30 seconds is raised for JSON extraction and for
  /// `proxy: "auto"`, and iframe selectors follow the cleaner's renaming.
  pub fn apply_request_transforms(&mut self) {
    if self.timeout == Some(30_000) {
      if self.proxy == ProxyMode::Auto {
        self.timeout = Some(120_000);
      } else if self.has_format("json") {
        self.timeout = Some(60_000);
      }
    }
    for tags in [&mut self.include_tags, &mut self.exclude_tags]
      .into_iter()
      .flatten()
    {
      for tag in tags {
        *tag = transform_iframe_selector(tag);
      }
    }
  }

  /// The zod refinements: one screenshot format at most, `rawBase64` cannot be
  /// combined, action limits and wait-time bounds. Returns the human-readable
  /// failure reason.
  pub fn validate(&self) -> Result<(), String> {
    let screenshots = self
      .formats
      .iter()
      .filter(|format| matches!(format, Format::Screenshot { .. }))
      .count();
    if screenshots > 1 {
      return Err("You may only specify one screenshot format".to_string());
    }
    if self.formats.iter().any(|f| matches!(f, Format::RawBase64)) && self.formats.len() > 1 {
      return Err("The rawBase64 format cannot be combined with other formats".to_string());
    }
    if self.check_prompt_injection && self.has_format("rawBase64") {
      return Err(
        "checkPromptInjection scans page markdown and cannot be used with the rawBase64 format."
          .to_string(),
      );
    }
    if let Some(timeout) = self.timeout
      && timeout < 1000
    {
      return Err("timeout must be at least 1000 milliseconds".to_string());
    }
    if self.wait_for > 60_000 {
      return Err("waitFor cannot exceed 60000 milliseconds".to_string());
    }
    if let Some(actions) = self.actions.as_ref() {
      for action in actions {
        action.validate()?;
      }
      if actions.len() > MAX_ACTIONS {
        return Err(format!("Number of actions cannot exceed {MAX_ACTIONS}"));
      }
      if total_wait_time(actions) > ACTIONS_MAX_WAIT_TIME * 1000 {
        return Err(format!(
          "Total wait time (waitFor + wait actions) cannot exceed {ACTIONS_MAX_WAIT_TIME} seconds"
        ));
      }
    }
    Ok(())
  }

  /// Whether any format matches `kind` (e.g. `"markdown"`), like
  /// `hasFormatOfType`.
  pub fn has_format(&self, kind: &str) -> bool {
    self.formats.iter().any(|format| format.kind() == kind)
  }

  /// The first format matching `kind`, if any.
  pub fn format_of_type(&self, kind: &str) -> Option<&Format> {
    self.formats.iter().find(|format| format.kind() == kind)
  }

  /// Whether the request needs markdown derived (or LLM features that consume
  /// it), mirroring `deriveMarkdownFromHTML`'s check.
  pub fn needs_markdown(&self) -> bool {
    self.has_format("markdown")
      || self.has_format("json")
      || self.has_format("summary")
      || self.has_format("question")
      || self.has_format("query")
      || self.check_prompt_injection
      || self.only_clean_content
  }

  /// `liftCheckPromptInjection` from `controllers/v2/types.ts`: folds the
  /// deprecated per-json-format `checkPromptInjection` into the top-level
  /// option. Call once after parsing a request body.
  pub fn lift_check_prompt_injection(&mut self) {
    let lifted = self.formats.iter().any(|format| {
      matches!(
        format,
        Format::Json {
          check_prompt_injection: Some(true),
          ..
        }
      )
    });
    if lifted {
      self.check_prompt_injection = true;
    }
  }
}

/// `transformIframeSelector`: `iframe` as a type selector matches the `div`
/// the HTML cleaner turns iframes into.
fn transform_iframe_selector(selector: &str) -> String {
  const REPLACEMENT: &str = "div[data-original-tag=\"iframe\"]";
  let mut out = String::with_capacity(selector.len());
  let mut rest = selector;
  while let Some((before, after)) = rest.split_once("iframe") {
    let previous = before
      .chars()
      .next_back()
      .or_else(|| out.chars().next_back());
    let starts = previous.is_none_or(|c| c.is_whitespace() || c == ',');
    let ends = after
      .chars()
      .next()
      .is_none_or(|c| c.is_whitespace() || matches!(c, '.' | '#' | '[' | ':' | ','));
    out.push_str(before);
    out.push_str(if starts && ends {
      REPLACEMENT
    } else {
      "iframe"
    });
    rest = after;
  }
  out.push_str(rest);
  out
}

fn total_wait_time(actions: &[Action]) -> u64 {
  actions
    .iter()
    .map(|action| match action {
      Action::Wait {
        milliseconds: Some(milliseconds),
        ..
      } => *milliseconds,
      // Waiting for a selector counts as one second.
      Action::Wait {
        selector: Some(_), ..
      } => 1000,
      _ => 0,
    })
    .sum()
}

/// Accepts both `"markdown"` and `{"type": "markdown"}` entries, mirroring the
/// zod preprocessing in `scrapeOptionFields`.
fn deserialize_formats<'de, D>(deserializer: D) -> Result<Vec<Format>, D::Error>
where
  D: serde::Deserializer<'de>,
{
  let raw = Vec::<serde_json::Value>::deserialize(deserializer)?;
  raw
    .into_iter()
    .map(|entry| {
      let tagged = match entry {
        serde_json::Value::String(kind) => serde_json::json!({ "type": kind }),
        other => other,
      };
      serde_json::from_value(tagged).map_err(serde::de::Error::custom)
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn defaults_match_the_original_schema() {
    let options = ScrapeOptions::default();
    assert_eq!(options.formats, vec![Format::Markdown]);
    assert!(options.only_main_content);
    assert!(!options.only_clean_content);
    assert_eq!(options.wait_for, 0);
    assert!(!options.mobile);
    assert!(options.remove_base64_images);
    assert!(!options.fast_mode);
    assert!(options.block_ads);
    assert_eq!(options.proxy, ProxyMode::Auto);
    assert!(!options.check_prompt_injection);
  }

  #[test]
  fn parses_both_format_spellings() {
    let json = r#"{
      "formats": ["markdown", {"type": "screenshot", "fullPage": true}]
    }"#;
    let options: ScrapeOptions = serde_json::from_str(json).expect("parse options");
    assert_eq!(options.formats.len(), 2);
    assert_eq!(options.formats[0], Format::Markdown);
    assert!(matches!(
      options.formats[1],
      Format::Screenshot {
        full_page: true,
        ..
      }
    ));
  }

  #[test]
  fn every_format_has_a_string_spelling() {
    let options: ScrapeOptions =
      serde_json::from_str(r#"{"formats": ["screenshot", "json", "rawHtml"]}"#).expect("parse");
    let kinds: Vec<&str> = options.formats.iter().map(Format::kind).collect();
    assert_eq!(kinds, vec!["screenshot", "json", "rawHtml"]);
    assert!(serde_json::from_str::<ScrapeOptions>(r#"{"formats": ["nope"]}"#).is_err());
  }

  #[test]
  fn option_keys_cover_every_serialized_field() {
    let full = ScrapeOptions {
      parsers: Some(Vec::new()),
      headers: Some(BTreeMap::new()),
      include_tags: Some(Vec::new()),
      exclude_tags: Some(Vec::new()),
      timeout: Some(1),
      actions: Some(Vec::new()),
      location: Some(Location {
        country: None,
        languages: None,
      }),
      use_mock: Some(String::new()),
      ..ScrapeOptions::default()
    };
    let value = serde_json::to_value(full).expect("serialize");
    let mut fields: Vec<String> = value.as_object().expect("object").keys().cloned().collect();
    let mut keys: Vec<String> = ScrapeOptions::KEYS
      .iter()
      .map(|key| key.to_string())
      .collect();
    fields.sort();
    keys.sort();
    assert_eq!(fields, keys);
  }

  #[test]
  fn request_transforms_match_the_original() {
    let mut options = ScrapeOptions {
      timeout: Some(30_000),
      include_tags: Some(vec![
        "main iframe.x, iframe".to_string(),
        "#iframe-box".to_string(),
      ]),
      ..ScrapeOptions::default()
    };
    options.apply_request_transforms();
    assert_eq!(options.timeout, Some(120_000));
    assert_eq!(
      options.include_tags,
      Some(vec![
        "main div[data-original-tag=\"iframe\"].x, div[data-original-tag=\"iframe\"]".to_string(),
        "#iframe-box".to_string(),
      ])
    );
  }

  #[test]
  fn json_format_carries_schema_and_prompt() {
    let json = r#"{
      "formats": [{"type": "json", "prompt": "Extract the founders"}]
    }"#;
    let options: ScrapeOptions = serde_json::from_str(json).expect("parse options");
    assert!(matches!(
      options.formats.first(),
      Some(Format::Json { schema: None, prompt, .. })
        if prompt.as_deref() == Some("Extract the founders")
    ));
  }

  #[test]
  fn raw_base64_cannot_combine() {
    let options = ScrapeOptions {
      formats: vec![Format::RawBase64, Format::Markdown],
      ..ScrapeOptions::default()
    };
    assert!(options.validate().is_err());
  }

  #[test]
  fn at_most_one_screenshot() {
    let options = ScrapeOptions {
      formats: vec![
        Format::Screenshot {
          full_page: false,
          quality: None,
          viewport: None,
        },
        Format::Screenshot {
          full_page: true,
          quality: None,
          viewport: None,
        },
      ],
      ..ScrapeOptions::default()
    };
    assert!(options.validate().is_err());
  }

  #[test]
  fn wait_action_needs_exactly_one_argument() {
    let options = ScrapeOptions {
      actions: Some(vec![Action::Wait {
        milliseconds: None,
        selector: None,
      }]),
      ..ScrapeOptions::default()
    };
    assert!(options.validate().is_err());
  }

  #[test]
  fn needs_markdown_follows_formats() {
    let mut options = ScrapeOptions::default();
    assert!(options.needs_markdown());
    options.formats = vec![Format::Html];
    assert!(!options.needs_markdown());
    options.check_prompt_injection = true;
    assert!(options.needs_markdown());
  }
}
