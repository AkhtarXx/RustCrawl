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
  Markdown(MarkdownOptions),
  Network(NetworkOptions),
  Html,
  RawHtml,
  RawBase64,
  Links {
    #[serde(default)]
    include_text: bool,
  },
  Emails,
  PhoneNumbers,
  Parse {
    rules: serde_json::Value,
  },
  Images(ImagesOptions),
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
    #[serde(flatten)]
    capture: CaptureOptions,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MarkdownSource {
  HtmlConversion,
  MarkdownDirect,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MarkdownOptions {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub include_links: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub include_images: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub source_preference: Option<Vec<MarkdownSource>>,
}
impl MarkdownOptions {
  pub fn accept(&self) -> Option<&'static str> {
    use MarkdownSource::*;
    match self.source_preference.as_deref()? {
      [MarkdownDirect] => Some("text/markdown, text/x-markdown;q=0.9"),
      [MarkdownDirect, HtmlConversion] => {
        Some("text/markdown, text/x-markdown;q=0.9, text/html;q=0.8, */*;q=0.5")
      }
      [HtmlConversion] => Some("text/html, application/xhtml+xml;q=0.9, */*;q=0.8"),
      [HtmlConversion, MarkdownDirect] => Some(
        "text/html, application/xhtml+xml;q=0.9, text/markdown;q=0.8, text/x-markdown;q=0.7, */*;q=0.5",
      ),
      _ => None,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Enrichment {
  Dimensions,
  Classification,
  File,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dedupe {
  None,
  Visual,
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImagesOptions {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub detailed: Option<bool>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub enrich: Vec<Enrichment>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dedupe: Option<Dedupe>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkOptions {
  pub urls: Vec<String>,
}

impl NetworkOptions {
  pub fn validate(&self) -> Result<(), String> {
    if !(1..=10).contains(&self.urls.len())
      || self.urls.iter().any(|url| {
        url.encode_utf16().count() > 2048
          || url.chars().any(|c| c.is_whitespace() || c.is_control())
          || !["https://", "http://", "*://"]
            .iter()
            .any(|prefix| url.strip_prefix(prefix).is_some_and(|r| !r.is_empty()))
      })
    {
      return Err(
        "network requires 1 to 10 full HTTP URL patterns of at most 2048 characters".into(),
      );
    }
    Ok(())
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IncludeFrames {
  Flag(bool),
  Auto(AutoFrames),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoFrames {
  Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TimeoutBehavior {
  Fail,
  ReturnPartial,
}

impl Format {
  pub fn markdown() -> Self {
    Self::Markdown(MarkdownOptions::default())
  }
  pub fn images() -> Self {
    Self::Images(ImagesOptions::default())
  }

  /// The wire name of this format type.
  pub const fn kind(&self) -> &'static str {
    match self {
      Self::Markdown(_) => "markdown",
      Self::Html => "html",
      Self::RawHtml => "rawHtml",
      Self::RawBase64 => "rawBase64",
      Self::Links { .. } => "links",
      Self::Emails => "emails",
      Self::PhoneNumbers => "phoneNumbers",
      Self::Parse { .. } => "parse",
      Self::Images(_) => "images",
      Self::Network(_) => "network",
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

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageEncoding {
  Png,
  Jpeg,
  Webp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clip {
  pub x: f64,
  pub y: f64,
  pub width: f64,
  pub height: f64,
}
impl Clip {
  pub fn valid(&self, webp: bool) -> bool {
    let limit = if webp { 16383.0 } else { 65000.0 };
    (0.0..=65000.0).contains(&self.x)
      && (0.0..=65000.0).contains(&self.y)
      && (1.0..=limit).contains(&self.width)
      && (1.0..=limit).contains(&self.height)
      && self.width * self.height <= 40_000_000.0
  }
}
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CaptureOptions {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub selector: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub clip: Option<Clip>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub format: Option<ImageEncoding>,
  pub settle_animations: bool,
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
    amount: Option<ScrollAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_scrolls: Option<u8>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ScrollAmount {
  Pixels(u32),
  Step(ScrollStep),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrollStep {
  Viewport,
  Max,
}

impl Action {
  pub const fn kind(&self) -> &'static str {
    match self {
      Self::Wait { .. } => "wait",
      Self::Click { .. } => "click",
      Self::Screenshot { .. } => "screenshot",
      Self::Write { .. } => "write",
      Self::Press { .. } => "press",
      Self::Scroll { .. } => "scroll",
      Self::Scrape => "scrape",
      Self::ExecuteJavascript { .. } => "executeJavascript",
      Self::Pdf { .. } => "pdf",
    }
  }
  /// The wait-time refinement of `actionSchema`: a `wait` action needs exactly
  /// one of `milliseconds` or `selector`.
  pub fn validate(&self) -> Result<(), String> {
    match self {
      Self::Scroll {
        amount,
        max_scrolls,
        ..
      } if max_scrolls.is_some_and(|n| !(1..=50).contains(&n))
        || matches!(amount,Some(ScrollAmount::Pixels(n)) if !(1..=100_000).contains(n)) =>
      {
        Err(
          "Scroll amount must be 1 to 100000 pixels, viewport or max, with 1 to 50 scrolls".into(),
        )
      }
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
  Left,
  Right,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WaitFor {
  Milliseconds(u64),
  Selector(String),
}
impl WaitFor {
  pub fn millis(&self) -> u64 {
    match self {
      Self::Milliseconds(ms) => *ms,
      Self::Selector(_) => 0,
    }
  }
  pub fn selector(&self) -> Option<&str> {
    match self {
      Self::Milliseconds(_) => None,
      Self::Selector(s) => Some(s.trim()),
    }
  }
}
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorScheme {
  Light,
  Dark,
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
  pub wait_for: WaitFor,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub viewport: Option<Viewport>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub color_scheme: Option<ColorScheme>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub include_frames: Option<IncludeFrames>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dismiss_cookies: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dismiss_popups: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub timeout_behavior: Option<TimeoutBehavior>,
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
      formats: vec![Format::markdown()],
      headers: None,
      include_tags: None,
      exclude_tags: None,
      only_main_content: true,
      only_clean_content: false,
      timeout: None,
      wait_for: WaitFor::Milliseconds(0),
      viewport: None,
      color_scheme: None,
      include_frames: None,
      dismiss_cookies: None,
      dismiss_popups: None,
      timeout_behavior: None,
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
    "viewport",
    "colorScheme",
    "includeFrames",
    "dismissCookies",
    "dismissPopups",
    "timeoutBehavior",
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

  /// The zod refinements: one screenshot format at most, action limits and wait-time bounds. Returns the human-readable
  /// failure reason.
  pub fn validate(&self) -> Result<(), String> {
    for format in &self.formats {
      match format {
        Format::Network(opt) => opt.validate()?,
        Format::Markdown(opt) if opt.source_preference.is_some() && opt.accept().is_none() => {
          return Err("sourcePreference must contain unique Markdown sources".into());
        }
        Format::Images(opt) if opt.detailed == Some(false) && !opt.enrich.is_empty() => {
          return Err("enrich requires detailed image output".into());
        }
        _ => {}
      }
    }
    if self
      .formats
      .iter()
      .filter(|f| f.kind() == "network")
      .count()
      > 1
      || (self.has_format("network") && self.has_format("rawBase64"))
    {
      return Err("Specify one network format without rawBase64".into());
    }
    let screenshots = self
      .formats
      .iter()
      .filter(|format| matches!(format, Format::Screenshot { .. }))
      .count();
    if screenshots > 1 {
      return Err("You may only specify one screenshot format".to_string());
    }
    if let Some(Format::Screenshot {
      capture,
      quality,
      viewport,
      full_page,
    }) = self.format_of_type("screenshot")
    {
      if quality.is_some_and(|q| !(1..=100).contains(&q))
        || viewport
          .as_ref()
          .is_some_and(|v| !(1..=7680).contains(&v.width) || !(1..=4320).contains(&v.height))
      {
        return Err("Invalid screenshot quality or viewport".into());
      }
      if capture
        .selector
        .as_deref()
        .is_some_and(|s| s.trim().is_empty() || s.len() > 2048)
        || capture
          .clip
          .as_ref()
          .is_some_and(|clip| !clip.valid(capture.format == Some(ImageEncoding::Webp)))
      {
        return Err("Invalid screenshot selector or clip".into());
      }
      if (*full_page && (capture.selector.is_some() || capture.clip.is_some()))
        || (capture.selector.is_some() && capture.clip.is_some())
      {
        return Err("Specify only one of selector, clip and fullPage".into());
      }
    }
    if self.check_prompt_injection && self.only_raw_base64() {
      return Err(
        "checkPromptInjection scans page markdown and cannot be used when rawBase64 is the only format."
          .to_string(),
      );
    }
    if let Some(timeout) = self.timeout
      && timeout < 1000
    {
      return Err("timeout must be at least 1000 milliseconds".to_string());
    }
    if let Some(v) = &self.viewport
      && (!(240..=7680).contains(&v.width) || !(240..=4320).contains(&v.height))
    {
      return Err("Invalid viewport dimensions".into());
    }
    if let Some(sel) = self.wait_for.selector()
      && (sel.is_empty() || sel.len() > 2048 || sel.starts_with(|c: char| c.is_ascii_digit()))
    {
      return Err("waitFor selector must be a valid CSS selector of up to 2048 characters".into());
    }
    if self.wait_for.millis() > 60_000 {
      return Err("waitFor cannot exceed 60000 milliseconds".to_string());
    }
    if let Some(actions) = self.actions.as_ref() {
      for action in actions {
        action.validate()?;
      }
      if actions.len() > MAX_ACTIONS {
        return Err(format!("Number of actions cannot exceed {MAX_ACTIONS}"));
      }
      if total_wait_time(actions).saturating_add(
        self
          .wait_for
          .selector()
          .map_or(self.wait_for.millis(), |_| 10_000),
      ) > ACTIONS_MAX_WAIT_TIME * 1000
      {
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

  pub fn only_raw_base64(&self) -> bool {
    !self.formats.is_empty() && self.formats.iter().all(|f| matches!(f, Format::RawBase64))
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
    .fold(0_u64, u64::saturating_add)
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
    assert_eq!(options.formats, vec![Format::markdown()]);
    assert!(options.only_main_content);
    assert!(!options.only_clean_content);
    assert_eq!(options.wait_for.millis(), 0);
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
    assert_eq!(options.formats[0], Format::markdown());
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
      viewport: Some(Viewport {
        width: 640,
        height: 480,
      }),
      color_scheme: Some(ColorScheme::Dark),
      include_frames: Some(IncludeFrames::Flag(false)),
      dismiss_cookies: Some(true),
      dismiss_popups: Some(false),
      timeout_behavior: Some(TimeoutBehavior::ReturnPartial),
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
  fn rendering_options_are_validated_and_round_trip() -> Result<(), serde_json::Error> {
    let valid: ScrapeOptions = serde_json::from_str(
      r##"{"waitFor":"#article","viewport":{"width":640,"height":480},"colorScheme":"dark"}"##,
    )?;
    assert!(valid.validate().is_ok());
    assert_eq!(valid.wait_for.selector(), Some("#article"));
    assert_eq!(
      serde_json::from_value::<ScrapeOptions>(serde_json::to_value(&valid)?)?,
      valid
    );
    for input in [
      r#"{"waitFor":"2000"}"#,
      r#"{"waitFor":" "}"#,
      r#"{"viewport":{"width":0,"height":480}}"#,
    ] {
      assert!(
        serde_json::from_str::<ScrapeOptions>(input)?
          .validate()
          .is_err()
      );
    }
    Ok(())
  }

  #[test]
  fn screenshot_constraints() -> Result<(), serde_json::Error> {
    for bad in [
      json_case("selector", "clip"),
      json_case("selector", "fullPage"),
      json_case("clip", "fullPage"),
    ] {
      let opts: ScrapeOptions = serde_json::from_value(bad)?;
      assert!(opts.validate().is_err());
    }
    fn json_case(a: &str, b: &str) -> serde_json::Value {
      let mut input = serde_json::json!({"type":"screenshot","selector":"h1","fullPage":true,"clip":{"x":0,"y":0,"width":10,"height":10}});
      if let Some(fields) = input.as_object_mut() {
        fields.retain(|k, _| k == "type" || k == a || k == b);
      }
      serde_json::json!({"formats":[input]})
    }
    Ok(())
  }

  #[test]
  fn raw_base64_can_combine() {
    let options = ScrapeOptions {
      formats: vec![Format::RawBase64, Format::markdown()],
      ..ScrapeOptions::default()
    };
    assert!(options.validate().is_ok());
    assert!(!options.only_raw_base64());
  }

  #[test]
  fn at_most_one_screenshot() {
    let options = ScrapeOptions {
      formats: vec![
        Format::Screenshot {
          full_page: false,
          quality: None,
          viewport: None,
          capture: Default::default(),
        },
        Format::Screenshot {
          full_page: true,
          quality: None,
          viewport: None,
          capture: Default::default(),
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
