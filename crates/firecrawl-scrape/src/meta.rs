//! Engine and feature-flag metadata, the scrape context (`ScrapeMeta`) and
//! fallback-list selection, ported from
//! `apps/api/src/scraper/scrapeURL/engines/{index,metadata}.ts` and the
//! `Meta` type of `apps/api/src/scraper/scrapeURL/index.ts`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use firecrawl_types::net::GuardedClient;
use firecrawl_types::options::{Format, ScrapeOptions};

use crate::internal::InternalOptions;
use crate::mock::MockState;
use crate::transform::CleanedPage;

/// A capability a request can require of an engine, ported from
/// `EngineFeatureName` plus the `buildFeatureFlags` mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FeatureFlag {
  Actions,
  Screenshot,
  ScreenshotFullScreen,
  WaitFor,
  Atsv,
  Location,
  Mobile,
  SkipTlsVerification,
  UseFastMode,
  StealthProxy,
  Pdf,
  Document,
  Image,
  DisableAdblock,
}

impl FeatureFlag {
  /// Wire name, matching the original's string flags.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Actions => "actions",
      Self::Screenshot => "screenshot",
      Self::ScreenshotFullScreen => "screenshot@fullScreen",
      Self::WaitFor => "waitFor",
      Self::Atsv => "atsv",
      Self::Location => "location",
      Self::Mobile => "mobile",
      Self::SkipTlsVerification => "skipTlsVerification",
      Self::UseFastMode => "useFastMode",
      Self::StealthProxy => "stealthProxy",
      Self::Pdf => "pdf",
      Self::Document => "document",
      Self::Image => "image",
      Self::DisableAdblock => "disableAdblock",
    }
  }

  /// Selection priority, ported from `coreEngineFeatures`.
  pub const fn priority(self) -> u32 {
    match self {
      Self::Actions => 20,
      Self::WaitFor => 1,
      Self::Screenshot | Self::ScreenshotFullScreen => 10,
      Self::Pdf | Self::Document | Self::Image => 100,
      Self::Atsv | Self::UseFastMode => 90,
      Self::Location | Self::Mobile | Self::SkipTlsVerification | Self::DisableAdblock => 10,
      Self::StealthProxy => 20,
    }
  }

  /// Whether this flag marks the URL as a specific file type, from
  /// `FILE_FEATURE_FLAGS`.
  pub const fn is_file_flag(self) -> bool {
    matches!(self, Self::Pdf | Self::Document | Self::Image)
  }

  /// Every flag, for wire-name parsing.
  pub const ALL_FLAGS: [FeatureFlag; 14] = [
    FeatureFlag::Actions,
    FeatureFlag::Screenshot,
    FeatureFlag::ScreenshotFullScreen,
    FeatureFlag::WaitFor,
    FeatureFlag::Atsv,
    FeatureFlag::Location,
    FeatureFlag::Mobile,
    FeatureFlag::SkipTlsVerification,
    FeatureFlag::UseFastMode,
    FeatureFlag::StealthProxy,
    FeatureFlag::Pdf,
    FeatureFlag::Document,
    FeatureFlag::Image,
    FeatureFlag::DisableAdblock,
  ];
}

/// The built-in engines, ported from `CoreEngineName`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Engine {
  Wikipedia,
  Playwright,
  Fetch,
  Pdf,
  Document,
  Image,
}

