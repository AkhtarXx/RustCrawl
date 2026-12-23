//! Scrape request options, ported from `controllers/v2/types.ts`
//! (`scrapeOptionFields`, the format/action schemas and their refinements).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const MAX_ACTIONS: usize = 50;
pub const ACTIONS_MAX_WAIT_TIME: u64 = 60;

/// Zod's `.optional()` accepts a missing key but rejects `null`; serde's
/// `Option<T>` accepts both by default. This deserializer restores the zod
/// behavior for optional option fields.
fn non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
  D: serde::Deserializer<'de>,
  T: Deserialize<'de>,
{
  T::deserialize(deserializer).map(Some)
}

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
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
    prompt: Option<String>,
    /// Deprecated: lifted into the top-level `checkPromptInjection` at parse
    /// time (`liftCheckPromptInjection`); kept so old payloads still parse.
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
    check_prompt_injection: Option<bool>,
  },
  Screenshot {
    #[serde(default)]
    full_page: bool,
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
    quality: Option<u8>,
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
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
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub include_links: Option<bool>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub include_images: Option<bool>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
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
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub detailed: Option<bool>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub enrich: Vec<Enrichment>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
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
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub selector: Option<String>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub clip: Option<Clip>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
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
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
    milliseconds: Option<u64>,
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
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
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
    quality: Option<u8>,
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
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
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
    amount: Option<ScrollAmount>,
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
    max_scrolls: Option<u8>,
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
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
    #[serde(
      default,
      deserialize_with = "non_null",
      skip_serializing_if = "Option::is_none"
    )]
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

/// ISO-3166-1 alpha-2 codes of `countries` in the pinned
/// `apps/api/src/lib/validate-country.ts` (250 entries), lowercased and in
/// sorted order. `locationSchema` accepts these plus the two Firecrawl
/// pseudo-codes `us-generic` and `us-whitelist`.
const COUNTRY_CODES: &str = "ad ae af ag ai al am ao aq ar as at au aw ax az ba bb bd be bf bg bh bi bj bl bm bn bo bq br bs bt bv bw by bz ca cc cd cf cg ch ci ck cl cm cn co cr cu cv cw cx cy cz de dj dk dm do dz ec ee eg eh er es et fi fj fk fm fo fr ga gb gd ge gf gg gh gi gl gm gn gp gq gr gs gt gu gw gy hk hm hn hr ht hu id ie il im in io iq ir is it je jm jo jp ke kg kh ki km kn kp kr kw ky kz la lb lc li lk lr ls lt lu lv ly ma mc md me mf mg mh mk ml mm mn mo mp mq mr ms mt mu mv mw mx my mz na nc ne nf ng ni nl no np nr nu nz om pa pe pf pg ph pk pl pm pn pr ps pt pw py qa re ro rs ru rw sa sb sc sd se sg sh si sj sk sl sm sn so sr ss st sv sx sy sz tc td tf tg th tj tk tl tm tn to tr tt tv tw tz ua ug um us uy uz va vc ve vg vi vn vu wf ws xk ye yt za zm zw";

/// The `locationSchema` country refine: a valid ISO-3166-1 alpha-2 code from
/// the pinned `countries` table (case-insensitive), or one of the two
/// Firecrawl pseudo-codes.
pub fn is_valid_country_code(value: &str) -> bool {
  let lower = value.to_ascii_lowercase();
  matches!(lower.as_str(), "us-generic" | "us-whitelist")
    || COUNTRY_CODES
      .split_ascii_whitespace()
      .any(|code| code == lower)
}

/// Geolocation, from `locationSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub country: Option<String>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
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
  #[serde(default = "default_formats", deserialize_with = "deserialize_formats")]
  pub formats: Vec<Format>,
  #[serde(
    default,
    deserialize_with = "deserialize_parsers",
    skip_serializing_if = "Option::is_none"
  )]
  pub parsers: Option<Vec<Parser>>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub headers: Option<BTreeMap<String, String>>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub include_tags: Option<Vec<String>>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub exclude_tags: Option<Vec<String>>,
  pub only_main_content: bool,
  pub only_clean_content: bool,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub timeout: Option<u64>,
  #[serde(default = "default_wait_for")]
  pub wait_for: WaitFor,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub viewport: Option<Viewport>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub color_scheme: Option<ColorScheme>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub include_frames: Option<IncludeFrames>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub dismiss_cookies: Option<bool>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub dismiss_popups: Option<bool>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub timeout_behavior: Option<TimeoutBehavior>,
  pub mobile: bool,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub actions: Option<Vec<Action>>,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub location: Option<Location>,
  pub skip_tls_verification: bool,
  pub remove_base64_images: bool,
  pub fast_mode: bool,
  #[serde(
    default,
    deserialize_with = "non_null",
    skip_serializing_if = "Option::is_none"
  )]
  pub use_mock: Option<String>,
  pub block_ads: bool,
  pub proxy: ProxyMode,
  pub check_prompt_injection: bool,
}

fn default_formats() -> Vec<Format> {
  vec![Format::markdown()]
}

fn default_wait_for() -> WaitFor {
  WaitFor::Milliseconds(0)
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
        Format::Markdown(opt) => {
          if let Some(sources) = &opt.source_preference
            && (sources.is_empty() || opt.accept().is_none())
          {
            return Err("sourcePreference entries must be unique".into());
          }
        }
        Format::Images(opt) => {
          if opt.detailed == Some(false) && !opt.enrich.is_empty() {
            return Err(
              "enrich requires detailed image output and cannot be combined with detailed: false"
                .into(),
            );
          }
        }
        Format::Json {
          prompt: Some(prompt),
          ..
        } if prompt.encode_utf16().count() > 10_000 => {
          return Err("JSON prompt cannot exceed 10000 characters".into());
        }
        Format::Question { question } => {
          let length = question.encode_utf16().count();
          if length == 0 || length > 10_000 {
            return Err("question must be between 1 and 10000 characters".into());
          }
        }
        Format::Query { prompt, .. } if prompt.encode_utf16().count() > 10_000 => {
          return Err("query prompt cannot exceed 10000 characters".into());
        }
        _ => {}
      }
    }
    let count = |kind: &str| self.formats.iter().filter(|f| f.kind() == kind).count();
    if count("screenshot") > 1 {
      return Err("You may only specify one screenshot format".to_string());
    }
    if count("images") > 1 {
      return Err("You may only specify one images format".to_string());
    }
    if count("markdown") > 1 {
      return Err("You may only specify one markdown format".to_string());
    }
    if count("parse") > 1 {
      return Err("You may only specify one parse format".to_string());
    }
    if count("network") > 1 {
      return Err("You may only specify one network format".to_string());
    }
    if self.has_format("network") && self.has_format("rawBase64") {
      return Err("The network format cannot be combined with rawBase64".into());
    }
    if let Some(parsers) = &self.parsers {
      for parser in parsers {
        if let Parser::Pdf {
          max_pages: Some(max_pages),
          ..
        } = parser
          && !(1..=10_000).contains(max_pages)
        {
          return Err("maxPages must be between 1 and 10000".into());
        }
      }
    }
    if let Some(location) = &self.location
      && let Some(country) = &location.country
      && !is_valid_country_code(country)
    {
      return Err("Invalid country code. Use a valid ISO 3166-1 alpha-2 country code.".into());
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

/// One field-level validation issue, serialized into the `details` array of
/// the API's 400 `BAD_REQUEST` envelope. Mirrors the zod issue shape the
/// upstream `validationErrorHandler` returns (`code`, `path`, `message`, and
/// `keys` for `unrecognized_keys`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ValidationIssue {
  pub code: String,
  pub path: Vec<serde_json::Value>,
  pub message: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub keys: Option<Vec<String>>,
}

impl ValidationIssue {
  pub fn custom(path: Vec<serde_json::Value>, message: impl Into<String>) -> Self {
    Self {
      code: "custom".to_string(),
      path,
      message: message.into(),
      keys: None,
    }
  }

  /// A string-format check failure (zod v4's `invalid_format`, used by
  /// `.url()` / `.regex()`). The `validationErrorHandler` only turns the
  /// leading issue's message into `.error` when its code is `custom`; format
  /// failures therefore render the generic `"Bad Request"` message.
  pub fn invalid_format(path: Vec<serde_json::Value>, message: impl Into<String>) -> Self {
    Self {
      code: "invalid_format".to_string(),
      path,
      message: message.into(),
      keys: None,
    }
  }

  pub fn invalid_type(
    path: Vec<serde_json::Value>,
    expected: &str,
    received: Option<&serde_json::Value>,
  ) -> Self {
    Self {
      code: "invalid_type".to_string(),
      path,
      message: format!(
        "Invalid input: expected {expected}, received {}",
        received_name(received)
      ),
      keys: None,
    }
  }

  pub fn invalid_value(
    path: Vec<serde_json::Value>,
    expected: &str,
    received: Option<&serde_json::Value>,
  ) -> Self {
    Self {
      code: "invalid_value".to_string(),
      path,
      message: format!("Invalid option: expected {expected}, received {received:?}"),
      keys: None,
    }
  }

  pub fn too_small(path: Vec<serde_json::Value>, minimum: impl std::fmt::Display) -> Self {
    Self {
      code: "too_small".to_string(),
      path,
      message: format!("Too small: expected number to be >={minimum}"),
      keys: None,
    }
  }

  pub fn too_big(path: Vec<serde_json::Value>, maximum: impl std::fmt::Display) -> Self {
    Self {
      code: "too_big".to_string(),
      path,
      message: format!("Too big: expected number to be <={maximum}"),
      keys: None,
    }
  }

  pub fn unrecognized_keys(path: Vec<serde_json::Value>, keys: Vec<String>) -> Self {
    let quoted = keys
      .iter()
      .map(|key| format!("\"{key}\""))
      .collect::<Vec<_>>()
      .join(", ");
    Self {
      code: "unrecognized_keys".to_string(),
      path,
      message: format!("Unrecognized key(s) in object: {quoted}"),
      keys: Some(keys),
    }
  }
}

fn received_name(value: Option<&serde_json::Value>) -> &'static str {
  match value {
    None => "undefined",
    Some(serde_json::Value::Null) => "null",
    Some(serde_json::Value::Bool(_)) => "boolean",
    Some(serde_json::Value::Number(_)) => "number",
    Some(serde_json::Value::String(_)) => "string",
    Some(serde_json::Value::Array(_)) => "array",
    Some(serde_json::Value::Object(_)) => "object",
  }
}

fn child_path(base: &[serde_json::Value], key: &str) -> Vec<serde_json::Value> {
  let mut path = base.to_vec();
  path.push(serde_json::Value::String(key.to_string()));
  path
}

fn index_path(base: &[serde_json::Value], index: usize) -> Vec<serde_json::Value> {
  let mut path = base.to_vec();
  path.push(serde_json::Value::Number(index.into()));
  path
}

fn is_json_int(value: &serde_json::Value) -> Option<i64> {
  value
    .as_i64()
    .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
}

fn check_keys(
  obj: &serde_json::Map<String, serde_json::Value>,
  allowed: &[&str],
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let unknown: Vec<String> = obj
    .keys()
    .filter(|key| !allowed.contains(&key.as_str()))
    .cloned()
    .collect();
  if !unknown.is_empty() {
    issues.push(ValidationIssue::unrecognized_keys(base.to_vec(), unknown));
  }
}

fn check_optional_bool(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  if let Some(value) = obj.get(key)
    && !value.is_boolean()
  {
    issues.push(ValidationIssue::invalid_type(
      child_path(base, key),
      "boolean",
      Some(value),
    ));
  }
}

fn check_optional_string(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  if let Some(value) = obj.get(key)
    && !value.is_string()
  {
    issues.push(ValidationIssue::invalid_type(
      child_path(base, key),
      "string",
      Some(value),
    ));
  }
}

fn check_optional_enum(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  allowed: &[&str],
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(value) = obj.get(key) else {
    return;
  };
  let Some(text) = value.as_str() else {
    issues.push(ValidationIssue::invalid_type(
      child_path(base, key),
      "string",
      Some(value),
    ));
    return;
  };
  if !allowed.contains(&text) {
    issues.push(ValidationIssue::invalid_value(
      child_path(base, key),
      &allowed
        .iter()
        .map(|item| format!("'{item}'"))
        .collect::<Vec<_>>()
        .join(" | "),
      Some(value),
    ));
  }
}

fn check_int_range(
  value: &serde_json::Value,
  path: Vec<serde_json::Value>,
  min: i64,
  max: i64,
  issues: &mut Vec<ValidationIssue>,
) -> Option<i64> {
  let Some(number) = is_json_int(value) else {
    issues.push(ValidationIssue::invalid_type(path, "integer", Some(value)));
    return None;
  };
  if number < min {
    issues.push(ValidationIssue::too_small(path, min));
    return None;
  }
  if number > max {
    issues.push(ValidationIssue::too_big(path, max));
    return None;
  }
  Some(number)
}

fn check_optional_int_range(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  min: i64,
  max: i64,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  if let Some(value) = obj.get(key) {
    check_int_range(value, child_path(base, key), min, max, issues);
  }
}

fn check_required_string(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  if !matches!(obj.get(key), Some(serde_json::Value::String(_))) {
    issues.push(ValidationIssue::invalid_type(
      child_path(base, key),
      "string",
      obj.get(key),
    ));
  }
}

fn check_optional_string_array(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(value) = obj.get(key) else {
    return;
  };
  let Some(items) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(
      child_path(base, key),
      "array",
      Some(value),
    ));
    return;
  };
  for (index, item) in items.iter().enumerate() {
    if !item.is_string() {
      issues.push(ValidationIssue::invalid_type(
        index_path(&child_path(base, key), index),
        "string",
        Some(item),
      ));
    }
  }
}

fn check_headers(
  value: &serde_json::Value,
  path: Vec<serde_json::Value>,
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(fields) = value.as_object() else {
    issues.push(ValidationIssue::invalid_type(path, "record", Some(value)));
    return;
  };
  for (key, item) in fields {
    if !item.is_string() {
      issues.push(ValidationIssue::invalid_type(
        child_path(&path, key),
        "string",
        Some(item),
      ));
    }
  }
}