impl Engine {
  /// Wire name, matching the original's string union.
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Wikipedia => "wikipedia",
      Self::Playwright => "playwright",
      Self::Fetch => "fetch",
      Self::Pdf => "pdf",
      Self::Document => "document",
      Self::Image => "image",
    }
  }

  /// Static registration metadata, ported from `coreEngineSpecsList`.
  pub const fn spec(self) -> EngineSpec {
    match self {
      Self::Wikipedia => EngineSpec {
        quality: 500,
        features: &[
          FeatureFlag::SkipTlsVerification,
          FeatureFlag::UseFastMode,
          FeatureFlag::DisableAdblock,
        ],
        file_only: false,
      },
      Self::Playwright => EngineSpec {
        quality: 20,
        features: &[FeatureFlag::WaitFor, FeatureFlag::SkipTlsVerification],
        file_only: false,
      },
      Self::Fetch => EngineSpec {
        quality: 5,
        features: &[FeatureFlag::SkipTlsVerification, FeatureFlag::UseFastMode],
        file_only: false,
      },
      // The file engines pass skipTlsVerification through to their direct
      // downloads, so they declare it supported to avoid a misleading
      // "partial result" warning.
      Self::Pdf => EngineSpec {
        quality: -20,
        features: &[
          FeatureFlag::Pdf,
          FeatureFlag::SkipTlsVerification,
          FeatureFlag::UseFastMode,
          FeatureFlag::StealthProxy,
          FeatureFlag::DisableAdblock,
        ],
        file_only: true,
      },
      Self::Document => EngineSpec {
        quality: -20,
        features: &[
          FeatureFlag::Document,
          FeatureFlag::SkipTlsVerification,
          FeatureFlag::UseFastMode,
          FeatureFlag::StealthProxy,
          FeatureFlag::DisableAdblock,
        ],
        file_only: true,
      },
      Self::Image => EngineSpec {
        quality: -20,
        features: &[
          FeatureFlag::Image,
          FeatureFlag::SkipTlsVerification,
          FeatureFlag::UseFastMode,
        ],
        file_only: true,
      },
    }
  }

  /// Whether the engine supports `flag` per its **static** spec. The
  /// fallback-list selection uses [`select_fallback_list`]'s deployment
  /// view instead, which additionally credits the built-in browser's
  /// actions/screenshots to the Playwright engine.
  pub fn supports(self, flag: FeatureFlag) -> bool {
    self.spec().features.contains(&flag)
  }

  /// Every engine, in registration (tie-break) order.
  pub const ALL: [Engine; 6] = [
    Engine::Wikipedia,
    Engine::Playwright,
    Engine::Fetch,
    Engine::Pdf,
    Engine::Document,
    Engine::Image,
  ];
}

/// Static per-engine metadata, ported from `CoreEngineSpec`.
#[derive(Debug, Clone, Copy)]
pub struct EngineSpec {
  /// Relative output quality; higher outranks on equal feature support.
  pub quality: i32,
  /// Supported feature flags.
  pub features: &'static [FeatureFlag],
  /// Only meaningful for URLs known to serve that file type.
  pub file_only: bool,
}

/// The Playwright engine's feature set when the built-in CDP engine serves
/// it: the upstream spec plus the actions and screenshots the built-in
/// implementation runs itself. The microservice client keeps the upstream
/// spec exactly.
const PLAYWRIGHT_BUILT_IN_FEATURES: &[FeatureFlag] = &[
  FeatureFlag::WaitFor,
  FeatureFlag::SkipTlsVerification,
  FeatureFlag::Actions,
  FeatureFlag::Screenshot,
  FeatureFlag::ScreenshotFullScreen,
];

/// The features an engine can serve in this deployment: the static spec,
/// plus the built-in browser extras for Playwright.
fn effective_features(engine: Engine, built_in_browser: bool) -> &'static [FeatureFlag] {
  if engine == Engine::Playwright && built_in_browser {
    PLAYWRIGHT_BUILT_IN_FEATURES
  } else {
    engine.spec().features
  }
}

/// `buildFeatureFlags`: derives the capability set a request needs from its
/// URL and options.
pub fn build_feature_flags(
  url: &str,
  options: &ScrapeOptions,
  internal: &InternalOptions,
  image_ocr_for_url: bool,
) -> BTreeSet<FeatureFlag> {
  let mut flags = BTreeSet::new();

  if let Some(actions) = options.actions.as_ref()
    && !actions.is_empty()
  {
    flags.insert(FeatureFlag::Actions);
  }

  if let Some(Format::Screenshot { full_page, .. }) = options.format_of_type("screenshot") {
    if *full_page {
      flags.insert(FeatureFlag::ScreenshotFullScreen);
    } else {
      flags.insert(FeatureFlag::Screenshot);
    }
  }

  if options.wait_for.millis() != 0
    || options.wait_for.selector().is_some()
    || options.viewport.is_some()
    || options.color_scheme.is_some()
  {
    flags.insert(FeatureFlag::WaitFor);
  }
  if internal.atsv {
    flags.insert(FeatureFlag::Atsv);
  }
  if options.location.is_some() {
    flags.insert(FeatureFlag::Location);
  }
  if options.mobile {
    flags.insert(FeatureFlag::Mobile);
  }
  if options.skip_tls_verification {
    flags.insert(FeatureFlag::SkipTlsVerification);
  }
  if options.fast_mode {
    flags.insert(FeatureFlag::UseFastMode);
  }

  let lower_path = url::Url::parse(url)
    .map(|parsed| parsed.path().to_ascii_lowercase())
    .unwrap_or_default();

  // Documents take precedence over PDF, then images, exactly like the
  // original's if/else chain.
  if crate::formats::document_extension_from_url_path(&lower_path).is_some() {
    flags.insert(FeatureFlag::Document);
  } else if lower_path.ends_with(".pdf") || lower_path.contains(".pdf/") {
    flags.insert(FeatureFlag::Pdf);
  } else if image_ocr_for_url
    && crate::formats::image_extension_from_url_path(&lower_path).is_some()
  {
    flags.insert(FeatureFlag::Image);
  }

  if !options.block_ads {
    flags.insert(FeatureFlag::DisableAdblock);
  }

  flags
}