fn validate_screenshot_fields(
  obj: &serde_json::Map<String, serde_json::Value>,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  check_keys(
    obj,
    &[
      "type",
      "fullPage",
      "quality",
      "viewport",
      "selector",
      "clip",
      "format",
      "settleAnimations",
    ],
    base,
    issues,
  );
  check_optional_bool(obj, "fullPage", base, issues);
  check_optional_int_range(obj, "quality", 1, 100, base, issues);
  check_optional_string(obj, "selector", base, issues);
  check_optional_bool(obj, "settleAnimations", base, issues);
  check_optional_enum(obj, "format", &["png", "jpeg", "webp"], base, issues);
  if let Some(serde_json::Value::String(selector)) = obj.get("selector") {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
      issues.push(ValidationIssue::custom(
        child_path(base, "selector"),
        "Screenshot selector must be a non-empty string",
      ));
    } else if trimmed.encode_utf16().count() > 2048 {
      issues.push(ValidationIssue::too_big(child_path(base, "selector"), 2048));
    }
  }
  if let Some(viewport) = obj.get("viewport") {
    let path = child_path(base, "viewport");
    if let Some(fields) = viewport.as_object() {
      check_optional_int_range(fields, "width", 1, 7680, &path, issues);
      check_optional_int_range(fields, "height", 1, 4320, &path, issues);
      for key in ["width", "height"] {
        if !fields.contains_key(key) {
          issues.push(ValidationIssue::invalid_type(
            child_path(&path, key),
            "integer",
            None,
          ));
        }
      }
    } else {
      issues.push(ValidationIssue::invalid_type(
        path,
        "object",
        Some(viewport),
      ));
    }
  }
  let mut clip_valid = false;
  if let Some(clip) = obj.get("clip") {
    let path = child_path(base, "clip");
    if let Some(fields) = clip.as_object() {
      check_keys(fields, &["x", "y", "width", "height"], &path, issues);
      let mut numbers = [0.0_f64; 4];
      let mut all_numbers = true;
      for (slot, key) in ["x", "y", "width", "height"].into_iter().enumerate() {
        let value = fields.get(key);
        match value.and_then(serde_json::Value::as_f64) {
          Some(number) if number.is_finite() => {
            if let Some(target) = numbers.get_mut(slot) {
              *target = number;
            }
            let (min, max) = if slot < 2 {
              (0.0, 65_000.0)
            } else {
              (1.0, 65_000.0)
            };
            if number < min {
              issues.push(ValidationIssue::too_small(child_path(&path, key), min));
              all_numbers = false;
            } else if number > max {
              issues.push(ValidationIssue::too_big(child_path(&path, key), max));
              all_numbers = false;
            }
          }
          Some(_) => {
            issues.push(ValidationIssue::invalid_type(
              child_path(&path, key),
              "number",
              value,
            ));
            all_numbers = false;
          }
          None => {
            issues.push(ValidationIssue::invalid_type(
              child_path(&path, key),
              "number",
              value,
            ));
            all_numbers = false;
          }
        }
      }
      if all_numbers && numbers[2] * numbers[3] > 40_000_000.0 {
        issues.push(ValidationIssue::custom(
          path.clone(),
          "Screenshot clip area cannot exceed 40000000 pixels (40 megapixels)",
        ));
        all_numbers = false;
      }
      clip_valid = all_numbers;
    } else {
      issues.push(ValidationIssue::invalid_type(path, "object", Some(clip)));
    }
  }
  if obj.get("fullPage").and_then(serde_json::Value::as_bool) == Some(true) {
    if obj.contains_key("selector") {
      issues.push(ValidationIssue::custom(
        child_path(base, "selector"),
        "Cannot combine 'selector' with 'fullPage: true'",
      ));
    }
    if obj.contains_key("clip") {
      issues.push(ValidationIssue::custom(
        child_path(base, "clip"),
        "Cannot combine 'clip' with 'fullPage: true'",
      ));
    }
  }
  if obj.contains_key("selector") && obj.contains_key("clip") {
    issues.push(ValidationIssue::custom(
      child_path(base, "clip"),
      "Cannot combine 'selector' with 'clip'",
    ));
  }
  if clip_valid
    && obj.get("format").and_then(serde_json::Value::as_str) == Some("webp")
    && let Some(clip) = obj.get("clip").and_then(serde_json::Value::as_object)
  {
    let too_wide = clip
      .get("width")
      .and_then(serde_json::Value::as_f64)
      .is_some_and(|width| width > 16_383.0);
    let too_tall = clip
      .get("height")
      .and_then(serde_json::Value::as_f64)
      .is_some_and(|height| height > 16_383.0);
    if too_wide || too_tall {
      issues.push(ValidationIssue::custom(
        child_path(base, "clip"),
        "WebP screenshots support a maximum clip width and height of 16383 pixels",
      ));
    }
  }
}

fn validate_network_urls(
  value: &serde_json::Value,
  path: Vec<serde_json::Value>,
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(urls) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(path, "array", Some(value)));
    return;
  };
  if urls.is_empty() {
    issues.push(ValidationIssue::custom(
      path.clone(),
      "network format requires at least 1 URL pattern",
    ));
  } else if urls.len() > 10 {
    issues.push(ValidationIssue::custom(
      path.clone(),
      "network format allows at most 10 URL patterns",
    ));
  }
  for (index, url) in urls.iter().enumerate() {
    let item_path = index_path(&path, index);
    let Some(text) = url.as_str() else {
      issues.push(ValidationIssue::invalid_type(
        item_path,
        "string",
        Some(url),
      ));
      continue;
    };
    let length = text.encode_utf16().count();
    if length == 0 {
      issues.push(ValidationIssue::custom(
        item_path,
        "Network URL patterns must not be empty",
      ));
      continue;
    }
    if length > 2048 {
      issues.push(ValidationIssue::custom(
        item_path,
        "Network URL patterns must be at most 2048 characters",
      ));
      continue;
    }
    let rest = ["https://", "http://", "*://"]
      .iter()
      .find_map(|prefix| text.strip_prefix(prefix));
    let valid = rest.is_some_and(|rest| {
      !rest.is_empty()
        && !text.chars().any(|ch| {
          ch.is_whitespace() || (ch as u32) <= 0x1f || (0x7f..=0x9f).contains(&(ch as u32))
        })
    });
    if !valid {
      issues.push(ValidationIssue::custom(
        item_path,
        "Each network URL pattern must be a full URL glob starting with http://, https://, or *:// with no whitespace or control characters",
      ));
    }
  }
}

fn validate_format_object(
  kind: &str,
  obj: &serde_json::Map<String, serde_json::Value>,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  match kind {
    "markdown" => {
      check_keys(
        obj,
        &["type", "includeLinks", "includeImages", "sourcePreference"],
        base,
        issues,
      );
      check_optional_bool(obj, "includeLinks", base, issues);
      check_optional_bool(obj, "includeImages", base, issues);
      if let Some(value) = obj.get("sourcePreference") {
        let path = child_path(base, "sourcePreference");
        if let Some(items) = value.as_array() {
          if items.is_empty() {
            issues.push(ValidationIssue::custom(
              path.clone(),
              "sourcePreference must contain at least one Markdown source",
            ));
          }
          let mut seen: Vec<&str> = Vec::new();
          let mut duplicate = false;
          for (index, item) in items.iter().enumerate() {
            match item.as_str() {
              Some(source @ ("html-conversion" | "markdown-direct")) => {
                if seen.contains(&source) {
                  duplicate = true;
                }
                seen.push(source);
              }
              _ => issues.push(ValidationIssue::invalid_value(
                index_path(&path, index),
                "'html-conversion' | 'markdown-direct'",
                Some(item),
              )),
            }
          }
          if duplicate {
            issues.push(ValidationIssue::custom(
              path,
              "sourcePreference entries must be unique",
            ));
          }
        } else {
          issues.push(ValidationIssue::invalid_type(path, "array", Some(value)));
        }
      }
    }
    "html" | "rawHtml" | "rawBase64" | "emails" | "phoneNumbers" | "summary" => {
      check_keys(obj, &["type"], base, issues);
    }
    "links" => {
      check_keys(obj, &["type", "includeText"], base, issues);
      check_optional_bool(obj, "includeText", base, issues);
    }
    "images" => {
      check_keys(obj, &["type", "detailed", "enrich", "dedupe"], base, issues);
      check_optional_bool(obj, "detailed", base, issues);
      check_optional_enum(obj, "dedupe", &["none", "visual"], base, issues);
      if let Some(enrich) = obj.get("enrich") {
        let path = child_path(base, "enrich");
        if let Some(items) = enrich.as_array() {
          for (index, item) in items.iter().enumerate() {
            if !item
              .as_str()
              .is_some_and(|kind| ["dimensions", "classification", "file"].contains(&kind))
            {
              issues.push(ValidationIssue::invalid_value(
                index_path(&path, index),
                "'dimensions' | 'classification' | 'file'",
                Some(item),
              ));
            }
          }
          if obj.get("detailed").and_then(serde_json::Value::as_bool) == Some(false)
            && !items.is_empty()
          {
            issues.push(ValidationIssue::custom(
              path,
              "enrich requires detailed image output and cannot be combined with detailed: false",
            ));
          }
        } else {
          issues.push(ValidationIssue::invalid_type(path, "array", Some(enrich)));
        }
      }
    }
    "json" => {
      check_keys(
        obj,
        &["type", "schema", "prompt", "checkPromptInjection"],
        base,
        issues,
      );
      check_optional_bool(obj, "checkPromptInjection", base, issues);
      if let Some(prompt) = obj.get("prompt") {
        match prompt.as_str() {
          Some(text) if text.encode_utf16().count() <= 10_000 => {}
          Some(_) => issues.push(ValidationIssue::too_big(child_path(base, "prompt"), 10_000)),
          None => issues.push(ValidationIssue::invalid_type(
            child_path(base, "prompt"),
            "string",
            Some(prompt),
          )),
        }
      }
    }
    "screenshot" => validate_screenshot_fields(obj, base, issues),
    "attributes" => {
      check_keys(obj, &["type", "selectors"], base, issues);
      let path = child_path(base, "selectors");
      match obj.get("selectors") {
        Some(serde_json::Value::Array(items)) => {
          for (index, item) in items.iter().enumerate() {
            let item_path = index_path(&path, index);
            if let Some(fields) = item.as_object() {
              check_keys(fields, &["selector", "attribute"], &item_path, issues);
              check_required_string(fields, "selector", &item_path, issues);
              check_required_string(fields, "attribute", &item_path, issues);
            } else {
              issues.push(ValidationIssue::invalid_type(
                item_path,
                "object",
                Some(item),
              ));
            }
          }
        }
        other => issues.push(ValidationIssue::invalid_type(path, "array", other)),
      }
    }
    "parse" => {
      check_keys(obj, &["type", "rules"], base, issues);
      match obj.get("rules") {
        Some(serde_json::Value::Object(_)) | Some(serde_json::Value::Array(_)) => {}
        other => issues.push(ValidationIssue::custom(
          child_path(base, "rules"),
          format!(
            "Invalid parse rules: expected an object or array, received {}",
            received_name(other)
          ),
        )),
      }
    }
    "question" => {
      check_keys(obj, &["type", "question"], base, issues);
      match obj.get("question") {
        Some(serde_json::Value::String(question)) => {
          let length = question.encode_utf16().count();
          if length == 0 {
            issues.push(ValidationIssue::custom(
              child_path(base, "question"),
              "Too small: expected string to have >=1 characters",
            ));
          } else if length > 10_000 {
            issues.push(ValidationIssue::too_big(
              child_path(base, "question"),
              10_000,
            ));
          }
        }
        other => issues.push(ValidationIssue::invalid_type(
          child_path(base, "question"),
          "string",
          other,
        )),
      }
    }
    "query" => {
      check_keys(obj, &["type", "prompt", "mode"], base, issues);
      if let Some(prompt) = obj.get("prompt") {
        match prompt.as_str() {
          Some(text) if text.encode_utf16().count() <= 10_000 => {}
          Some(_) => issues.push(ValidationIssue::too_big(child_path(base, "prompt"), 10_000)),
          None => issues.push(ValidationIssue::invalid_type(
            child_path(base, "prompt"),
            "string",
            Some(prompt),
          )),
        }
      } else {
        issues.push(ValidationIssue::invalid_type(
          child_path(base, "prompt"),
          "string",
          None,
        ));
      }
      check_optional_enum(obj, "mode", &["freeform", "directQuote"], base, issues);
    }
    "network" => {
      check_keys(obj, &["type", "urls"], base, issues);
      match obj.get("urls") {
        Some(urls) => validate_network_urls(urls, child_path(base, "urls"), issues),
        None => issues.push(ValidationIssue::invalid_type(
          child_path(base, "urls"),
          "array",
          None,
        )),
      }
    }
    other => {
      issues.push(ValidationIssue::invalid_value(
        child_path(base, "type"),
        "'markdown' | 'html' | 'rawHtml' | 'rawBase64' | 'links' | 'images' | 'emails' | 'phoneNumbers' | 'summary' | 'json' | 'screenshot' | 'attributes' | 'parse' | 'question' | 'query' | 'network'",
        Some(&serde_json::Value::String(other.to_string())),
      ));
    }
  }
}

fn validate_formats(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let path = vec![serde_json::Value::String("formats".to_string())];
  let Some(items) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(path, "array", Some(value)));
    return;
  };
  let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
  let mut has_raw_base64 = false;
  for (index, entry) in items.iter().enumerate() {
    let item_path = index_path(&path, index);
    match entry {
      serde_json::Value::String(kind) => {
        let count = counts.entry(kind.clone()).or_default();
        *count = count.saturating_add(1);
        if kind == "rawBase64" {
          has_raw_base64 = true;
        }
        if ![
          "markdown",
          "html",
          "rawHtml",
          "rawBase64",
          "links",
          "images",
          "emails",
          "phoneNumbers",
          "summary",
          "json",
          "screenshot",
          "attributes",
          "parse",
          "question",
          "query",
          "network",
        ]
        .contains(&kind.as_str())
        {
          issues.push(ValidationIssue::invalid_value(
            item_path,
            "a known format type",
            Some(entry),
          ));
        }
      }
      serde_json::Value::Object(obj) => {
        let Some(kind) = obj.get("type").and_then(serde_json::Value::as_str) else {
          issues.push(ValidationIssue::invalid_type(
            child_path(&item_path, "type"),
            "string",
            obj.get("type"),
          ));
          continue;
        };
        let count = counts.entry(kind.to_string()).or_default();
        *count = count.saturating_add(1);
        if kind == "rawBase64" {
          has_raw_base64 = true;
        }
        validate_format_object(kind, obj, &item_path, issues);
      }
      other => issues.push(ValidationIssue::invalid_type(
        item_path,
        "object",
        Some(other),
      )),
    }
  }
  let count = |kind: &str| counts.get(kind).copied().unwrap_or(0);
  if count("screenshot") > 1 {
    issues.push(ValidationIssue::custom(
      path.clone(),
      "You may only specify one screenshot format",
    ));
  }
  if count("images") > 1 {
    issues.push(ValidationIssue::custom(
      path.clone(),
      "You may only specify one images format",
    ));
  }
  if count("markdown") > 1 {
    issues.push(ValidationIssue::custom(
      path.clone(),
      "You may only specify one markdown format",
    ));
  }
  if count("parse") > 1 {
    issues.push(ValidationIssue::custom(
      path.clone(),
      "You may only specify one parse format",
    ));
  }
  if count("network") > 1 {
    issues.push(ValidationIssue::custom(
      path.clone(),
      "You may only specify one network format",
    ));
  }
  if count("network") > 0 && has_raw_base64 {
    issues.push(ValidationIssue::custom(
      path,
      "The network format cannot be combined with rawBase64",
    ));
  }
}

fn validate_actions(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let path = vec![serde_json::Value::String("actions".to_string())];
  let Some(items) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(path, "array", Some(value)));
    return;
  };
  if items.len() > MAX_ACTIONS {
    issues.push(ValidationIssue::custom(
      path.clone(),
      format!("Number of actions cannot exceed {MAX_ACTIONS}"),
    ));
  }
  for (index, item) in items.iter().enumerate() {
    let base = index_path(&path, index);
    let Some(obj) = item.as_object() else {
      issues.push(ValidationIssue::invalid_type(base, "object", Some(item)));
      continue;
    };
    let Some(kind) = obj.get("type").and_then(serde_json::Value::as_str) else {
      issues.push(ValidationIssue::invalid_type(
        child_path(&base, "type"),
        "string",
        obj.get("type"),
      ));
      continue;
    };
    match kind {
      "wait" => {
        check_optional_int_range(obj, "milliseconds", 1, i64::MAX, &base, issues);
        check_optional_string(obj, "selector", &base, issues);
        let has_millis = obj.contains_key("milliseconds");
        let has_selector = obj.contains_key("selector");
        if has_millis == has_selector {
          issues.push(ValidationIssue::custom(
            base,
            "Either 'milliseconds' or 'selector' must be provided, but not both.",
          ));
        }
      }
      "click" => {
        check_required_string(obj, "selector", &base, issues);
        check_optional_bool(obj, "all", &base, issues);
      }
      "screenshot" => validate_screenshot_fields(obj, &base, issues),
      "write" => {
        check_required_string(obj, "text", &base, issues);
      }
      "press" => {
        check_required_string(obj, "key", &base, issues);
      }
      "scroll" => {
        check_optional_enum(
          obj,
          "direction",
          &["up", "down", "left", "right"],
          &base,
          issues,
        );
        check_optional_string(obj, "selector", &base, issues);
        check_optional_int_range(obj, "maxScrolls", 1, 50, &base, issues);
        if let Some(amount) = obj.get("amount") {
          let amount_path = child_path(&base, "amount");
          match amount {
            serde_json::Value::String(text) if ["viewport", "max"].contains(&text.as_str()) => {}
            serde_json::Value::Number(_) => {
              check_int_range(amount, amount_path, 1, 100_000, issues);
            }
            other => issues.push(ValidationIssue::invalid_value(
              amount_path,
              "1 to 100000, 'viewport' or 'max'",
              Some(other),
            )),
          }
        }
      }
      "scrape" => {}
      "executeJavascript" => {
        check_required_string(obj, "script", &base, issues);
      }
      "pdf" => {
        check_optional_bool(obj, "landscape", &base, issues);
        if let Some(scale) = obj.get("scale")
          && !scale.as_f64().is_some_and(f64::is_finite)
        {
          issues.push(ValidationIssue::invalid_type(
            child_path(&base, "scale"),
            "number",
            Some(scale),
          ));
        }
        check_optional_enum(
          obj,
          "format",
          &[
            "A0", "A1", "A2", "A3", "A4", "A5", "A6", "Letter", "Legal", "Tabloid", "Ledger",
          ],
          &base,
          issues,
        );
      }
      other => issues.push(ValidationIssue::invalid_value(
        child_path(&base, "type"),
        "a known action type",
        Some(&serde_json::Value::String(other.to_string())),
      )),
    }
  }
}

fn validate_parsers(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let path = vec![serde_json::Value::String("parsers".to_string())];
  let Some(items) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(path, "array", Some(value)));
    return;
  };
  for (index, item) in items.iter().enumerate() {
    let base = index_path(&path, index);
    match item {
      serde_json::Value::String(kind) if kind.as_str() == "pdf" => {}
      serde_json::Value::Object(obj) => {
        check_keys(obj, &["type", "mode", "maxPages"], &base, issues);
        match obj.get("type").and_then(serde_json::Value::as_str) {
          Some("pdf") => {}
          other => issues.push(ValidationIssue::invalid_value(
            child_path(&base, "type"),
            "'pdf'",
            other
              .map(|text| serde_json::Value::String(text.to_string()))
              .as_ref(),
          )),
        }
        check_optional_enum(obj, "mode", &["fast", "auto"], &base, issues);
        check_optional_int_range(obj, "maxPages", 1, 10_000, &base, issues);
      }
      other => issues.push(ValidationIssue::invalid_value(
        base,
        "'pdf' | { type: 'pdf', ... }",
        Some(other),
      )),
    }
  }
}

fn validate_location(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let path = vec![serde_json::Value::String("location".to_string())];
  let Some(obj) = value.as_object() else {
    issues.push(ValidationIssue::invalid_type(path, "object", Some(value)));
    return;
  };
  if let Some(country) = obj.get("country") {
    let country_path = child_path(&path, "country");
    match country.as_str() {
      Some(text) => {
        if !is_valid_country_code(text) {
          issues.push(ValidationIssue::custom(
            country_path,
            "Invalid country code. Use a valid ISO 3166-1 alpha-2 country code.",
          ));
        }
      }
      None => issues.push(ValidationIssue::invalid_type(
        country_path,
        "string",
        Some(country),
      )),
    }
  }
  check_optional_string_array(obj, "languages", &path, issues);
}

fn validate_wait_for(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let path = vec![serde_json::Value::String("waitFor".to_string())];
  match value {
    serde_json::Value::Number(_) => {
      check_int_range(value, path, 0, 60_000, issues);
    }
    serde_json::Value::String(text) => {
      let trimmed = text.trim();
      if trimmed.is_empty() {
        issues.push(ValidationIssue::custom(
          path,
          "waitFor selector must not be empty",
        ));
      } else if trimmed.encode_utf16().count() > 2048 {
        issues.push(ValidationIssue::custom(
          path,
          "waitFor selector must be at most 2048 characters",
        ));
      } else if trimmed.starts_with(|ch: char| ch.is_ascii_digit()) {
        issues.push(ValidationIssue::custom(
          path,
          "waitFor selector must be a valid CSS selector, not a numeric string",
        ));
      }
    }
    other => issues.push(ValidationIssue::invalid_type(
      path,
      "number or string",
      Some(other),
    )),
  }
}

/// Validates every field of `scrapeOptionFields` in schema order, returning
/// all issues instead of stopping at the first one. `extra_keys` are request
/// keys flattened next to the options (e.g. `url`, `urls`).
pub fn validate_scrape_wire_with_extra(
  value: &serde_json::Value,
  extra_keys: &[&str],
) -> Vec<ValidationIssue> {
  let Some(obj) = value.as_object() else {
    return vec![ValidationIssue::invalid_type(vec![], "object", Some(value))];
  };
  let mut issues = validate_options_fields(obj, extra_keys);
  if issues.is_empty() {
    scrape_options_refinements(obj, &mut issues);
  }
  issues
}

fn validate_options_fields(
  obj: &serde_json::Map<String, serde_json::Value>,
  extra_keys: &[&str],
) -> Vec<ValidationIssue> {
  let mut issues = Vec::new();
  let empty: Vec<serde_json::Value> = Vec::new();
  if let Some(formats) = obj.get("formats") {
    validate_formats(formats, &mut issues);
  }
  if let Some(headers) = obj.get("headers") {
    check_headers(
      headers,
      vec![serde_json::Value::String("headers".to_string())],
      &mut issues,
    );
  }
  check_optional_string_array(obj, "includeTags", &empty, &mut issues);
  check_optional_string_array(obj, "excludeTags", &empty, &mut issues);
  check_optional_bool(obj, "onlyMainContent", &empty, &mut issues);
  check_optional_bool(obj, "onlyCleanContent", &empty, &mut issues);
  if let Some(timeout) = obj.get("timeout") {
    check_int_range(
      timeout,
      vec![serde_json::Value::String("timeout".to_string())],
      1000,
      i64::MAX,
      &mut issues,
    );
  }
  check_optional_enum(
    obj,
    "timeoutBehavior",
    &["fail", "return-partial"],
    &empty,
    &mut issues,
  );
  if let Some(wait_for) = obj.get("waitFor") {
    validate_wait_for(wait_for, &mut issues);
  }
  check_optional_bool(obj, "mobile", &empty, &mut issues);
  if let Some(viewport) = obj.get("viewport") {
    let path = vec![serde_json::Value::String("viewport".to_string())];
    if let Some(fields) = viewport.as_object() {
      check_keys(fields, &["width", "height"], &path, &mut issues);
      for (key, max) in [("width", 7680), ("height", 4320)] {
        match fields.get(key) {
          Some(value) => {
            check_int_range(value, child_path(&path, key), 240, max, &mut issues);
          }
          None => issues.push(ValidationIssue::invalid_type(
            child_path(&path, key),
            "integer",
            None,
          )),
        }
      }
    } else {
      issues.push(ValidationIssue::invalid_type(
        path,
        "object",
        Some(viewport),
      ));
    }
  }
  check_optional_enum(obj, "colorScheme", &["light", "dark"], &empty, &mut issues);
  check_optional_bool(obj, "dismissCookies", &empty, &mut issues);
  check_optional_bool(obj, "dismissPopups", &empty, &mut issues);
  if let Some(include_frames) = obj.get("includeFrames") {
    let valid = include_frames.is_boolean() || include_frames.as_str() == Some("auto");
    if !valid {
      issues.push(ValidationIssue::invalid_value(
        vec![serde_json::Value::String("includeFrames".to_string())],
        "'auto' | boolean",
        Some(include_frames),
      ));
    }
  }
  if let Some(parsers) = obj.get("parsers") {
    validate_parsers(parsers, &mut issues);
  }
  if let Some(actions) = obj.get("actions") {
    validate_actions(actions, &mut issues);
  }
  if let Some(location) = obj.get("location") {
    validate_location(location, &mut issues);
  }
  check_optional_bool(obj, "skipTlsVerification", &empty, &mut issues);
  check_optional_bool(obj, "removeBase64Images", &empty, &mut issues);
  check_optional_bool(obj, "fastMode", &empty, &mut issues);
  check_optional_string(obj, "useMock", &empty, &mut issues);
  check_optional_bool(obj, "blockAds", &empty, &mut issues);
  check_optional_enum(obj, "proxy", &["basic", "auto"], &empty, &mut issues);
  check_optional_bool(obj, "checkPromptInjection", &empty, &mut issues);

  let allowed: Vec<&str> = ScrapeOptions::KEYS
    .iter()
    .copied()
    .chain(extra_keys.iter().copied())
    .collect();
  check_keys(obj, &allowed, &[], &mut issues);
  issues
}

/// Validates a flat v2 scrape request body: the scrape options plus `url`,
/// `origin`, `integration` and `zeroDataRetention`.
pub fn validate_scrape_request_wire(value: &serde_json::Value) -> Vec<ValidationIssue> {
  let Some(obj) = value.as_object() else {
    return vec![ValidationIssue::invalid_type(vec![], "object", Some(value))];
  };
  let mut issues =
    validate_options_fields(obj, &["url", "origin", "integration", "zeroDataRetention"]);
  let mut request_issues = Vec::new();
  match obj.get("url") {
    Some(serde_json::Value::String(url)) => {
      let path = vec![serde_json::Value::String("url".to_string())];
      validate_url_text(url, path, &mut request_issues);
    }
    other => request_issues.push(ValidationIssue::invalid_type(
      vec![serde_json::Value::String("url".to_string())],
      "string",
      other,
    )),
  }
  check_optional_string(obj, "origin", &[], &mut request_issues);
  if let Some(integration) = obj.get("integration") {
    match integration.as_str() {
      Some(text) if text.starts_with('_') || INTEGRATIONS.contains(&text) => {}
      Some(_) => request_issues.push(ValidationIssue::invalid_value(
        vec![serde_json::Value::String("integration".to_string())],
        "a known integration or one prefixed with '_'",
        Some(integration),
      )),
      None => request_issues.push(ValidationIssue::invalid_type(
        vec![serde_json::Value::String("integration".to_string())],
        "string",
        Some(integration),
      )),
    }
  }
  check_optional_bool(obj, "zeroDataRetention", &[], &mut request_issues);
  issues.extend(request_issues);
  if issues.is_empty() {
    // baseScrapeOptions' refinement, then scrapeRequestSchema's.
    scrape_options_refinements(obj, &mut issues);
    if issues.is_empty() {
      if obj
        .get("zeroDataRetention")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
        && has_image_file_enrichment(obj.get("formats"))
      {
        issues.push(ValidationIssue::custom(
          vec![serde_json::Value::String("formats".to_string())],
          "Image file hosting (enrich: 'file') cannot be used with zeroDataRetention",
        ));
      }
      if let Some(issue) = wait_for_refine_issue(obj) {
        issues.push(issue);
      }
    }
  }
  issues
}