/// One entry of the fallback list: an engine plus the requested features it
/// could not serve.
#[derive(Debug, Clone)]
pub struct FallbackEntry {
  pub engine: Engine,
  pub unsupported_features: BTreeSet<FeatureFlag>,
}

/// `selectFallbackList`: score every candidate engine's feature support, keep
/// those at or above half the total requested priority, narrow by stealth and
/// file capability, then sort by support score and quality. A forced engine
/// list replaces the enabled list, skips the support threshold, and keeps
/// the caller's order.
///
/// `built_in_browser` says whether the Playwright engine is served by the
/// built-in CDP engine (see [`crate::playwright`]): that implementation
/// additionally serves actions and screenshots, which the microservice
/// client cannot.
pub fn select_fallback_list(
  feature_flags: &BTreeSet<FeatureFlag>,
  forced_engines: &[Engine],
  enabled_engines: &[Engine],
  built_in_browser: bool,
) -> Vec<FallbackEntry> {
  let candidates: &[Engine] = if forced_engines.is_empty() {
    enabled_engines
  } else {
    forced_engines
  };
  let supports_flag = |engine: Engine, flag: FeatureFlag| {
    effective_features(engine, built_in_browser).contains(&flag)
  };

  // Stealth-proxy scoring only counts when a non-file candidate engine
  // actually fetches through a stealth proxy; otherwise the flag would narrow
  // an HTML scrape down to the file parsers. Ported from `scoresStealthProxy`.
  let scores_stealth_proxy = candidates
    .iter()
    .any(|engine| supports_flag(*engine, FeatureFlag::StealthProxy) && !engine.spec().file_only);
  let is_scored_flag =
    |flag: FeatureFlag| scores_stealth_proxy || flag != FeatureFlag::StealthProxy;

  let priority_sum: u32 = feature_flags
    .iter()
    .copied()
    .filter(|flag| is_scored_flag(*flag))
    .map(FeatureFlag::priority)
    .sum();
  // `Math.floor(prioritySum / 2)`: a lone `waitFor` (priority 1) does not
  // rule out engines that ignore it; they run with a warning.
  let threshold = priority_sum / 2;
  // A forced engine runs regardless of feature support: the caller asked for
  // exactly these engines, so the threshold cannot veto them.
  let forced = !forced_engines.is_empty();

  let mut selected: Vec<(Engine, u32, BTreeSet<FeatureFlag>)> = Vec::new();
  for engine in candidates.iter().copied() {
    let support_score: u32 = feature_flags
      .iter()
      .copied()
      .filter(|flag| supports_flag(engine, *flag))
      .filter(|flag| is_scored_flag(*flag))
      .map(FeatureFlag::priority)
      .sum();

    let unsupported: BTreeSet<FeatureFlag> = feature_flags
      .iter()
      .copied()
      .filter(|flag| !supports_flag(engine, *flag))
      .collect();

    if forced || support_score >= threshold {
      selected.push((engine, support_score, unsupported));
    }
  }

  // Stealth-capable engines win outright when stealth was requested and
  // something can serve it.
  if scores_stealth_proxy {
    let stealth_capable: Vec<_> = selected
      .iter()
      .filter(|(_, _, unsupported)| !unsupported.contains(&FeatureFlag::StealthProxy))
      .cloned()
      .collect();
    if !stealth_capable.is_empty() {
      selected = stealth_capable;
    }
  }

  // A file flag means the URL is known to serve that file type; engines that
  // cannot parse it only rediscover the type, so they must not outrank the
  // parser.
  let file_flags: Vec<FeatureFlag> = feature_flags
    .iter()
    .copied()
    .filter(|flag| flag.is_file_flag())
    .collect();
  if !file_flags.is_empty() {
    let file_capable: Vec<_> = selected
      .iter()
      .filter(|(engine, _, unsupported)| {
        file_flags
          .iter()
          .any(|flag| supports_flag(*engine, *flag) && !unsupported.contains(flag))
      })
      .cloned()
      .collect();
    if !file_capable.is_empty() {
      selected = file_capable;
    }
  }

  // Positive-quality engines beat file parsers when both qualify.
  if selected
    .iter()
    .any(|(engine, _, _)| engine.spec().quality > 0)
  {
    selected.retain(|(engine, _, _)| engine.spec().quality > 0);
  }

  // Forced engines keep the caller's order; otherwise rank by support score
  // and quality.
  if forced_engines.is_empty() {
    selected.sort_by(|a, b| {
      b.1
        .cmp(&a.1)
        .then(b.0.spec().quality.cmp(&a.0.spec().quality))
    });
  }

  selected
    .into_iter()
    .map(|(engine, _, unsupported)| FallbackEntry {
      engine,
      unsupported_features: unsupported,
    })
    .collect()
}