fn issue_with_code(
  code: &str,
  path: Vec<serde_json::Value>,
  message: impl Into<String>,
) -> ValidationIssue {
  ValidationIssue {
    code: code.to_string(),
    path,
    message: message.into(),
    keys: None,
  }
}

fn prefix_issues(
  mut issues: Vec<ValidationIssue>,
  prefix: &[serde_json::Value],
) -> Vec<ValidationIssue> {
  if prefix.is_empty() {
    return issues;
  }
  for issue in &mut issues {
    let mut path = prefix.to_vec();
    path.append(&mut issue.path);
    issue.path = path;
  }
  issues
}

fn validate_url_text(url: &str, path: Vec<serde_json::Value>, issues: &mut Vec<ValidationIssue>) {
  // Mirrors the `URL` zod schema in `controllers/v2/types.ts`:
  // 1. `.overwrite` prepends `http://` unless `protocolIncluded` matches
  //    `^[^.:]+://` (so `host:port/path` stays scheme-less and is normalized).
  // 2. `.url()` rejects strings that are not absolute URLs (`invalid_format`,
  //    "Invalid URL").
  // 3. `.regex(/^https?:\/\//i, "URL uses unsupported protocol")` rejects
  //    other schemes (`invalid_format`, "URL uses unsupported protocol").
  // Neither format failure is a `custom` issue, so the global error handler
  // renders the generic "Bad Request" message for them.
  let normalized = crate::url::normalize_protocol(url);
  if url::Url::parse(&normalized).is_err() {
    issues.push(ValidationIssue::invalid_format(path, "Invalid URL"));
    return;
  }
  let http_prefix = normalized
    .get(..7)
    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"));
  let https_prefix = normalized
    .get(..8)
    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"));
  if !http_prefix && !https_prefix {
    issues.push(ValidationIssue::invalid_format(
      path,
      "URL uses unsupported protocol",
    ));
  }
}

fn validate_required_url(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  issues: &mut Vec<ValidationIssue>,
) {
  let path = vec![serde_json::Value::String(key.to_string())];
  match obj.get(key) {
    Some(serde_json::Value::String(url)) => validate_url_text(url, path, issues),
    other => issues.push(ValidationIssue::invalid_type(path, "string", other)),
  }
}

fn validate_optional_integration(
  obj: &serde_json::Map<String, serde_json::Value>,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(integration) = obj.get("integration") else {
    return;
  };
  let path = child_path(base, "integration");
  match integration.as_str() {
    Some(text) if text.starts_with('_') || INTEGRATIONS.contains(&text) => {}
    Some(_) => issues.push(ValidationIssue::invalid_value(
      path,
      "a known integration or one prefixed with '_'",
      Some(integration),
    )),
    None => issues.push(ValidationIssue::invalid_type(
      path,
      "string",
      Some(integration),
    )),
  }
}

fn check_optional_number(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  if let Some(value) = obj.get(key)
    && !value.is_number()
  {
    issues.push(ValidationIssue::invalid_type(
      child_path(base, key),
      "number",
      Some(value),
    ));
  }
}

fn validate_number_bounds(
  value: &serde_json::Value,
  path: Vec<serde_json::Value>,
  min: Option<f64>,
  max: Option<f64>,
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(number) = value.as_f64().filter(|n| n.is_finite()) else {
    issues.push(ValidationIssue::invalid_type(path, "number", Some(value)));
    return;
  };
  if let Some(min) = min
    && number < min
  {
    issues.push(ValidationIssue::too_small(path, min));
    return;
  }
  if let Some(max) = max
    && number > max
  {
    issues.push(ValidationIssue::too_big(path, max));
  }
}

fn validate_positive_number(
  value: &serde_json::Value,
  path: Vec<serde_json::Value>,
  max: Option<f64>,
  max_message: Option<&str>,
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(number) = value.as_f64().filter(|n| n.is_finite()) else {
    issues.push(ValidationIssue::invalid_type(path, "number", Some(value)));
    return;
  };
  if number <= 0.0 {
    issues.push(issue_with_code(
      "too_small",
      path,
      "Too small: expected number to be >0",
    ));
    return;
  }
  if let Some(max) = max
    && number > max
  {
    let message = max_message
      .map(str::to_string)
      .unwrap_or_else(|| format!("Too big: expected number to be <={max}"));
    issues.push(issue_with_code("too_big", path, message));
  }
}

fn validate_positive_int(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  max: Option<i64>,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(value) = obj.get(key) else {
    return;
  };
  let path = child_path(base, key);
  let Some(number) = is_json_int(value) else {
    issues.push(ValidationIssue::invalid_type(path, "integer", Some(value)));
    return;
  };
  if number <= 0 {
    issues.push(issue_with_code(
      "too_small",
      path,
      "Too small: expected number to be >0",
    ));
  } else if let Some(max) = max
    && number > max
  {
    issues.push(ValidationIssue::too_big(path, max));
  }
}

const MAX_PATH_PATTERNS: usize = 1000;
const MAX_PATH_PATTERN_LENGTH: usize = 2000;
const MAX_TOTAL_PATH_PATTERNS: usize = 1000;
const MAX_TOTAL_PATH_PATTERN_CHARS: usize = 100_000;

fn validate_path_patterns_wire(
  obj: &serde_json::Map<String, serde_json::Value>,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let mut all_strings = true;
  let mut field_cap = false;
  for key in ["includePaths", "excludePaths"] {
    let Some(value) = obj.get(key) else {
      continue;
    };
    let path = child_path(base, key);
    let Some(items) = value.as_array() else {
      all_strings = false;
      issues.push(ValidationIssue::invalid_type(path, "array", Some(value)));
      continue;
    };
    if items.len() > MAX_PATH_PATTERNS {
      field_cap = true;
      issues.push(issue_with_code(
        "too_big",
        path.clone(),
        format!("Too big: expected array to have <={MAX_PATH_PATTERNS} items"),
      ));
    }
    for (index, item) in items.iter().enumerate() {
      let item_path = index_path(&path, index);
      match item.as_str() {
        Some(pattern) if pattern.len() > MAX_PATH_PATTERN_LENGTH => {
          field_cap = true;
          issues.push(issue_with_code(
            "too_big",
            item_path,
            format!(
              "Each includePaths/excludePaths pattern must be at most {MAX_PATH_PATTERN_LENGTH} characters."
            ),
          ));
        }
        Some(_) => {}
        None => {
          all_strings = false;
          issues.push(ValidationIssue::invalid_type(
            item_path,
            "string",
            Some(item),
          ));
        }
      }
    }
  }
  if !all_strings || field_cap {
    return;
  }
  let include: Vec<&str> = obj
    .get("includePaths")
    .and_then(serde_json::Value::as_array)
    .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
    .unwrap_or_default();
  let exclude: Vec<&str> = obj
    .get("excludePaths")
    .and_then(serde_json::Value::as_array)
    .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
    .unwrap_or_default();
  let total_count = include.len().saturating_add(exclude.len());
  if total_count > MAX_TOTAL_PATH_PATTERNS {
    issues.push(ValidationIssue::custom(
      base.to_vec(),
      format!(
        "includePaths and excludePaths together accept at most {MAX_TOTAL_PATH_PATTERNS} patterns (got {total_count})."
      ),
    ));
    return;
  }
  let total_chars = include
    .iter()
    .chain(exclude.iter())
    .fold(0usize, |sum, pattern| sum.saturating_add(pattern.len()));
  if total_chars > MAX_TOTAL_PATH_PATTERN_CHARS {
    issues.push(ValidationIssue::custom(
      base.to_vec(),
      format!(
        "includePaths and excludePaths together accept at most {MAX_TOTAL_PATH_PATTERN_CHARS} characters of patterns (got {total_chars})."
      ),
    ));
  }
}

fn validate_webhook_wire(
  obj: &serde_json::Map<String, serde_json::Value>,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(value) = obj.get("webhook") else {
    return;
  };
  if value.is_null() {
    return;
  }
  let path = child_path(base, "webhook");
  match value {
    serde_json::Value::String(url) => {
      if url::Url::parse(url).is_err() {
        issues.push(ValidationIssue::invalid_format(
          child_path(&path, "url"),
          "Invalid URL",
        ));
      }
    }
    serde_json::Value::Object(fields) => {
      check_keys(
        fields,
        &["url", "headers", "metadata", "events"],
        &path,
        issues,
      );
      match fields.get("url") {
        Some(serde_json::Value::String(url)) => {
          if url::Url::parse(url).is_err() {
            issues.push(ValidationIssue::invalid_format(
              child_path(&path, "url"),
              "Invalid URL",
            ));
          }
        }
        Some(other) => issues.push(ValidationIssue::invalid_type(
          child_path(&path, "url"),
          "string",
          Some(other),
        )),
        None => issues.push(ValidationIssue::invalid_type(
          child_path(&path, "url"),
          "string",
          None,
        )),
      }
      for key in ["headers", "metadata"] {
        if let Some(value) = fields.get(key) {
          check_headers(value, child_path(&path, key), issues);
        }
      }
      if let Some(events) = fields.get("events") {
        let events_path = child_path(&path, "events");
        match events.as_array() {
          Some(items) => {
            for (index, item) in items.iter().enumerate() {
              match item.as_str() {
                Some(event) if ["completed", "failed", "page", "started"].contains(&event) => {}
                Some(_) => issues.push(ValidationIssue::invalid_value(
                  index_path(&events_path, index),
                  "'completed' | 'failed' | 'page' | 'started'",
                  Some(item),
                )),
                None => issues.push(ValidationIssue::invalid_type(
                  index_path(&events_path, index),
                  "string",
                  Some(item),
                )),
              }
            }
          }
          None => issues.push(ValidationIssue::invalid_type(
            events_path,
            "array",
            Some(events),
          )),
        }
      }
      if fields
        .get("headers")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|headers| {
          headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("x-firecrawl-signature"))
        })
      {
        issues.push(ValidationIssue::custom(
          path,
          "The following headers are not allowed: x-firecrawl-signature",
        ));
      }
    }
    other => issues.push(ValidationIssue::invalid_type(
      path,
      "string or object",
      Some(other),
    )),
  }
}

fn validate_uuid_wire(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(value) = obj.get(key) else {
    return;
  };
  let path = child_path(base, key);
  let Some(text) = value.as_str() else {
    issues.push(ValidationIssue::invalid_type(path, "string", Some(value)));
    return;
  };
  let bytes = text.as_bytes();
  let valid = bytes.len() == 36
    && bytes.iter().enumerate().all(|(index, byte)| {
      if matches!(index, 8 | 13 | 18 | 23) {
        *byte == b'-'
      } else {
        byte.is_ascii_hexdigit()
      }
    });
  if !valid {
    issues.push(ValidationIssue::custom(path, "Invalid UUID"));
  }
}

fn validate_nested_scrape_options(
  value: &serde_json::Value,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  match value.as_object() {
    Some(obj) => {
      let mut nested = validate_options_fields(obj, &[]);
      if nested.is_empty() {
        scrape_options_refinements(obj, &mut nested);
      }
      issues.extend(prefix_issues(nested, base));
    }
    None => issues.push(ValidationIssue::invalid_type(
      base.to_vec(),
      "object",
      Some(value),
    )),
  }
}

const CRAWL_WIRE_KEYS: &[&str] = &[
  "url",
  "origin",
  "integration",
  "scrapeOptions",
  "webhook",
  "limit",
  "maxConcurrency",
  "zeroDataRetention",
  "prompt",
  "includePaths",
  "excludePaths",
  "maxDiscoveryDepth",
  "crawlEntireDomain",
  "allowExternalLinks",
  "allowSubdomains",
  "ignoreRobotsTxt",
  "robotsUserAgent",
  "sitemap",
  "deduplicateSimilarURLs",
  "ignoreQueryParameters",
  "regexOnFullURL",
  "delay",
];

const BATCH_WIRE_KEYS: &[&str] = &[
  "urls",
  "origin",
  "integration",
  "webhook",
  "appendToId",
  "ignoreInvalidURLs",
  "maxConcurrency",
  "zeroDataRetention",
];

const MAP_WIRE_KEYS: &[&str] = &[
  "url",
  "origin",
  "integration",
  "includeSubdomains",
  "ignoreQueryParameters",
  "search",
  "sitemap",
  "limit",
  "timeout",
  "useMock",
  "filterByPath",
  "location",
  "headers",
  "includePaths",
  "excludePaths",
  "maxDiscoveryDepth",
  "crawlEntireDomain",
  "allowExternalLinks",
  "allowSubdomains",
  "ignoreRobotsTxt",
  "robotsUserAgent",
  "deduplicateSimilarURLs",
  "regexOnFullURL",
  "delay",
];

const SEARCH_WIRE_KEYS: &[&str] = &[
  "query",
  "limit",
  "tbs",
  "date",
  "filter",
  "sources",
  "categories",
  "includeDomains",
  "excludeDomains",
  "lang",
  "safe",
  "country",
  "location",
  "origin",
  "integration",
  "timeout",
  "ignoreInvalidURLs",
  "asyncScraping",
  "scrapeOptions",
];

const SEARCH_SCRAPE_FORMATS: &[&str] = &[
  "markdown",
  "html",
  "rawHtml",
  "links",
  "emails",
  "phoneNumbers",
  "parse",
  "images",
  "summary",
  "json",
  "question",
  "query",
  "screenshot",
];

fn validate_delay_wire(
  obj: &serde_json::Map<String, serde_json::Value>,
  base: &[serde_json::Value],
  issues: &mut Vec<ValidationIssue>,
) {
  if let Some(value) = obj.get("delay") {
    validate_positive_number(
      value,
      child_path(base, "delay"),
      Some(60.0),
      Some("The delay parameter is measured in seconds and cannot exceed 60 seconds."),
      issues,
    );
  }
}

/// Validates a v2 crawl request body, aggregating every field issue with its
/// zod-style path. Mirrors `crawlRequestSchema` (`crawlerOptions.extend({...})`
/// plus the ZDR/image-file and waitFor refinements).
pub fn validate_crawl_request_wire(value: &serde_json::Value) -> Vec<ValidationIssue> {
  let Some(obj) = value.as_object() else {
    return vec![ValidationIssue::invalid_type(vec![], "object", Some(value))];
  };
  let empty: Vec<serde_json::Value> = Vec::new();
  let mut issues = Vec::new();
  validate_path_patterns_wire(obj, &empty, &mut issues);
  check_optional_number(obj, "maxDiscoveryDepth", &empty, &mut issues);
  check_optional_number(obj, "limit", &empty, &mut issues);
  check_optional_bool(obj, "crawlEntireDomain", &empty, &mut issues);
  check_optional_bool(obj, "allowExternalLinks", &empty, &mut issues);
  check_optional_bool(obj, "allowSubdomains", &empty, &mut issues);
  check_optional_bool(obj, "ignoreRobotsTxt", &empty, &mut issues);
  check_optional_string(obj, "robotsUserAgent", &empty, &mut issues);
  check_optional_enum(
    obj,
    "sitemap",
    &["skip", "include", "only"],
    &empty,
    &mut issues,
  );
  check_optional_bool(obj, "deduplicateSimilarURLs", &empty, &mut issues);
  check_optional_bool(obj, "ignoreQueryParameters", &empty, &mut issues);
  check_optional_bool(obj, "regexOnFullURL", &empty, &mut issues);
  validate_delay_wire(obj, &empty, &mut issues);
  validate_required_url(obj, "url", &mut issues);
  check_optional_string(obj, "origin", &empty, &mut issues);
  validate_optional_integration(obj, &empty, &mut issues);
  if let Some(scrape_options) = obj.get("scrapeOptions") {
    validate_nested_scrape_options(
      scrape_options,
      &[serde_json::Value::String("scrapeOptions".to_string())],
      &mut issues,
    );
  }
  validate_webhook_wire(obj, &empty, &mut issues);
  validate_positive_int(obj, "maxConcurrency", None, &empty, &mut issues);
  check_optional_bool(obj, "zeroDataRetention", &empty, &mut issues);
  if let Some(prompt) = obj.get("prompt") {
    let path = vec![serde_json::Value::String("prompt".to_string())];
    match prompt.as_str() {
      Some(text) if text.encode_utf16().count() > 10_000 => {
        issues.push(ValidationIssue::too_big(path, 10_000));
      }
      Some(_) => {}
      None => issues.push(ValidationIssue::invalid_type(path, "string", Some(prompt))),
    }
  }
  check_keys(obj, CRAWL_WIRE_KEYS, &empty, &mut issues);
  if issues.is_empty()
    && obj
      .get("zeroDataRetention")
      .and_then(serde_json::Value::as_bool)
      == Some(true)
    && has_image_file_enrichment(
      obj
        .get("scrapeOptions")
        .and_then(|options| options.get("formats")),
    )
  {
    issues.push(ValidationIssue::custom(
      vec![
        serde_json::Value::String("scrapeOptions".to_string()),
        serde_json::Value::String("formats".to_string()),
      ],
      "Image file hosting (enrich: 'file') cannot be used with zeroDataRetention",
    ));
  }
  issues
}

/// Validates a v2 batch scrape request body, aggregating the flattened scrape
/// options and batch fields with their paths.
pub fn validate_batch_scrape_request_wire(value: &serde_json::Value) -> Vec<ValidationIssue> {
  let Some(obj) = value.as_object() else {
    return vec![ValidationIssue::invalid_type(vec![], "object", Some(value))];
  };
  let empty: Vec<serde_json::Value> = Vec::new();
  let mut issues = validate_options_fields(obj, BATCH_WIRE_KEYS);
  let mut request_issues = Vec::new();
  // `parseBatchScrapeRequest` / `defaultRequestParsers.batchScrape` select
  // `batchScrapeRequestSchemaNoURLValidation` whenever
  // `{ ignoreInvalidURLs: z.literal(true).optional() }` accepts the body:
  // an absent or `true` flag skips per-URL validation and lets the controller
  // partition invalid URLs; only an explicit `false` validates every URL
  // upfront through the URL schema.
  let validate_urls = !matches!(
    obj.get("ignoreInvalidURLs"),
    None | Some(serde_json::Value::Bool(true))
  );
  let urls_path = vec![serde_json::Value::String("urls".to_string())];
  match obj.get("urls") {
    Some(serde_json::Value::Array(items)) => {
      if items.is_empty() {
        request_issues.push(issue_with_code(
          "too_small",
          urls_path.clone(),
          "Too small: expected array to have >=1 items",
        ));
      }
      for (index, item) in items.iter().enumerate() {
        let item_path = index_path(&urls_path, index);
        match item.as_str() {
          Some(url) => {
            if validate_urls {
              validate_url_text(url, item_path, &mut request_issues);
            }
          }
          None => request_issues.push(ValidationIssue::invalid_type(
            item_path,
            "string",
            Some(item),
          )),
        }
      }
    }
    Some(other) => request_issues.push(ValidationIssue::invalid_type(
      urls_path,
      "array",
      Some(other),
    )),
    None => request_issues.push(ValidationIssue::invalid_type(urls_path, "array", None)),
  }
  check_optional_string(obj, "origin", &empty, &mut request_issues);
  validate_optional_integration(obj, &empty, &mut request_issues);
  validate_webhook_wire(obj, &empty, &mut request_issues);
  validate_uuid_wire(obj, "appendToId", &empty, &mut request_issues);
  check_optional_bool(obj, "ignoreInvalidURLs", &empty, &mut request_issues);
  validate_positive_int(obj, "maxConcurrency", None, &empty, &mut request_issues);
  check_optional_bool(obj, "zeroDataRetention", &empty, &mut request_issues);
  issues.extend(request_issues);
  if issues.is_empty() {
    scrape_options_refinements(obj, &mut issues);
    if issues.is_empty()
      && obj
        .get("zeroDataRetention")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
      && has_image_file_enrichment(obj.get("formats"))
    {
      issues.push(ValidationIssue::custom(
        vec![serde_json::Value::String("formats".to_string())],
        "Image file hosting (enrich: 'file') cannot be used with zeroDataRetention",
      ));
    }
  }
  issues
}

/// Validates a v2 map request body (`mapRequestSchemaBase`), including the
/// full pinned location country table.
pub fn validate_map_request_wire(value: &serde_json::Value) -> Vec<ValidationIssue> {
  let Some(obj) = value.as_object() else {
    return vec![ValidationIssue::invalid_type(vec![], "object", Some(value))];
  };
  let empty: Vec<serde_json::Value> = Vec::new();
  let mut issues = Vec::new();
  validate_path_patterns_wire(obj, &empty, &mut issues);
  check_optional_number(obj, "maxDiscoveryDepth", &empty, &mut issues);
  if let Some(limit) = obj.get("limit") {
    validate_number_bounds(
      limit,
      vec![serde_json::Value::String("limit".to_string())],
      Some(1.0),
      Some(100_000.0),
      &mut issues,
    );
  }
  check_optional_bool(obj, "crawlEntireDomain", &empty, &mut issues);
  check_optional_bool(obj, "allowExternalLinks", &empty, &mut issues);
  check_optional_bool(obj, "allowSubdomains", &empty, &mut issues);
  check_optional_bool(obj, "ignoreRobotsTxt", &empty, &mut issues);
  check_optional_string(obj, "robotsUserAgent", &empty, &mut issues);
  check_optional_bool(obj, "deduplicateSimilarURLs", &empty, &mut issues);
  check_optional_bool(obj, "regexOnFullURL", &empty, &mut issues);
  validate_delay_wire(obj, &empty, &mut issues);
  validate_required_url(obj, "url", &mut issues);
  check_optional_string(obj, "origin", &empty, &mut issues);
  validate_optional_integration(obj, &empty, &mut issues);
  check_optional_bool(obj, "includeSubdomains", &empty, &mut issues);
  check_optional_bool(obj, "ignoreQueryParameters", &empty, &mut issues);
  check_optional_string(obj, "search", &empty, &mut issues);
  check_optional_enum(
    obj,
    "sitemap",
    &["skip", "include", "only"],
    &empty,
    &mut issues,
  );
  if let Some(timeout) = obj.get("timeout") {
    validate_positive_number(
      timeout,
      vec![serde_json::Value::String("timeout".to_string())],
      None,
      None,
      &mut issues,
    );
  }
  check_optional_string(obj, "useMock", &empty, &mut issues);
  check_optional_bool(obj, "filterByPath", &empty, &mut issues);
  if let Some(location) = obj.get("location") {
    validate_location(location, &mut issues);
  }
  if let Some(headers) = obj.get("headers") {
    check_headers(
      headers,
      vec![serde_json::Value::String("headers".to_string())],
      &mut issues,
    );
  }
  check_keys(obj, MAP_WIRE_KEYS, &empty, &mut issues);
  issues
}

fn is_iso_date_shape(value: &str) -> bool {
  let bytes = value.as_bytes();
  bytes.len() == 10
    && bytes.get(4) == Some(&b'-')
    && bytes.get(7) == Some(&b'-')
    && bytes
      .iter()
      .enumerate()
      .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
}

fn is_valid_calendar_date(value: &str) -> bool {
  let bytes = value.as_bytes();
  if bytes.len() != 10 {
    return false;
  }
  let parse = |range: std::ops::Range<usize>| -> Option<u32> {
    value.get(range).and_then(|part| part.parse().ok())
  };
  let (Some(year), Some(month), Some(day)) = (parse(0..4), parse(5..7), parse(8..10)) else {
    return false;
  };
  if year < 1000 || !(1..=12).contains(&month) {
    return false;
  }
  let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
  let days = match month {
    1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
    4 | 6 | 9 | 11 => 30,
    2 if leap => 29,
    2 => 28,
    _ => return false,
  };
  (1..=days).contains(&day)
}

fn validate_date_wire(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let base = vec![serde_json::Value::String("date".to_string())];
  let Some(fields) = value.as_object() else {
    issues.push(ValidationIssue::invalid_type(base, "object", Some(value)));
    return;
  };
  let start = issues.len();
  check_keys(fields, &["from", "to"], &base, issues);
  for key in ["from", "to"] {
    let Some(field) = fields.get(key) else {
      continue;
    };
    let path = child_path(&base, key);
    match field.as_str() {
      Some(text) if !is_iso_date_shape(text) => {
        issues.push(ValidationIssue::custom(
          path,
          "Date must be in YYYY-MM-DD format",
        ));
      }
      Some(text) if !is_valid_calendar_date(text) => {
        issues.push(ValidationIssue::custom(
          path,
          "Date must be a valid calendar date",
        ));
      }
      Some(_) => {}
      None => issues.push(ValidationIssue::invalid_type(path, "string", Some(field))),
    }
  }
  if issues.len() != start {
    return;
  }
  let from = fields.get("from").and_then(serde_json::Value::as_str);
  let to = fields.get("to").and_then(serde_json::Value::as_str);
  if from.is_none() && to.is_none() {
    issues.push(ValidationIssue::custom(
      base,
      "date must specify at least one of from or to",
    ));
  } else if let (Some(from), Some(to)) = (from, to)
    && from > to
  {
    issues.push(ValidationIssue::custom(
      base,
      "date.from must be on or before date.to",
    ));
  }
}

fn validate_sources_wire(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let base = vec![serde_json::Value::String("sources".to_string())];
  let Some(items) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(base, "array", Some(value)));
    return;
  };
  for (index, item) in items.iter().enumerate() {
    let path = index_path(&base, index);
    match item {
      serde_json::Value::String(kind) => {
        if !["web", "images", "news", "papers"].contains(&kind.as_str()) {
          issues.push(ValidationIssue::invalid_value(
            path,
            "'web' | 'images' | 'news'",
            Some(item),
          ));
        }
      }
      serde_json::Value::Object(fields) => {
        match fields.get("type").and_then(serde_json::Value::as_str) {
          Some("web") => {
            check_keys(
              fields,
              &["type", "tbs", "filter", "lang", "country", "location"],
              &path,
              issues,
            );
            for key in ["tbs", "filter", "lang", "country", "location"] {
              if let Some(field) = fields.get(key)
                && !field.is_string()
              {
                issues.push(ValidationIssue::invalid_type(
                  child_path(&path, key),
                  "string",
                  Some(field),
                ));
              }
            }
          }
          Some("images" | "news" | "papers") => {
            check_keys(fields, &["type"], &path, issues);
          }
          Some(_) => issues.push(ValidationIssue::invalid_value(
            child_path(&path, "type"),
            "'web' | 'images' | 'news'",
            fields.get("type"),
          )),
          None => issues.push(ValidationIssue::invalid_type(
            child_path(&path, "type"),
            "string",
            fields.get("type"),
          )),
        }
      }
      other => issues.push(ValidationIssue::invalid_type(
        path,
        "string or object",
        Some(other),
      )),
    }
  }
}

fn validate_categories_wire(value: &serde_json::Value, issues: &mut Vec<ValidationIssue>) {
  let base = vec![serde_json::Value::String("categories".to_string())];
  let Some(items) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(base, "array", Some(value)));
    return;
  };
  let mut saw_string = false;
  let mut saw_object = false;
  for (index, item) in items.iter().enumerate() {
    let path = index_path(&base, index);
    match item {
      serde_json::Value::String(kind) => {
        saw_string = true;
        if kind != "pdf" {
          issues.push(ValidationIssue::invalid_value(path, "'pdf'", Some(item)));
        }
      }
      serde_json::Value::Object(fields) => {
        saw_object = true;
        check_keys(fields, &["type"], &path, issues);
        match fields.get("type").and_then(serde_json::Value::as_str) {
          Some("pdf") => {}
          Some(_) => issues.push(ValidationIssue::invalid_value(
            child_path(&path, "type"),
            "'pdf'",
            fields.get("type"),
          )),
          None => issues.push(ValidationIssue::invalid_type(
            child_path(&path, "type"),
            "string",
            fields.get("type"),
          )),
        }
      }
      other => issues.push(ValidationIssue::invalid_type(
        path,
        "string or object",
        Some(other),
      )),
    }
  }
  if saw_string && saw_object {
    issues.push(ValidationIssue::custom(
      base,
      "categories must be all strings or all objects",
    ));
  }
}