/// `getEngineMaxReasonableTime` for the built-in engines.
pub fn engine_max_reasonable_time(engine: Engine) -> u64 {
  match engine {
    Engine::Fetch => 15_000,
    Engine::Playwright => 45_000,
    Engine::Pdf => 120_000,
    Engine::Document => 30_000,
    Engine::Image => 30_000,
    Engine::Wikipedia => 10_000,
  }
}

/// The scrape job's shared context, ported from the `Meta` type in
/// `apps/api/src/scraper/scrapeURL/index.ts`. Self-host fields only: the
/// original also carries cloud-only browser-handoff prefetch state and hooks.
#[derive(Debug, Clone)]
pub struct ScrapeMeta {
  pub(crate) started: tokio::time::Instant,
  /// Job id, used for logging and temp-file naming.
  pub id: String,
  /// The normalized URL being scraped.
  pub url: String,
  /// `rewrittenUrl`: the URL after convenience rewrites, see [`rewrite_url`].
  pub rewritten_url: Option<String>,
  /// The request's scrape options.
  pub options: ScrapeOptions,
  /// Per-job internal options.
  pub internal: InternalOptions,
  /// `featureFlags`: what this request requires of an engine.
  pub feature_flags: BTreeSet<FeatureFlag>,
  /// `needsMarkdown`: set when markdown is required regardless of formats.
  pub needs_markdown: bool,
  /// The Playwright microservice `/scrape` endpoint for this job, taken
  /// from the deployment config via [`ScrapeMeta::with_config`].
  pub playwright_url: Option<String>,
  /// Whether the Playwright engine is served by the built-in CDP browser
  /// (no microservice URL and a local Chrome discoverable), set by
  /// [`ScrapeMeta::with_config`]. Metas built without deployment config
  /// never use the built-in engine.
  pub local_browser: bool,
  /// `mock`: the playback state loaded when `useMock` is set — the port of
  /// scrapeURL's `options.useMock !== undefined ? await loadMock(...) :
  /// null`. `None` (no mock requested, or the fixture failed to load)
  /// leaves engines running live, exactly like the original's `null`. The
  /// tracker is shared through the `Arc` so engine retries advance it.
  pub mock: Option<Arc<Mutex<MockState>>>,
  /// `OCR_LANGUAGES`: the Tesseract languages scanned PDFs are read in.
  pub ocr_languages: String,
  pub image_ocr_for_url: bool,
  pub pdf_source_text: bool,
  /// The shared HTTP client, built once per scrape.
  client: GuardedClient,
  cleaned_page: Arc<Mutex<CleanedPage>>,
}