fn is_valid_search_domain(value: &str) -> bool {
  let value = value.trim().to_ascii_lowercase();
  if value.is_empty() || value.chars().count() > 253 {
    return false;
  }
  let labels: Vec<&str> = value.split('.').collect();
  if labels.len() < 2 {
    return false;
  }
  let label_ok = |label: &str, allow_single: bool| {
    let len = label.len();
    len >= if allow_single { 1 } else { 2 }
      && len <= 63
      && !label.starts_with('-')
      && !label.ends_with('-')
      && label
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
  };
  labels
    .iter()
    .enumerate()
    .all(|(index, label)| label_ok(label, index < labels.len().saturating_sub(1)))
}

fn validate_domain_array_wire(
  obj: &serde_json::Map<String, serde_json::Value>,
  key: &str,
  issues: &mut Vec<ValidationIssue>,
) {
  let Some(value) = obj.get(key) else {
    return;
  };
  let base = vec![serde_json::Value::String(key.to_string())];
  let Some(items) = value.as_array() else {
    issues.push(ValidationIssue::invalid_type(base, "array", Some(value)));
    return;
  };
  for (index, item) in items.iter().enumerate() {
    let path = index_path(&base, index);
    match item.as_str() {
      Some(domain) if !is_valid_search_domain(domain) => {
        issues.push(ValidationIssue::custom(
          path,
          "Domain must be a valid hostname without protocol or path",
        ));
      }
      Some(_) => {}
      None => issues.push(ValidationIssue::invalid_type(path, "string", Some(item))),
    }
  }
}

fn normalized_domains(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Vec<String> {
  obj
    .get(key)
    .and_then(serde_json::Value::as_array)
    .map(|items| {
      items
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(|domain| domain.trim().to_ascii_lowercase())
        .collect()
    })
    .unwrap_or_default()
}

/// Validates a v2 search request body (`searchRequestSchemaBase` plus its
/// refinements), aggregating every field path in schema order.
pub fn validate_search_request_wire(value: &serde_json::Value) -> Vec<ValidationIssue> {
  let Some(obj) = value.as_object() else {
    return vec![ValidationIssue::invalid_type(vec![], "object", Some(value))];
  };
  let empty: Vec<serde_json::Value> = Vec::new();
  let mut issues = Vec::new();
  let query_path = vec![serde_json::Value::String("query".to_string())];
  match obj.get("query") {
    Some(serde_json::Value::String(_)) => {}
    other => issues.push(ValidationIssue::invalid_type(query_path, "string", other)),
  }
  validate_positive_int(obj, "limit", Some(100), &empty, &mut issues);
  check_optional_string(obj, "tbs", &empty, &mut issues);
  if let Some(date) = obj.get("date") {
    validate_date_wire(date, &mut issues);
  }
  check_optional_string(obj, "filter", &empty, &mut issues);
  if let Some(sources) = obj.get("sources") {
    validate_sources_wire(sources, &mut issues);
  }
  if let Some(categories) = obj.get("categories") {
    validate_categories_wire(categories, &mut issues);
  }
  validate_domain_array_wire(obj, "includeDomains", &mut issues);
  validate_domain_array_wire(obj, "excludeDomains", &mut issues);
  check_optional_string(obj, "lang", &empty, &mut issues);
  check_optional_bool(obj, "safe", &empty, &mut issues);
  check_optional_string(obj, "country", &empty, &mut issues);
  check_optional_string(obj, "location", &empty, &mut issues);
  check_optional_string(obj, "origin", &empty, &mut issues);
  validate_optional_integration(obj, &empty, &mut issues);
  validate_positive_int(obj, "timeout", None, &empty, &mut issues);
  check_optional_bool(obj, "ignoreInvalidURLs", &empty, &mut issues);
  check_optional_bool(obj, "asyncScraping", &empty, &mut issues);
  if let Some(scrape_options) = obj.get("scrapeOptions") {
    let base = [serde_json::Value::String("scrapeOptions".to_string())];
    let mut nested = Vec::new();
    validate_nested_scrape_options(scrape_options, &base, &mut nested);
    if nested.is_empty()
      && let Some(formats) = scrape_options
        .get("formats")
        .and_then(serde_json::Value::as_array)
    {
      for (index, format) in formats.iter().enumerate() {
        let kind = format
          .as_str()
          .or_else(|| format.get("type").and_then(serde_json::Value::as_str));
        if let Some(kind) = kind
          && !SEARCH_SCRAPE_FORMATS.contains(&kind)
        {
          nested.push(ValidationIssue::custom(
            vec![
              serde_json::Value::String("scrapeOptions".to_string()),
              serde_json::Value::String("formats".to_string()),
              serde_json::Value::Number(index.into()),
            ],
            format!("Unsupported search scrape format: {kind}"),
          ));
        }
      }
    }
    issues.extend(nested);
  }
  check_keys(obj, SEARCH_WIRE_KEYS, &empty, &mut issues);
  if issues.is_empty() {
    let include = normalized_domains(obj, "includeDomains");
    let exclude = normalized_domains(obj, "excludeDomains");
    if include.iter().any(|domain| exclude.contains(domain)) {
      issues.push(ValidationIssue::custom(
        vec![],
        "includeDomains and excludeDomains cannot contain the same domain",
      ));
    }
    if obj.get("date").is_some() {
      let source_tbs = obj
        .get("sources")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|sources| {
          sources.iter().any(|source| {
            source.get("type").and_then(serde_json::Value::as_str) == Some("web")
              && source.get("tbs").is_some()
          })
        });
      if obj.get("tbs").is_some() || source_tbs {
        issues.push(ValidationIssue::custom(
          vec![],
          "Cannot specify both date and tbs",
        ));
      }
    }
  }
  issues
}

const INTEGRATIONS: &[&str] = &[
  "dify",
  "zapier",
  "pipedream",
  "raycast",
  "langchain",
  "crewai",
  "llamaindex",
  "n8n",
  "camelai",
  "make",
  "flowise",
  "metagpt",
  "relevanceai",
  "viasocket",
  "cli",
  "hermes",
  "gstack",
  "prometheus",
  "lovable",
];

fn has_image_file_enrichment(formats: Option<&serde_json::Value>) -> bool {
  formats
    .and_then(serde_json::Value::as_array)
    .is_some_and(|items| {
      items.iter().any(|item| {
        let Some(obj) = item.as_object() else {
          return false;
        };
        if obj.get("type").and_then(serde_json::Value::as_str) != Some("images") {
          return false;
        }
        obj
          .get("enrich")
          .and_then(serde_json::Value::as_array)
          .is_some_and(|enrich| enrich.iter().any(|value| value.as_str() == Some("file")))
      })
    })
}

fn wait_for_refine_issue(
  obj: &serde_json::Map<String, serde_json::Value>,
) -> Option<ValidationIssue> {
  let wait_for = obj.get("waitFor")?.as_i64()?;
  let timeout = obj.get("timeout")?.as_i64()?;
  if wait_for > 0 && timeout > 0 && wait_for > timeout / 2 {
    Some(ValidationIssue::custom(
      vec![serde_json::Value::String("waitFor".to_string())],
      "waitFor must not exceed half of timeout",
    ))
  } else {
    None
  }
}

fn scrape_options_refinements(
  obj: &serde_json::Map<String, serde_json::Value>,
  issues: &mut Vec<ValidationIssue>,
) {
  if obj
    .get("checkPromptInjection")
    .and_then(serde_json::Value::as_bool)
    == Some(true)
    && let Some(formats) = obj.get("formats").and_then(serde_json::Value::as_array)
    && !formats.is_empty()
    && formats.iter().all(|format| {
      format.as_str() == Some("rawBase64")
        || format.get("type").and_then(serde_json::Value::as_str) == Some("rawBase64")
    })
  {
    issues.push(ValidationIssue::custom(
      vec![serde_json::Value::String("checkPromptInjection".to_string())],
      "checkPromptInjection scans page markdown and cannot be used when rawBase64 is the only format.",
    ));
  }
  if let Some(issue) = wait_for_refine_issue(obj) {
    issues.push(issue);
  }
  // actionsSchema's total wait-time refinement, only when actions exist.
  if let Some(actions) = obj.get("actions").and_then(serde_json::Value::as_array) {
    let action_wait: i64 = actions
      .iter()
      .filter_map(|action| {
        if action.get("type").and_then(serde_json::Value::as_str) != Some("wait") {
          return None;
        }
        if let Some(millis) = action
          .get("milliseconds")
          .and_then(serde_json::Value::as_i64)
        {
          Some(millis)
        } else if action
          .get("selector")
          .is_some_and(serde_json::Value::is_string)
        {
          Some(1000)
        } else {
          None
        }
      })
      .sum();
    let wait_for_ms = match obj.get("waitFor") {
      Some(serde_json::Value::String(_)) => 10_000,
      Some(value) => value.as_i64().unwrap_or(0),
      None => 0,
    };
    if action_wait.saturating_add(wait_for_ms) > (ACTIONS_MAX_WAIT_TIME as i64).saturating_mul(1000)
    {
      issues.push(ValidationIssue::custom(
        vec![serde_json::Value::String("actions".to_string())],
        format!(
          "Total wait time (waitFor + wait actions) cannot exceed {ACTIONS_MAX_WAIT_TIME} seconds"
        ),
      ));
    }
  }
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

#[cfg(test)]
mod wire_validation_tests {
  use super::*;
  use serde_json::{Value, json};

  fn wrong_value(key: &str) -> Value {
    match key {
      "formats" => json!("markdown"),
      "headers" => json!(["not", "a", "record"]),
      "includeTags" | "excludeTags" => json!("main"),
      "onlyMainContent"
      | "onlyCleanContent"
      | "mobile"
      | "dismissCookies"
      | "dismissPopups"
      | "skipTlsVerification"
      | "removeBase64Images"
      | "fastMode"
      | "blockAds"
      | "checkPromptInjection" => json!("yes"),
      "timeout" => json!("1000"),
      "waitFor" => json!([]),
      "viewport" => json!("640x480"),
      "colorScheme" => json!("blue"),
      "includeFrames" => json!(5),
      "timeoutBehavior" => json!("ignore"),
      "parsers" => json!("pdf"),
      "actions" => json!({}),
      "location" => json!("US"),
      "useMock" => json!(5),
      "proxy" => json!("stealth"),
      _ => json!([]),
    }
  }

  fn assert_invalid(body: Value, expected_path: &[Value]) {
    let issues = validate_scrape_wire_with_extra(&body, &[]);
    assert!(
      issues
        .iter()
        .any(|issue| issue.path.as_slice() == expected_path),
      "expected issue at {expected_path:?} for {body}, got {issues:?}"
    );
  }

  fn assert_valid(body: Value) {
    let issues = validate_scrape_wire_with_extra(&body, &[]);
    assert!(issues.is_empty(), "expected valid {body}, got {issues:?}");
  }

  fn object_with(key: &str, value: Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert(key.to_string(), value);
    Value::Object(object)
  }

  #[test]
  fn every_public_option_rejects_null_and_wrong_type_with_its_path() {
    for key in ScrapeOptions::KEYS {
      let null_issues = validate_scrape_wire_with_extra(&object_with(key, Value::Null), &[]);
      assert!(
        null_issues
          .iter()
          .any(|issue| issue.path.first() == Some(&json!(key))),
        "null {key} should be rejected, got {null_issues:?}"
      );
      let wrong_issues = validate_scrape_wire_with_extra(&object_with(key, wrong_value(key)), &[]);
      assert!(
        wrong_issues
          .iter()
          .any(|issue| issue.path.first() == Some(&json!(key))),
        "wrong type {key} should be rejected, got {wrong_issues:?}"
      );
    }
    // Missing options are accepted with the pinned defaults.
    assert_valid(json!({}));
    let parsed: ScrapeOptions = serde_json::from_value(json!({})).expect("defaults parse");
    assert_eq!(parsed, ScrapeOptions::default());
    // Direct serde parsing matches zod: null optionals are refused.
    for key in ScrapeOptions::KEYS {
      assert!(
        serde_json::from_value::<ScrapeOptions>(object_with(key, Value::Null)).is_err(),
        "serde should reject null {key}"
      );
      assert!(
        serde_json::from_value::<ScrapeOptions>(object_with(key, wrong_value(key))).is_err(),
        "serde should reject wrong type {key}"
      );
    }
  }

  #[test]
  fn unknown_keys_are_reported_at_every_strict_level() {
    let top = validate_scrape_wire_with_extra(&json!({ "unknownField": true }), &[]);
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].code, "unrecognized_keys");
    assert_eq!(top[0].path, Vec::<Value>::new());
    assert_eq!(top[0].keys, Some(vec!["unknownField".to_string()]));

    for (body, path) in [
      (
        json!({"viewport": {"width": 640, "height": 480, "bogus": 1}}),
        json!(["viewport"]),
      ),
      (
        json!({"formats": [{"type": "markdown", "bogus": 1}]}),
        json!(["formats", 0]),
      ),
      (
        json!({"formats": [{"type": "images", "bogus": 1}]}),
        json!(["formats", 0]),
      ),
      (
        json!({"formats": [{"type": "network", "urls": ["https://a.test/*"], "bogus": 1}]}),
        json!(["formats", 0]),
      ),
      (
        json!({"formats": [{"type": "screenshot", "bogus": 1}]}),
        json!(["formats", 0]),
      ),
      (
        json!({"formats": [{"type": "screenshot", "clip": {"x": 0, "y": 0, "width": 1, "height": 1, "bogus": 1}}]}),
        json!(["formats", 0, "clip"]),
      ),
      (
        json!({"formats": [{"type": "attributes", "selectors": [{"selector": "a", "attribute": "href", "bogus": 1}]}]}),
        json!(["formats", 0, "selectors", 0]),
      ),
      (
        json!({"parsers": [{"type": "pdf", "bogus": 1}]}),
        json!(["parsers", 0]),
      ),
    ] {
      let issues = validate_scrape_wire_with_extra(&body, &[]);
      assert!(
        issues.iter().any(|issue| issue.code == "unrecognized_keys"
          && issue.path == path.as_array().cloned().unwrap_or_default()),
        "expected unrecognized_keys at {path} for {body}, got {issues:?}"
      );
    }
  }

  #[test]
  fn boundary_values_match_the_pinned_schema() {
    // timeout: integer >= 1000.
    assert_valid(json!({"timeout": 1000}));
    assert_valid(json!({"timeout": 3_600_000}));
    assert_invalid(json!({"timeout": 999}), &[json!("timeout")]);
    assert_invalid(json!({"timeout": 1000.5}), &[json!("timeout")]);
    assert_invalid(json!({"timeout": -1}), &[json!("timeout")]);

    // waitFor: integer 0..=60000 or trimmed selector 1..=2048 not numeric.
    assert_valid(json!({"waitFor": 0}));
    assert_valid(json!({"waitFor": 60000}));
    assert_invalid(json!({"waitFor": 60001}), &[json!("waitFor")]);
    assert_invalid(json!({"waitFor": -1}), &[json!("waitFor")]);
    assert_valid(json!({"waitFor": "  #article  "}));
    assert_invalid(json!({"waitFor": "   "}), &[json!("waitFor")]);
    assert_invalid(json!({"waitFor": "123"}), &[json!("waitFor")]);
    assert_invalid(
      json!({"waitFor": format!("#{}", "a".repeat(2048))}),
      &[json!("waitFor")],
    );

    // viewport: width 240..=7680, height 240..=4320.
    assert_valid(json!({"viewport": {"width": 240, "height": 240}}));
    assert_valid(json!({"viewport": {"width": 7680, "height": 4320}}));
    assert_invalid(
      json!({"viewport": {"width": 239, "height": 240}}),
      &[json!("viewport"), json!("width")],
    );
    assert_invalid(
      json!({"viewport": {"width": 7681, "height": 240}}),
      &[json!("viewport"), json!("width")],
    );
    assert_invalid(
      json!({"viewport": {"width": 240, "height": 4321}}),
      &[json!("viewport"), json!("height")],
    );
    assert_invalid(
      json!({"viewport": {"width": 240}}),
      &[json!("viewport"), json!("height")],
    );

    // screenshot format nested boundaries and combinations.
    assert_valid(
      json!({"formats": [{"type": "screenshot", "quality": 1, "viewport": {"width": 1, "height": 4320}}]}),
    );
    assert_valid(
      json!({"formats": [{"type": "screenshot", "quality": 100, "clip": {"x": 0, "y": 0, "width": 8000, "height": 5000}}]}),
    );
    assert_invalid(
      json!({"formats": [{"type": "screenshot", "quality": 0}]}),
      &[json!("formats"), json!(0), json!("quality")],
    );
    assert_invalid(
      json!({"formats": [{"type": "screenshot", "quality": 101}]}),
      &[json!("formats"), json!(0), json!("quality")],
    );
    assert_invalid(
      json!({"formats": [{"type": "screenshot", "clip": {"x": 0, "y": 0, "width": 8000, "height": 5001}}]}),
      &[json!("formats"), json!(0), json!("clip")],
    );
    assert_invalid(
      json!({"formats": [{"type": "screenshot", "format": "webp", "clip": {"x": 0, "y": 0, "width": 16384, "height": 1}}]}),
      &[json!("formats"), json!(0), json!("clip")],
    );
    assert_valid(
      json!({"formats": [{"type": "screenshot", "format": "webp", "clip": {"x": 0, "y": 0, "width": 16383, "height": 1}}]}),
    );
    assert_invalid(
      json!({"formats": [{"type": "screenshot", "fullPage": true, "selector": "#x"}]}),
      &[json!("formats"), json!(0), json!("selector")],
    );
    assert_invalid(
      json!({"formats": [{"type": "screenshot", "selector": "#x", "clip": {"x": 0, "y": 0, "width": 1, "height": 1}}]}),
      &[json!("formats"), json!(0), json!("clip")],
    );
    assert_invalid(
      json!({"formats": [{"type": "screenshot", "selector": " "}]}),
      &[json!("formats"), json!(0), json!("selector")],
    );

    // markdown sourcePreference uniqueness/minimum.
    assert_valid(
      json!({"formats": [{"type": "markdown", "sourcePreference": ["html-conversion", "markdown-direct"]}]}),
    );
    assert_invalid(
      json!({"formats": [{"type": "markdown", "sourcePreference": []}]}),
      &[json!("formats"), json!(0), json!("sourcePreference")],
    );
    assert_invalid(
      json!({"formats": [{"type": "markdown", "sourcePreference": ["html-conversion", "html-conversion"]}]}),
      &[json!("formats"), json!(0), json!("sourcePreference")],
    );

    // images enrichment / detailed.
    assert_valid(
      json!({"formats": [{"type": "images", "detailed": true, "enrich": ["dimensions", "classification", "file"], "dedupe": "visual"}]}),
    );
    assert_invalid(
      json!({"formats": [{"type": "images", "detailed": false, "enrich": ["dimensions"]}]}),
      &[json!("formats"), json!(0), json!("enrich")],
    );

    // network URLs count, length and glob shape.
    assert_valid(json!({"formats": [{"type": "network", "urls": ["https://a.test/*"]}]}));
    let ten: Vec<Value> = (0..10)
      .map(|i| json!(format!("https://a.test/{i}")))
      .collect();
    assert_valid(json!({"formats": [{"type": "network", "urls": ten}]}));
    assert_invalid(
      json!({"formats": [{"type": "network", "urls": []}]}),
      &[json!("formats"), json!(0), json!("urls")],
    );
    let eleven: Vec<Value> = (0..11)
      .map(|i| json!(format!("https://a.test/{i}")))
      .collect();
    assert_invalid(
      json!({"formats": [{"type": "network", "urls": eleven}]}),
      &[json!("formats"), json!(0), json!("urls")],
    );
    assert_invalid(
      json!({"formats": [{"type": "network", "urls": ["ftp://a.test/*"]}]}),
      &[json!("formats"), json!(0), json!("urls"), json!(0)],
    );
    assert_invalid(
      json!({"formats": [{"type": "network", "urls": [format!("https://a.test/{}", "x".repeat(2048))]}]}),
      &[json!("formats"), json!(0), json!("urls"), json!(0)],
    );

    // json / question / query string limits.
    assert_valid(json!({"formats": [{"type": "json", "prompt": "x".repeat(10000)}]}));
    assert_invalid(
      json!({"formats": [{"type": "json", "prompt": "x".repeat(10001)}]}),
      &[json!("formats"), json!(0), json!("prompt")],
    );
    assert_invalid(
      json!({"formats": [{"type": "question", "question": ""}]}),
      &[json!("formats"), json!(0), json!("question")],
    );
    assert_valid(json!({"formats": [{"type": "question", "question": "What?"}]}));
    assert_valid(json!({"formats": [{"type": "query", "prompt": "find", "mode": "directQuote"}]}));
    assert_invalid(
      json!({"formats": [{"type": "query", "prompt": "find", "mode": "other"}]}),
      &[json!("formats"), json!(0), json!("mode")],
    );

    // formats uniqueness and network/rawBase64 combination.
    assert_invalid(
      json!({"formats": ["markdown", "markdown"]}),
      &[json!("formats")],
    );
    assert_invalid(
      json!({"formats": ["images", "images"]}),
      &[json!("formats")],
    );
    assert_invalid(
      json!({"formats": [{"type": "parse", "rules": {}}, {"type": "parse", "rules": {}}]}),
      &[json!("formats")],
    );
    assert_invalid(
      json!({"formats": [{"type": "network", "urls": ["https://a.test/*"]}, "rawBase64"]}),
      &[json!("formats")],
    );

    // parsers.
    assert_valid(json!({"parsers": ["pdf"]}));
    assert_valid(json!({"parsers": [{"type": "pdf", "mode": "auto", "maxPages": 10000}]}));
    assert_invalid(
      json!({"parsers": [{"type": "pdf", "maxPages": 0}]}),
      &[json!("parsers"), json!(0), json!("maxPages")],
    );
    assert_invalid(
      json!({"parsers": [{"type": "pdf", "maxPages": 10001}]}),
      &[json!("parsers"), json!(0), json!("maxPages")],
    );
    assert_invalid(
      json!({"parsers": [{"type": "pdf", "mode": "ocr"}]}),
      &[json!("parsers"), json!(0), json!("mode")],
    );
    assert_invalid(json!({"parsers": ["image"]}), &[json!("parsers"), json!(0)]);

    // actions count, wait exclusivity, total wait and bounds.
    let fifty: Vec<Value> = (0..50).map(|_| json!({"type": "scrape"})).collect();
    assert_valid(json!({"actions": fifty}));
    let fifty_one: Vec<Value> = (0..51).map(|_| json!({"type": "scrape"})).collect();
    assert_invalid(json!({"actions": fifty_one}), &[json!("actions")]);
    assert_invalid(
      json!({"actions": [{"type": "wait", "milliseconds": 10, "selector": "#x"}]}),
      &[json!("actions"), json!(0)],
    );
    assert_invalid(
      json!({"actions": [{"type": "wait"}]}),
      &[json!("actions"), json!(0)],
    );
    assert_valid(json!({"actions": [{"type": "wait", "milliseconds": 60000}]}));
    assert_invalid(
      json!({"actions": [{"type": "wait", "milliseconds": 60001}]}),
      &[json!("actions")],
    );
    assert_invalid(
      json!({"actions": [{"type": "wait", "milliseconds": 50000}, {"type": "wait", "milliseconds": 10001}]}),
      &[json!("actions")],
    );
    assert_invalid(
      json!({"actions": [{"type": "scroll", "amount": 0}]}),
      &[json!("actions"), json!(0), json!("amount")],
    );
    assert_invalid(
      json!({"actions": [{"type": "scroll", "amount": 100001}]}),
      &[json!("actions"), json!(0), json!("amount")],
    );
    assert_valid(json!({"actions": [{"type": "scroll", "amount": "viewport", "maxScrolls": 50}]}));
    assert_invalid(
      json!({"actions": [{"type": "scroll", "maxScrolls": 51}]}),
      &[json!("actions"), json!(0), json!("maxScrolls")],
    );
    assert_invalid(
      json!({"actions": [{"type": "pdf", "format": "A9"}]}),
      &[json!("actions"), json!(0), json!("format")],
    );

    // location / enums / strings.
    assert_valid(json!({"location": {"country": "us", "languages": ["en"]}}));
    assert_valid(json!({"location": {"country": "us-generic"}}));
    assert_invalid(
      json!({"location": {"country": "USA"}}),
      &[json!("location"), json!("country")],
    );
    assert_valid(json!({"includeFrames": "auto"}));
    assert_valid(json!({"includeFrames": false}));
    assert_invalid(json!({"includeFrames": "yes"}), &[json!("includeFrames")]);
    assert_valid(
      json!({"colorScheme": "dark", "timeoutBehavior": "return-partial", "proxy": "basic"}),
    );
    assert_invalid(json!({"colorScheme": "darkish"}), &[json!("colorScheme")]);
    assert_invalid(
      json!({"timeoutBehavior": "fail-fast"}),
      &[json!("timeoutBehavior")],
    );
    assert_invalid(json!({"proxy": "stealth"}), &[json!("proxy")]);
    assert_valid(json!({"headers": {"Authorization": "Bearer x"}, "useMock": "mock"}));
    assert_invalid(
      json!({"headers": {"Authorization": 1}}),
      &[json!("headers"), json!("Authorization")],
    );
  }

  #[test]
  fn cross_field_refinements_and_request_fields() {
    assert_invalid(
      json!({"waitFor": 600, "timeout": 1000}),
      &[json!("waitFor")],
    );
    assert_valid(json!({"waitFor": 500, "timeout": 1000}));
    assert_invalid(
      json!({"checkPromptInjection": true, "formats": ["rawBase64"]}),
      &[json!("checkPromptInjection")],
    );

    let issues = validate_scrape_request_wire(&json!({
      "url": "https://example.com",
      "zeroDataRetention": true,
      "formats": [{"type": "images", "enrich": ["file"]}]
    }));
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].path, vec![json!("formats")]);
    assert!(issues[0].message.contains("zeroDataRetention"));

    assert!(validate_scrape_request_wire(&json!({"url": "https://example.com"})).is_empty());
    assert!(validate_scrape_request_wire(&json!({"url": "example.com"})).is_empty());
    for (body, path) in [
      (json!({}), json!(["url"])),
      (json!({"url": null}), json!(["url"])),
      (json!({"url": 5}), json!(["url"])),
      (json!({"url": "ftp://example.com"}), json!(["url"])),
      (
        json!({"url": "https://example.com", "origin": null}),
        json!(["origin"]),
      ),
      (
        json!({"url": "https://example.com", "integration": 5}),
        json!(["integration"]),
      ),
      (
        json!({"url": "https://example.com", "zeroDataRetention": "yes"}),
        json!(["zeroDataRetention"]),
      ),
      (
        json!({"url": "https://example.com", "scrapeOptions": {}}),
        json!([]),
      ),
    ] {
      let issues = validate_scrape_request_wire(&body);
      assert!(
        issues
          .iter()
          .any(|issue| issue.path == path.as_array().cloned().unwrap_or_default()),
        "expected issue at {path} for {body}, got {issues:?}"
      );
    }
    assert!(
      validate_scrape_request_wire(&json!({
        "url": "https://example.com",
        "origin": "api",
        "integration": "cli",
        "zeroDataRetention": false
      }))
      .is_empty()
    );
  }

  #[test]
  fn location_country_validation_uses_the_full_pinned_table() {
    let codes: Vec<&str> = COUNTRY_CODES.split_ascii_whitespace().collect();
    assert_eq!(codes.len(), 250);
    assert!(codes.windows(2).all(|pair| pair[0] < pair[1]));
    for code in &codes {
      assert!(is_valid_country_code(code), "{code} should be valid");
      assert!(
        is_valid_country_code(&code.to_ascii_uppercase()),
        "{} should be valid uppercase",
        code.to_ascii_uppercase()
      );
    }
    for valid in ["XK", "AQ", "ZW", "GB", "us-generic", "us-whitelist"] {
      assert!(is_valid_country_code(valid), "{valid} should be valid");
    }
    for invalid in ["UK", "ZZ", "XX", "USA", "u1", "", "us-genericx"] {
      assert!(
        !is_valid_country_code(invalid),
        "{invalid} should be invalid"
      );
    }

    // ScrapeOptions::validate uses the same table, not just a 2-letter shape.
    let mut options = ScrapeOptions {
      location: Some(Location {
        country: Some("XK".to_string()),
        languages: None,
      }),
      ..Default::default()
    };
    assert!(options.validate().is_ok());
    options.location.as_mut().expect("location").country = Some("UK".to_string());
    assert_eq!(
      options.validate(),
      Err("Invalid country code. Use a valid ISO 3166-1 alpha-2 country code.".to_string())
    );

    // Wire validation reports the same nested path.
    assert!(
      validate_scrape_request_wire(
        &json!({"url": "https://example.com", "location": {"country": "zw"}})
      )
      .is_empty()
    );
    assert!(
      validate_scrape_request_wire(
        &json!({"url": "https://example.com", "location": {"country": "AQ"}})
      )
      .is_empty()
    );
    let issues = validate_scrape_request_wire(
      &json!({"url": "https://example.com", "location": {"country": "UK"}}),
    );
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "custom");
    assert_eq!(issues[0].path, vec![json!("location"), json!("country")]);
    assert_eq!(
      issues[0].message,
      "Invalid country code. Use a valid ISO 3166-1 alpha-2 country code."
    );
  }

  #[test]
  fn crawl_wire_aggregates_multiple_nested_fields_in_deterministic_order() {
    let body = json!({
      "url": "ftp://example.com",
      "limit": "many",
      "sitemap": "bogus",
      "delay": 90,
      "includePaths": [123],
      "scrapeOptions": {
        "formats": [
          { "type": "screenshot", "quality": 0 },
          "markdown",
          "markdown"
        ],
        "timeout": 500,
        "viewport": { "width": 300 },
        "mystery": true
      },
      "mysteryTop": true
    });
    let issues = validate_crawl_request_wire(&body);
    let paths: Vec<Vec<Value>> = issues.iter().map(|issue| issue.path.clone()).collect();
    assert_eq!(
      paths,
      vec![
        vec![json!("includePaths"), json!(0)],
        vec![json!("limit")],
        vec![json!("sitemap")],
        vec![json!("delay")],
        vec![json!("url")],
        vec![
          json!("scrapeOptions"),
          json!("formats"),
          json!(0),
          json!("quality")
        ],
        vec![json!("scrapeOptions"), json!("formats")],
        vec![json!("scrapeOptions"), json!("timeout")],
        vec![json!("scrapeOptions"), json!("viewport"), json!("height")],
        vec![json!("scrapeOptions")],
        vec![],
      ]
    );
    assert_eq!(issues[0].code, "invalid_type");
    assert_eq!(issues[1].code, "invalid_type");
    assert_eq!(issues[2].code, "invalid_value");
    assert_eq!(issues[3].code, "too_big");
    assert_eq!(issues[4].message, "URL uses unsupported protocol");
    assert_eq!(issues[5].code, "too_small");
    assert_eq!(
      issues.last().and_then(|issue| issue.keys.as_deref()),
      Some(&["mysteryTop".to_string()][..])
    );
    // Same request, same issue order.
    assert_eq!(issues, validate_crawl_request_wire(&body));
  }

  #[test]
  fn batch_wire_aggregates_flattened_options_and_request_fields_in_order() {
    let body = json!({
      "urls": ["https://ok.example", "ftp://bad.example", 5],
      "origin": 7,
      "webhook": { "url": "not-a-url", "events": ["bogus"], "extra": true },
      "appendToId": "not-a-uuid",
      "ignoreInvalidURLs": false,
      "maxConcurrency": 0,
      "formats": [{ "type": "screenshot", "quality": 0 }],
      "timeout": 10,
      "mystery": true
    });
    let issues = validate_batch_scrape_request_wire(&body);
    let paths: Vec<Vec<Value>> = issues.iter().map(|issue| issue.path.clone()).collect();
    assert_eq!(
      paths,
      vec![
        vec![json!("formats"), json!(0), json!("quality")],
        vec![json!("timeout")],
        vec![],
        vec![json!("urls"), json!(1)],
        vec![json!("urls"), json!(2)],
        vec![json!("origin")],
        vec![json!("webhook")],
        vec![json!("webhook"), json!("url")],
        vec![json!("webhook"), json!("events"), json!(0)],
        vec![json!("appendToId")],
        vec![json!("maxConcurrency")],
      ]
    );
    assert_eq!(issues[0].code, "too_small");
    assert_eq!(issues[2].code, "unrecognized_keys");
    assert_eq!(
      issues[2].keys.as_deref(),
      Some(&["mystery".to_string()][..])
    );
    assert_eq!(issues[3].code, "invalid_format");
    assert_eq!(issues[3].message, "URL uses unsupported protocol");
    assert_eq!(issues[4].code, "invalid_type");
    assert_eq!(issues[7].code, "invalid_format");
    assert_eq!(issues[7].message, "Invalid URL");
    assert_eq!(issues[9].message, "Invalid UUID");
    assert_eq!(issues[10].code, "too_small");
    assert_eq!(issues, validate_batch_scrape_request_wire(&body));
  }

  #[test]
  fn url_wire_validation_matches_zod_format_errors_and_scheme_normalization() {
    // `protocolIncluded` only matches `scheme://`, so host:port/path is
    // normalized to http:// rather than treated as a custom protocol.
    assert!(validate_scrape_request_wire(&json!({"url": "127.0.0.1:8099/a"})).is_empty());
    assert!(validate_crawl_request_wire(&json!({"url": "example.test:8080/a"})).is_empty());
    assert!(
      validate_batch_scrape_request_wire(
        &json!({"urls": ["example.test:8080/a"], "ignoreInvalidURLs": false})
      )
      .is_empty()
    );

    let bad = validate_scrape_request_wire(&json!({"url": "not a url"}));
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].code, "invalid_format");
    assert_eq!(bad[0].path, vec![json!("url")]);
    assert_eq!(bad[0].message, "Invalid URL");

    let ftp = validate_scrape_request_wire(&json!({"url": "ftp://example.com/x"}));
    assert_eq!(ftp.len(), 1);
    assert_eq!(ftp[0].code, "invalid_format");
    assert_eq!(ftp[0].path, vec![json!("url")]);
    assert_eq!(ftp[0].message, "URL uses unsupported protocol");

    let webhook =
      validate_crawl_request_wire(&json!({"url": "https://example.com", "webhook": "nope"}));
    assert_eq!(webhook.len(), 1);
    assert_eq!(webhook[0].code, "invalid_format");
    assert_eq!(webhook[0].path, vec![json!("webhook"), json!("url")]);
    assert_eq!(webhook[0].message, "Invalid URL");
  }

  #[test]
  fn batch_url_validation_is_skipped_unless_ignore_invalid_urls_is_false() {
    for body in [
      json!({"urls": ["nope nope"]}),
      json!({"urls": ["nope nope"], "ignoreInvalidURLs": true}),
    ] {
      assert!(
        validate_batch_scrape_request_wire(&body).is_empty(),
        "{body}"
      );
    }

    // Non-string items still fail the no-URL-validation schema.
    let issues = validate_batch_scrape_request_wire(
      &json!({"urls": ["nope nope", 5], "ignoreInvalidURLs": true}),
    );
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "invalid_type");
    assert_eq!(issues[0].path, vec![json!("urls"), json!(1)]);

    // An explicit false selects the URL-validating schema.
    let issues = validate_batch_scrape_request_wire(
      &json!({"urls": ["nope nope"], "ignoreInvalidURLs": false}),
    );
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "invalid_format");
    assert_eq!(issues[0].path, vec![json!("urls"), json!(0)]);
    assert_eq!(issues[0].message, "Invalid URL");
  }

  #[test]
  fn map_wire_aggregates_nested_location_and_other_fields_in_order() {
    let body = json!({
      "url": "https://example.com",
      "limit": 0,
      "timeout": 0,
      "delay": 61,
      "location": { "country": "ZZ", "languages": ["en", 5] },
      "headers": { "X-Test": 5 },
      "sitemap": "nope",
      "includePaths": "nope",
      "mystery": true
    });
    let issues = validate_map_request_wire(&body);
    let paths: Vec<Vec<Value>> = issues.iter().map(|issue| issue.path.clone()).collect();
    assert_eq!(
      paths,
      vec![
        vec![json!("includePaths")],
        vec![json!("limit")],
        vec![json!("delay")],
        vec![json!("sitemap")],
        vec![json!("timeout")],
        vec![json!("location"), json!("country")],
        vec![json!("location"), json!("languages"), json!(1)],
        vec![json!("headers"), json!("X-Test")],
        vec![],
      ]
    );
    assert_eq!(issues[0].code, "invalid_type");
    assert_eq!(issues[1].code, "too_small");
    assert_eq!(issues[2].code, "too_big");
    assert_eq!(
      issues[2].message,
      "The delay parameter is measured in seconds and cannot exceed 60 seconds."
    );
    assert_eq!(issues[5].code, "custom");
    assert_eq!(
      issues[5].message,
      "Invalid country code. Use a valid ISO 3166-1 alpha-2 country code."
    );
    assert_eq!(issues[8].code, "unrecognized_keys");
    assert_eq!(issues, validate_map_request_wire(&body));
    // The full pinned table accepts non-obvious codes on map locations too.
    assert!(
      validate_map_request_wire(&json!({
        "url": "https://example.com",
        "location": { "country": "xk", "languages": ["sq"] }
      }))
      .is_empty()
    );
  }

  #[test]
  fn search_wire_aggregates_nested_fields_in_deterministic_order() {
    let body = json!({
      "query": 5,
      "limit": 101,
      "date": { "from": "2025-02-29", "to": "2024-01-01", "extra": 1 },
      "sources": [
        "web",
        { "type": "web", "bogus": 1 },
        { "type": "news", "tbs": "x" },
        "bogus"
      ],
      "categories": ["pdf", { "type": "other" }],
      "includeDomains": ["https://bad/path", 5],
      "timeout": 0,
      "scrapeOptions": {
        "formats": [
          { "type": "screenshot", "quality": 0 },
          "markdown",
          "markdown",
          "rawBase64"
        ],
        "timeout": 10,
        "mystery": true
      },
      "mystery": true
    });
    let issues = validate_search_request_wire(&body);
    let paths: Vec<Vec<Value>> = issues.iter().map(|issue| issue.path.clone()).collect();
    assert_eq!(
      paths,
      vec![
        vec![json!("query")],
        vec![json!("limit")],
        vec![json!("date")],
        vec![json!("date"), json!("from")],
        vec![json!("sources"), json!(1)],
        vec![json!("sources"), json!(2)],
        vec![json!("sources"), json!(3)],
        vec![json!("categories"), json!(1), json!("type")],
        vec![json!("categories")],
        vec![json!("includeDomains"), json!(0)],
        vec![json!("includeDomains"), json!(1)],
        vec![json!("timeout")],
        vec![
          json!("scrapeOptions"),
          json!("formats"),
          json!(0),
          json!("quality")
        ],
        vec![json!("scrapeOptions"), json!("formats")],
        vec![json!("scrapeOptions"), json!("timeout")],
        vec![json!("scrapeOptions")],
        vec![],
      ]
    );
    assert_eq!(issues[0].code, "invalid_type");
    assert_eq!(issues[1].code, "too_big");
    assert_eq!(issues[2].code, "unrecognized_keys");
    assert_eq!(issues[3].message, "Date must be a valid calendar date");
    assert_eq!(issues[6].code, "invalid_value");
    assert_eq!(issues[7].code, "invalid_value");
    assert_eq!(
      issues[9].message,
      "Domain must be a valid hostname without protocol or path"
    );
    assert_eq!(issues[12].code, "too_small");
    assert_eq!(issues[16].code, "unrecognized_keys");
    assert_eq!(issues, validate_search_request_wire(&body));
  }

  #[test]
  fn crawl_batch_map_and_search_wire_accept_valid_requests() {
    assert!(
      validate_crawl_request_wire(&json!({
        "url": "https://example.com",
        "limit": 10,
        "sitemap": "only",
        "includePaths": ["^/docs"],
        "scrapeOptions": {
          "formats": ["markdown"],
          "location": { "country": "US", "languages": ["en"] }
        }
      }))
      .is_empty()
    );
    assert!(
      validate_batch_scrape_request_wire(&json!({
        "urls": ["https://example.com", "example.org"],
        "appendToId": "0193a2b0-0000-7000-8000-000000000000",
        "maxConcurrency": 3,
        "ignoreInvalidURLs": false,
        "formats": ["markdown"],
        "location": { "country": "us-generic" }
      }))
      .is_empty()
    );
    assert!(
      validate_map_request_wire(&json!({
        "url": "https://example.com",
        "limit": 100000,
        "timeout": 0.5,
        "location": { "country": "US" },
        "headers": { "Accept-Language": "en" }
      }))
      .is_empty()
    );
    assert!(
      validate_search_request_wire(&json!({
        "query": "rust",
        "limit": 100,
        "sources": ["web", "papers", { "type": "web", "lang": "en" }],
        "categories": ["pdf"],
        "includeDomains": ["Firecrawl.dev"],
        "excludeDomains": ["example.com"],
        "scrapeOptions": { "formats": ["markdown"], "waitFor": 100, "timeout": 1000 }
      }))
      .is_empty()
    );
  }

  #[test]
  fn search_wire_refinements_report_cross_field_paths() {
    let overlap = validate_search_request_wire(&json!({
      "query": "x",
      "includeDomains": ["A.com"],
      "excludeDomains": ["a.com"]
    }));
    assert_eq!(overlap.len(), 1);
    assert_eq!(overlap[0].path, Vec::<Value>::new());
    assert_eq!(
      overlap[0].message,
      "includeDomains and excludeDomains cannot contain the same domain"
    );

    let both = validate_search_request_wire(&json!({
      "query": "x",
      "tbs": "qdr:w",
      "date": { "from": "2024-02-29" }
    }));
    assert_eq!(both.len(), 1);
    assert_eq!(both[0].path, Vec::<Value>::new());
    assert_eq!(both[0].message, "Cannot specify both date and tbs");

    let unsupported_format = validate_search_request_wire(&json!({
      "query": "x",
      "scrapeOptions": { "formats": ["rawBase64"] }
    }));
    assert_eq!(unsupported_format.len(), 1);
    assert_eq!(
      unsupported_format[0].path,
      vec![json!("scrapeOptions"), json!("formats"), json!(0)]
    );
    assert_eq!(
      unsupported_format[0].message,
      "Unsupported search scrape format: rawBase64"
    );
  }
}