impl ScrapeMeta {
  /// `buildMeta`: assembles the context from a request, deriving the
  /// feature flags, loading the mock recording when `useMock` is set and
  /// building the shared HTTP client.
  pub fn new(id: String, url: String, options: ScrapeOptions, internal: InternalOptions) -> Self {
    Self::new_inner(
      id,
      url,
      options,
      internal,
      &firecrawl_types::Config::from_env(),
    )
  }

  pub(crate) fn new_with_config(
    id: String,
    url: String,
    options: ScrapeOptions,
    internal: InternalOptions,
    config: &firecrawl_types::Config,
  ) -> Self {
    Self::new_inner(id, url, options, internal, config).apply_capabilities(config)
  }

  fn new_inner(
    id: String,
    url: String,
    options: ScrapeOptions,
    internal: InternalOptions,
    config: &firecrawl_types::Config,
  ) -> Self {
    let mut options = options;
    if let Some(Format::Markdown(md)) = options.format_of_type("markdown")
      && let Some(accept) = md.accept()
    {
      let headers = options.headers.get_or_insert_with(Default::default);
      if !headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("accept"))
      {
        headers.insert("Accept".into(), accept.into());
      }
    }
    let feature_flags = build_feature_flags(&url, &options, &internal, false);
    let rewritten_url = rewrite_url(&url);
    let client = build_http_client(config, options.skip_tls_verification);
    let mock = options
      .use_mock
      .as_deref()
      .and_then(|name| crate::mock::load_mock(name, Path::new(crate::mock::MOCKS_DIR)))
      .map(|state| Arc::new(Mutex::new(state)));
    Self {
      started: tokio::time::Instant::now(),
      id,
      url,
      rewritten_url,
      options,
      internal,
      feature_flags,
      needs_markdown: false,
      playwright_url: None,
      local_browser: false,
      mock,
      ocr_languages: "eng".to_string(),
      image_ocr_for_url: false,
      pdf_source_text: config.pdf_source_text,
      client,
      cleaned_page: Arc::default(),
    }
  }

  /// Attach deployment-level configuration. The Playwright microservice URL
  /// rides on the meta so engine code does not depend on the config type;
  /// [`crate::scrape`] applies this automatically. The built-in browser
  /// takes over only when no microservice is configured and a local
  /// Chrome/Chromium was found.
  pub fn with_config(mut self, config: &firecrawl_types::Config) -> Self {
    self.client = build_http_client(config, self.options.skip_tls_verification);
    self.apply_capabilities(config)
  }

  fn apply_capabilities(mut self, config: &firecrawl_types::Config) -> Self {
    self.playwright_url = config.playwright_microservice_url.clone();
    self.local_browser = self.playwright_url.is_none()
      && crate::local_browser_enabled()
      && crate::browser::chrome_discoverable();
    self.ocr_languages = config.ocr_languages.clone();
    self.pdf_source_text = config.pdf_source_text;
    self.image_ocr_for_url = config.image_ocr_enabled
      && self.options.parsers.as_ref().is_none_or(|parsers| {
        parsers
          .iter()
          .any(|parser| matches!(parser, firecrawl_types::options::Parser::Image))
      });
    if self.image_ocr_for_url {
      self.feature_flags = build_feature_flags(&self.url, &self.options, &self.internal, true);
    }
    if self.internal.force_engine.is_empty() && self.internal.uploaded_file.is_none() {
      self.internal.force_engine =
        forced_engines_for(config.forced_engine_domains.as_deref(), &self.url);
    }
    self
  }

  /// `meta.rewrittenUrl ?? meta.url`.
  pub fn rewritten_url_or_url(&self) -> &str {
    self.rewritten_url.as_deref().unwrap_or(&self.url)
  }

  /// Runs `work` on the page this scrape cleaned last.
  pub(crate) fn cleaned_page<T>(&self, work: impl FnOnce(&mut CleanedPage) -> T) -> T {
    match self.cleaned_page.lock() {
      Ok(mut page) => work(&mut page),
      // A panic left it half-written; start over without it.
      Err(_) => work(&mut CleanedPage::default()),
    }
  }

  /// The HTTP client shared by the fetch and file-download engines.
  pub fn http_client(&self) -> &GuardedClient {
    &self.client
  }
}

/// `rewriteUrl` from `apps/api/src/scraper/scrapeURL/lib/rewriteUrl.ts`:
/// Google Docs, Slides, Sheets and Drive links become the exports that can be
/// scraped without a login. Published documents (`/d/e/`) are public already.
pub fn rewrite_url(url: &str) -> Option<String> {
  let rest = url
    .strip_prefix("https://")
    .or_else(|| url.strip_prefix("http://"))?;
  let id_after = |prefix: &str| -> Option<String> {
    let tail = rest.strip_prefix(prefix)?;
    let id: String = tail
      .chars()
      .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
      .collect();
    (!id.is_empty() && !tail.starts_with("e/")).then_some(id)
  };

  if let Some(id) = id_after("docs.google.com/document/d/") {
    return Some(format!(
      "https://docs.google.com/document/d/{id}/export?format=html"
    ));
  }
  if let Some(id) = id_after("docs.google.com/presentation/d/") {
    return Some(format!(
      "https://docs.google.com/presentation/d/{id}/export?format=html"
    ));
  }
  if let Some(id) = id_after("drive.google.com/file/d/") {
    return Some(format!(
      "https://drive.google.com/uc?export=download&id={id}"
    ));
  }
  let id = id_after("docs.google.com/spreadsheets/d/")?;
  // The selected tab can be in the query or the fragment.
  let gid = rest
    .split(['?', '&', '#'])
    .skip(1)
    .find_map(|part| part.strip_prefix("gid="))
    .map(|gid| {
      gid
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
    })
    .filter(|gid| !gid.is_empty())
    .map(|gid| format!("&gid={gid}"))
    .unwrap_or_default();
  Some(format!(
    "https://docs.google.com/spreadsheets/d/{id}/gviz/tq?tqx=out:html{gid}"
  ))
}

/// `getEngineForUrl` from `scraper/WebScraper/utils/engine-forcing.ts`: the
/// engines `FORCED_ENGINE_DOMAINS` (a JSON object of domain to engine or list
/// of engines) pins for a URL's registrable domain.
fn forced_engines_for(mappings: Option<&str>, url: &str) -> Vec<Engine> {
  let Some(mappings) = mappings else {
    return Vec::new();
  };
  let Ok(serde_json::Value::Object(mappings)) = serde_json::from_str(mappings) else {
    tracing::warn!("FORCED_ENGINE_DOMAINS must be a JSON object mapping domains to engines");
    return Vec::new();
  };
  let host = url::Url::parse(url)
    .ok()
    .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
    .unwrap_or_default();
  let Some(domain) = psl::domain_str(&host) else {
    return Vec::new();
  };
  let forced = mappings.iter().find(|(pattern, _)| {
    let pattern = pattern.to_ascii_lowercase();
    let base = pattern.strip_prefix("*.").unwrap_or(&pattern);
    domain == base || domain.ends_with(&format!(".{base}"))
  });
  let names = match forced {
    Some((_, serde_json::Value::Array(names))) => names.as_slice(),
    Some((_, name)) => std::slice::from_ref(name),
    None => &[],
  };
  names
    .iter()
    .filter_map(serde_json::Value::as_str)
    .filter_map(|name| {
      let engine = Engine::ALL
        .into_iter()
        .find(|engine| engine.as_str() == name);
      if engine.is_none() {
        tracing::warn!(name, "Ignoring an unknown engine in FORCED_ENGINE_DOMAINS");
      }
      engine
    })
    .collect()
}

/// The User-Agent of plain fetches; sites commonly reject requests without one.
const USER_AGENT: &str = "FireCrawlAgent";

/// Builds the shared HTTP client: TLS verification is skipped when the
/// request asks for it, and up to 20 redirects are followed with a cookie jar
/// like `getSecureDispatcher`. The connect timeout matches undici's default
/// (10s): without it a stalled connection hangs the scrape until the
/// waterfall's 300s deadline.
fn build_http_client(
  config: &firecrawl_types::Config,
  skip_tls_verification: bool,
) -> GuardedClient {
  GuardedClient::new(config, 20, skip_tls_verification, |builder| {
    builder
      .cookie_store(true)
      .user_agent(USER_AGENT)
      .connect_timeout(std::time::Duration::from_secs(10))
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn flags(flags: &[FeatureFlag]) -> BTreeSet<FeatureFlag> {
    flags.iter().copied().collect()
  }

  #[test]
  fn plain_html_scrape_ranks_playwright_then_fetch() {
    let list = select_fallback_list(
      &flags(&[FeatureFlag::WaitFor]),
      &[],
      &[Engine::Playwright, Engine::Fetch],
      false,
    );
    let engines: Vec<Engine> = list.iter().map(|entry| entry.engine).collect();
    assert_eq!(engines, vec![Engine::Playwright, Engine::Fetch]);
    assert!(list[1].unsupported_features.contains(&FeatureFlag::WaitFor));
  }

  #[test]
  fn wait_for_still_scrapes_without_a_browser() {
    let list = select_fallback_list(
      &flags(&[FeatureFlag::WaitFor]),
      &[],
      &[Engine::Fetch],
      false,
    );
    assert_eq!(list.len(), 1);
  }

  #[test]
  fn google_links_rewrite_to_their_exports() {
    let cases = [
      (
        "https://docs.google.com/document/d/1iqj3PY--4lS/edit?usp=sharing",
        Some("https://docs.google.com/document/d/1iqj3PY--4lS/export?format=html"),
      ),
      (
        "http://docs.google.com/presentation/d/1Bxi_MVs0/edit",
        Some("https://docs.google.com/presentation/d/1Bxi_MVs0/export?format=html"),
      ),
      (
        "https://docs.google.com/spreadsheets/d/abc-1/edit#gid=42",
        Some("https://docs.google.com/spreadsheets/d/abc-1/gviz/tq?tqx=out:html&gid=42"),
      ),
      (
        "https://docs.google.com/spreadsheets/d/abc-1/edit",
        Some("https://docs.google.com/spreadsheets/d/abc-1/gviz/tq?tqx=out:html"),
      ),
      (
        "https://drive.google.com/file/d/xyz/view",
        Some("https://drive.google.com/uc?export=download&id=xyz"),
      ),
      ("https://docs.google.com/document/d/e/2PACX-1/pub", None),
      ("https://example.com/document/d/abc", None),
    ];
    for (url, expected) in cases {
      assert_eq!(rewrite_url(url).as_deref(), expected, "{url}");
    }
  }

  #[test]
  fn forced_engine_domains_match_like_the_original() {
    let mappings =
      r#"{"example.com": "playwright", "*.files.org": ["pdf", "fetch"], "bad.net": "nope"}"#;
    let forced = |url: &str| forced_engines_for(Some(mappings), url);
    assert_eq!(
      forced("https://docs.example.com/a"),
      vec![Engine::Playwright]
    );
    assert_eq!(
      forced("https://files.org/a"),
      vec![Engine::Pdf, Engine::Fetch]
    );
    assert!(forced("https://bad.net").is_empty());
    assert!(forced("https://other.com").is_empty());
    assert!(forced_engines_for(Some("not json"), "https://example.com").is_empty());
    assert!(forced_engines_for(None, "https://example.com").is_empty());
  }

  #[test]
  fn pdf_url_selects_pdf_engine() {
    let list = select_fallback_list(
      &flags(&[FeatureFlag::Pdf]),
      &[],
      &[Engine::Fetch, Engine::Pdf],
      false,
    );
    assert!(!list.is_empty());
    assert_eq!(list[0].engine, Engine::Pdf);
  }

  #[test]
  fn forced_engine_wins_regardless_of_flags() {
    let list = select_fallback_list(
      &flags(&[FeatureFlag::Pdf]),
      &[Engine::Fetch],
      &[Engine::Pdf],
      false,
    );
    assert_eq!(list[0].engine, Engine::Fetch);
  }

  #[test]
  fn no_wait_prefers_fetch_when_no_playwright() {
    let list = select_fallback_list(&flags(&[]), &[], &[Engine::Fetch], false);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].engine, Engine::Fetch);
  }

  #[test]
  fn built_in_browser_serves_actions_and_screenshots() {
    // With the microservice client, an actions request has no capable engine.
    let microservice = select_fallback_list(
      &flags(&[FeatureFlag::Actions]),
      &[],
      &[Engine::Playwright, Engine::Fetch],
      false,
    );
    assert!(microservice.is_empty());

    // With the built-in engine, Playwright serves the actions flag.
    let built_in = select_fallback_list(
      &flags(&[FeatureFlag::Actions]),
      &[],
      &[Engine::Playwright, Engine::Fetch],
      true,
    );
    assert_eq!(built_in.len(), 1);
    assert_eq!(built_in[0].engine, Engine::Playwright);
    assert!(
      !built_in[0]
        .unsupported_features
        .contains(&FeatureFlag::Actions)
    );

    // Screenshot formats route to the built-in engine too.
    let screenshot = select_fallback_list(
      &flags(&[FeatureFlag::ScreenshotFullScreen]),
      &[],
      &[Engine::Playwright, Engine::Fetch],
      true,
    );
    assert_eq!(screenshot.len(), 1);
    assert_eq!(screenshot[0].engine, Engine::Playwright);
  }

  #[test]
  fn feature_flags_built_from_options() {
    let options = ScrapeOptions {
      wait_for: firecrawl_types::options::WaitFor::Milliseconds(5_000),
      mobile: true,
      block_ads: false,
      ..ScrapeOptions::default()
    };
    let internal = InternalOptions::default();
    let flags = build_feature_flags("https://example.com", &options, &internal, false);
    assert!(flags.contains(&FeatureFlag::WaitFor));
    assert!(flags.contains(&FeatureFlag::Mobile));
    assert!(flags.contains(&FeatureFlag::DisableAdblock));
    assert!(!flags.contains(&FeatureFlag::Pdf));
  }

  #[test]
  fn pdf_path_sets_pdf_flag() {
    let options = ScrapeOptions::default();
    let internal = InternalOptions::default();
    let flags = build_feature_flags("https://example.com/doc.pdf", &options, &internal, false);
    assert!(flags.contains(&FeatureFlag::Pdf));
  }

  #[test]
  fn scrape_meta_derives_flags_and_defaults() {
    let options = ScrapeOptions {
      wait_for: firecrawl_types::options::WaitFor::Milliseconds(1_000),
      ..ScrapeOptions::default()
    };
    let meta = ScrapeMeta::new(
      "test-id".to_string(),
      "https://example.com/doc.pdf".to_string(),
      options,
      InternalOptions::default(),
    );
    assert_eq!(meta.url, "https://example.com/doc.pdf");
    assert_eq!(meta.rewritten_url_or_url(), "https://example.com/doc.pdf");
    assert!(meta.rewritten_url.is_none());
    assert!(meta.feature_flags.contains(&FeatureFlag::Pdf));
    assert!(meta.feature_flags.contains(&FeatureFlag::WaitFor));
    assert!(!meta.needs_markdown);
    assert!(meta.playwright_url.is_none());
    assert!(!meta.local_browser);
    let cloned = meta.clone();
    assert_eq!(cloned.rewritten_url_or_url(), meta.rewritten_url_or_url());
  }

  #[test]
  fn with_config_stores_the_playwright_url() {
    let config = firecrawl_types::Config {
      playwright_microservice_url: Some("http://localhost:3003/scrape".to_string()),
      ..firecrawl_types::Config::from_env()
    };
    let meta = ScrapeMeta::new(
      "test-id".to_string(),
      "https://example.com".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    )
    .with_config(&config);
    assert_eq!(
      meta.playwright_url.as_deref(),
      Some("http://localhost:3003/scrape")
    );
    // A configured microservice always wins over the built-in engine.
    assert!(!meta.local_browser);
  }

  #[test]
  fn mock_loads_only_when_use_mock_is_set() {
    // Without useMock the meta plays no mock, like `mock: null`.
    let plain = ScrapeMeta::new(
      "test-id".to_string(),
      "https://example.com".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    );
    assert!(plain.mock.is_none());

    // A useMock whose fixture fails to load also stays `null` — the
    // original's loadMock returns null on any error and the scrape runs
    // live.
    let missing = ScrapeMeta::new(
      "test-id".to_string(),
      "https://example.com".to_string(),
      ScrapeOptions {
        use_mock: Some("no-such-mock-fixture".to_string()),
        ..ScrapeOptions::default()
      },
      InternalOptions::default(),
    );
    assert!(missing.mock.is_none());
  }
}
