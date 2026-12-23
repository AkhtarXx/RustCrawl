//! Engine and feature-flag metadata, the scrape context (`ScrapeMeta`) and
//! fallback-list selection, ported from
//! `apps/api/src/scraper/scrapeURL/engines/{index,metadata}.ts` and the
//! `Meta` type of `apps/api/src/scraper/scrapeURL/index.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use firecrawl_types::net::GuardedClient;
use firecrawl_types::options::{Format, ScrapeOptions};
use firecrawl_types::{Config, ScrapeFailure};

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
  WaitForSelector,
  Viewport,
  ColorScheme,
  DismissOverlays,
  IncludeFrames,
  Network,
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
      Self::WaitForSelector => "waitForSelector",
      Self::Viewport => "viewport",
      Self::ColorScheme => "colorScheme",
      Self::DismissOverlays => "dismissOverlays",
      Self::IncludeFrames => "includeFrames",
      Self::Network => "network",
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
      Self::Screenshot
      | Self::ScreenshotFullScreen
      | Self::WaitForSelector
      | Self::Viewport
      | Self::ColorScheme
      | Self::DismissOverlays
      | Self::IncludeFrames
      | Self::Location
      | Self::Mobile
      | Self::SkipTlsVerification
      | Self::DisableAdblock => 10,
      Self::Pdf | Self::Document | Self::Image => 100,
      Self::Atsv | Self::UseFastMode => 90,
      Self::StealthProxy => 20,
      Self::Network => 25,
    }
  }

  /// Whether this flag marks the URL as a specific file type, from
  /// `FILE_FEATURE_FLAGS`.
  pub const fn is_file_flag(self) -> bool {
    matches!(self, Self::Pdf | Self::Document | Self::Image)
  }

  /// Flags whose scoring only applies when at least one non-cache,
  /// non-file candidate engine declares support, ported from
  /// `conditionallyScoredFlags`.
  pub const fn is_conditionally_scored(self) -> bool {
    matches!(
      self,
      Self::StealthProxy
        | Self::Viewport
        | Self::ColorScheme
        | Self::WaitForSelector
        | Self::DismissOverlays
        | Self::IncludeFrames
    )
  }

  /// Looks up a feature flag by its wire name.
  pub fn from_name(name: &str) -> Option<Self> {
    Self::ALL_FLAGS
      .into_iter()
      .find(|flag| flag.as_str() == name)
  }

  /// Every flag, for wire-name parsing.
  pub const ALL_FLAGS: [FeatureFlag; 20] = [
    FeatureFlag::Actions,
    FeatureFlag::Screenshot,
    FeatureFlag::ScreenshotFullScreen,
    FeatureFlag::WaitFor,
    FeatureFlag::WaitForSelector,
    FeatureFlag::Viewport,
    FeatureFlag::ColorScheme,
    FeatureFlag::DismissOverlays,
    FeatureFlag::IncludeFrames,
    FeatureFlag::Network,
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
        explicit_only: false,
        cache: false,
        supports_profile: false,
        prefetches_files: false,
        allow_empty_content: false,
        method: "scrapeURLWithWikipedia",
      },
      Self::Playwright => EngineSpec {
        quality: 20,
        features: &[
          FeatureFlag::WaitFor,
          FeatureFlag::WaitForSelector,
          FeatureFlag::SkipTlsVerification,
        ],
        file_only: false,
        explicit_only: false,
        cache: false,
        supports_profile: false,
        prefetches_files: false,
        allow_empty_content: false,
        method: "scrapeURLWithPlaywright",
      },
      Self::Fetch => EngineSpec {
        quality: 5,
        features: &[FeatureFlag::SkipTlsVerification, FeatureFlag::UseFastMode],
        file_only: false,
        explicit_only: false,
        cache: false,
        supports_profile: false,
        prefetches_files: false,
        allow_empty_content: false,
        method: "scrapeURLWithFetch",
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
        explicit_only: false,
        cache: false,
        supports_profile: false,
        prefetches_files: true,
        allow_empty_content: false,
        method: "scrapePDF",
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
        explicit_only: false,
        cache: false,
        supports_profile: false,
        prefetches_files: true,
        allow_empty_content: false,
        method: "scrapeDocument",
      },
      Self::Image => EngineSpec {
        quality: -20,
        features: &[
          FeatureFlag::Image,
          FeatureFlag::SkipTlsVerification,
          FeatureFlag::UseFastMode,
        ],
        file_only: true,
        explicit_only: false,
        cache: false,
        supports_profile: false,
        prefetches_files: true,
        allow_empty_content: false,
        method: "scrapeImage",
      },
    }
  }

  /// Builds the descriptor used by selection and metadata reporting. The
  /// built-in Playwright browser (and the extended Rust sidecar) additionally
  /// serves actions, screenshots, rendering controls and network capture.
  pub fn descriptor(self, built_in_browser: bool) -> EngineDescriptor {
    let spec = self.spec();
    let features: BTreeSet<FeatureFlag> = if self == Engine::Playwright && built_in_browser {
      PLAYWRIGHT_BUILT_IN_FEATURES.iter().copied().collect()
    } else {
      spec.features.iter().copied().collect()
    };
    EngineDescriptor {
      name: self.as_str().to_string(),
      quality: spec.quality,
      features,
      file_only: spec.file_only,
      explicit_only: spec.explicit_only,
      cache: spec.cache,
      supports_profile: spec.supports_profile,
      prefetches_files: spec.prefetches_files,
      allow_empty_content: spec.allow_empty_content,
      method: spec.method.to_string(),
    }
  }

  /// Looks up a built-in engine by wire name.
  pub fn from_name(name: &str) -> Option<Self> {
    Self::ALL.into_iter().find(|engine| engine.as_str() == name)
  }

  /// Whether the engine supports `flag` per its **static** spec. The
  /// fallback-list selection uses [`select_fallback_list`]'s deployment
  /// view instead, which additionally credits the built-in browser's
  /// actions, screenshots, rendering controls and network capture to the
  /// Playwright engine.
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
  /// Kept out of the default waterfall; only explicit forcing selects it.
  pub explicit_only: bool,
  /// Serves cached snapshots and participates in cache eligibility policy.
  pub cache: bool,
  /// Can use an authenticated request profile.
  pub supports_profile: bool,
  /// Consumes a file prefetched by a browser handoff.
  pub prefetches_files: bool,
  /// An empty successful result is accepted as-is.
  pub allow_empty_content: bool,
  /// Scrape handler name, preserved on child loggers.
  pub method: &'static str,
}

/// A runtime engine descriptor used for selection and metadata reporting.
/// Built-in and contributed engines both produce one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineDescriptor {
  pub name: String,
  pub quality: i32,
  pub features: BTreeSet<FeatureFlag>,
  pub file_only: bool,
  pub explicit_only: bool,
  pub cache: bool,
  pub supports_profile: bool,
  pub prefetches_files: bool,
  pub allow_empty_content: bool,
  pub method: String,
}

impl EngineDescriptor {
  pub fn supports(&self, flag: FeatureFlag) -> bool {
    self.features.contains(&flag)
  }
}

/// Engine capability, enablement and cache metadata exposed for service
/// inspection, ported from `engines/metadata.ts` plus runtime enablement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineMetadata {
  pub name: String,
  pub quality: i32,
  pub features: BTreeSet<FeatureFlag>,
  pub method: String,
  pub explicit_only: bool,
  pub cache: bool,
  pub file_only: bool,
  pub supports_profile: bool,
  pub prefetches_files: bool,
  pub allow_empty_content: bool,
  pub enabled: bool,
  pub contributed: bool,
}

/// The Playwright engine's feature set when the built-in CDP engine or the
/// extended Rust browser sidecar serves it: the upstream spec plus the
/// actions, screenshots, rendering controls and network capture the extended
/// implementation runs itself. The base microservice client keeps the
/// upstream spec exactly.
const PLAYWRIGHT_BUILT_IN_FEATURES: &[FeatureFlag] = &[
  FeatureFlag::WaitFor,
  FeatureFlag::WaitForSelector,
  FeatureFlag::Viewport,
  FeatureFlag::ColorScheme,
  FeatureFlag::DismissOverlays,
  FeatureFlag::IncludeFrames,
  FeatureFlag::SkipTlsVerification,
  FeatureFlag::Network,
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
  if internal.lockdown {
    return flags;
  }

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

  if options.wait_for.selector().is_some() {
    flags.insert(FeatureFlag::WaitFor);
    flags.insert(FeatureFlag::WaitForSelector);
  } else if options.wait_for.millis() != 0 {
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
  if options.viewport.is_some() {
    flags.insert(FeatureFlag::Viewport);
  }
  if options.color_scheme.is_some() {
    flags.insert(FeatureFlag::ColorScheme);
  }
  if options.dismiss_cookies == Some(true) || options.dismiss_popups == Some(true) {
    flags.insert(FeatureFlag::DismissOverlays);
  }
  if options.include_frames.is_some() {
    flags.insert(FeatureFlag::IncludeFrames);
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

  if options.has_format("network") {
    flags.insert(FeatureFlag::Network);
  }
  if !options.block_ads {
    flags.insert(FeatureFlag::DisableAdblock);
  }

  flags
}

/// One entry of the built-in fallback list: an engine plus the requested
/// features it could not serve.
#[derive(Debug, Clone)]
pub struct FallbackEntry {
  pub engine: Engine,
  pub unsupported_features: BTreeSet<FeatureFlag>,
}

/// One entry of the resolved (built-in + contributed) fallback list.
#[derive(Debug, Clone)]
pub struct ResolvedFallbackEntry {
  pub engine: String,
  pub builtin: Option<Engine>,
  pub descriptor: EngineDescriptor,
  pub unsupported_features: BTreeSet<FeatureFlag>,
}

fn select_descriptors(
  feature_flags: &BTreeSet<FeatureFlag>,
  candidates: &[EngineDescriptor],
  forced: bool,
  bypass_threshold_for_forced: bool,
  feature_priorities: &BTreeMap<String, u32>,
) -> Vec<(EngineDescriptor, BTreeSet<FeatureFlag>)> {
  let priority_of = |flag: FeatureFlag| {
    feature_priorities
      .get(flag.as_str())
      .copied()
      .unwrap_or_else(|| flag.priority())
  };
  let has_capable_page_engine = |flag: FeatureFlag| {
    candidates
      .iter()
      .any(|engine| engine.supports(flag) && !engine.cache && !engine.file_only)
  };
  let scored_conditional: BTreeSet<FeatureFlag> = feature_flags
    .iter()
    .copied()
    .filter(|flag| flag.is_conditionally_scored() && has_capable_page_engine(*flag))
    .collect();
  let is_scored_flag =
    |flag: FeatureFlag| !flag.is_conditionally_scored() || scored_conditional.contains(&flag);
  let scores_stealth_proxy = feature_flags.contains(&FeatureFlag::StealthProxy)
    && has_capable_page_engine(FeatureFlag::StealthProxy);

  let priority_sum: u32 = feature_flags
    .iter()
    .copied()
    .filter(|flag| is_scored_flag(*flag))
    .map(priority_of)
    .fold(0_u32, u32::saturating_add);
  let threshold = priority_sum / 2;

  let mut selected: Vec<(EngineDescriptor, u32, BTreeSet<FeatureFlag>)> = Vec::new();
  for engine in candidates {
    let support_score: u32 = feature_flags
      .iter()
      .copied()
      .filter(|flag| engine.supports(*flag))
      .filter(|flag| is_scored_flag(*flag))
      .map(priority_of)
      .fold(0_u32, u32::saturating_add);
    let unsupported: BTreeSet<FeatureFlag> = feature_flags
      .iter()
      .copied()
      .filter(|flag| !engine.supports(*flag))
      .collect();
    let network_qualified =
      feature_flags.contains(&FeatureFlag::Network) && engine.supports(FeatureFlag::Network);
    if (forced && bypass_threshold_for_forced) || support_score >= threshold || network_qualified {
      selected.push((engine.clone(), support_score, unsupported));
    }
  }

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
          .any(|flag| engine.supports(*flag) && !unsupported.contains(flag))
      })
      .cloned()
      .collect();
    if !file_capable.is_empty() {
      selected = file_capable;
    }
  }

  if selected
    .iter()
    .any(|(engine, _, _)| engine.quality > 0 && !engine.cache)
  {
    selected.retain(|(engine, _, _)| engine.quality > 0);
  }

  if !forced {
    selected.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.quality.cmp(&a.0.quality)));
  }

  selected
    .into_iter()
    .map(|(engine, _, unsupported)| (engine, unsupported))
    .collect()
}

/// `selectFallbackList` for built-in engines: score every candidate engine's
/// feature support, keep those at or above half the total requested priority,
/// narrow by stealth and file capability, then sort by support score and
/// quality. A forced engine list replaces the enabled list, skips the support
/// threshold, and keeps the caller's order.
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
  let forced = !forced_engines.is_empty();
  let candidates: Vec<Engine> = if forced {
    forced_engines.to_vec()
  } else {
    enabled_engines.to_vec()
  };
  let mut descriptors: Vec<EngineDescriptor> = Vec::new();
  for engine in candidates.iter().copied() {
    if !descriptors
      .iter()
      .any(|descriptor| descriptor.name == engine.as_str())
    {
      let mut descriptor = engine.descriptor(built_in_browser);
      descriptor.features = effective_features(engine, built_in_browser)
        .iter()
        .copied()
        .collect();
      descriptors.push(descriptor);
    }
  }
  select_descriptors(
    feature_flags,
    &descriptors,
    forced,
    forced,
    &BTreeMap::new(),
  )
  .into_iter()
  .filter_map(|(descriptor, unsupported)| {
    Engine::from_name(&descriptor.name).map(|engine| FallbackEntry {
      engine,
      unsupported_features: unsupported,
    })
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

/// Whether the deployment serves the Playwright engine through the built-in
/// CDP implementation for this request.
pub fn built_in_browser_for(meta: &ScrapeMeta) -> bool {
  meta.local_browser
    || meta.playwright_url.as_deref() == Some("http://playwright-service:3000/scrape")
    || std::env::var("RUSTCRAWL_BROWSER_EXTENSIONS").is_ok_and(|v| v == "true")
}

/// Whether a built-in engine is enabled for this deployment and request.
pub fn builtin_engine_enabled(engine: Engine, meta: &ScrapeMeta, config: &Config) -> bool {
  match engine {
    Engine::Playwright => config.playwright_configured() || meta.local_browser,
    Engine::Wikipedia => {
      config
        .wikipedia_enterprise_username
        .as_deref()
        .is_some_and(|value| !value.is_empty())
        && config
          .wikipedia_enterprise_password
          .as_deref()
          .is_some_and(|value| !value.is_empty())
        && crate::wikipedia::is_wikimedia_url(meta.rewritten_url_or_url())
    }
    Engine::Image => config.image_ocr_enabled,
    _ => true,
  }
}

/// Every registered descriptor (built-ins overlaid by contributed engines,
/// last-wins) paired with its enablement. Disabled engines stay in the map so
/// explicit forcing and metadata reporting can see them.
pub fn registered_descriptors(meta: &ScrapeMeta, config: &Config) -> Vec<(EngineDescriptor, bool)> {
  let built_in_browser = built_in_browser_for(meta);
  let mut out: Vec<(EngineDescriptor, bool)> = Engine::ALL
    .into_iter()
    .map(|engine| {
      (
        engine.descriptor(built_in_browser),
        builtin_engine_enabled(engine, meta, config),
      )
    })
    .collect();
  for contributed in meta.contributed_engines() {
    let descriptor = EngineDescriptor {
      name: contributed.name.clone(),
      quality: contributed.quality,
      features: contributed.features.clone(),
      file_only: contributed.file_only,
      explicit_only: contributed.explicit_only,
      cache: contributed.cache,
      supports_profile: contributed.supports_profile,
      prefetches_files: contributed.prefetches_files,
      allow_empty_content: contributed.allow_empty_content,
      method: contributed.method.clone(),
    };
    let enabled = contributed.enabled.as_ref()();
    let existing = out
      .iter()
      .position(|(entry, _)| entry.name == descriptor.name);
    if let Some(index) = existing {
      if let Some(entry) = out.get_mut(index) {
        *entry = (descriptor, enabled);
      }
    } else {
      out.push((descriptor, enabled));
    }
  }
  out
}

/// `isEngineAllowedByPolicy`: profile safety and lockdown/cache-only gates.
pub fn is_engine_allowed_by_policy(meta: &ScrapeMeta, descriptor: &EngineDescriptor) -> bool {
  if meta.internal.profile.is_some() && !descriptor.supports_profile {
    let prefetched_parser = (descriptor.name == "pdf"
      || descriptor.name == "document"
      || (descriptor.features.contains(&FeatureFlag::Image) && !descriptor.cache))
      && meta.internal.uploaded_file.is_some();
    if !prefetched_parser {
      return false;
    }
  }
  !((meta.internal.lockdown || meta.internal.agent_index_only) && !descriptor.cache)
}

fn forced_engine_names(meta: &ScrapeMeta) -> Vec<String> {
  let mut names: Vec<String> = meta
    .internal
    .force_engine
    .iter()
    .map(|engine| engine.as_str().to_string())
    .collect();
  names.extend(meta.internal.extra_force_engines.iter().cloned());
  names
}

pub(crate) fn is_raw_base64_capable(descriptor: &EngineDescriptor) -> bool {
  if matches!(
    descriptor.name.as_str(),
    "playwright"
      | "wikipedia"
      | "exchange"
      | "fire-engine;tlsclient"
      | "fire-engine;tlsclient;stealth"
  ) {
    return false;
  }
  !descriptor.cache
}

/// `resolveCandidateEngines`: deduplicate a candidate list, enforce policy,
/// skip unregistered or disabled engines, and compute unsupported features.
pub fn resolve_candidate_engines(
  meta: &ScrapeMeta,
  config: &Config,
  candidates: &[String],
  existing: &std::collections::HashMap<String, ResolvedFallbackEntry>,
  suppress_unsupported_warnings: bool,
) -> Vec<ResolvedFallbackEntry> {
  let descriptors = registered_descriptors(meta, config);
  let mut resolved = Vec::new();
  let mut seen = BTreeSet::new();
  for name in candidates {
    if !seen.insert(name.clone()) {
      continue;
    }
    let Some((descriptor, enabled)) = descriptors
      .iter()
      .find(|(descriptor, _)| &descriptor.name == name)
    else {
      tracing::warn!(engine = %name, "Skipping unregistered engine");
      continue;
    };
    if !is_engine_allowed_by_policy(meta, descriptor) {
      continue;
    }
    if let Some(prior) = existing.get(name) {
      let mut prior = prior.clone();
      if suppress_unsupported_warnings {
        prior.unsupported_features.clear();
      }
      resolved.push(prior);
      continue;
    }
    if !enabled && meta.mock.is_none() {
      continue;
    }
    let unsupported_features = if suppress_unsupported_warnings {
      BTreeSet::new()
    } else {
      meta
        .feature_flags
        .iter()
        .copied()
        .filter(|flag| !descriptor.supports(*flag))
        .collect()
    };
    resolved.push(ResolvedFallbackEntry {
      engine: descriptor.name.clone(),
      builtin: Engine::from_name(&descriptor.name),
      descriptor: descriptor.clone(),
      unsupported_features,
    });
  }
  resolved
}

/// The full `selectFallbackList` over registered (built-in + contributed)
/// engines, including cache eligibility, rawBase64/network restrictions,
/// profile policy and lockdown handling.
pub fn build_fallback_list(
  meta: &ScrapeMeta,
  config: &Config,
) -> Result<Vec<ResolvedFallbackEntry>, ScrapeFailure> {
  let descriptors = registered_descriptors(meta, config);
  build_fallback_list_from_descriptors(meta, &descriptors)
}

/// Core of [`build_fallback_list`] over an explicit descriptor table. Kept
/// separate so lockdown/agent-index-only forcing can be tested without
/// mutating the process-wide engine registry.
fn build_fallback_list_from_descriptors(
  meta: &ScrapeMeta,
  descriptors: &[(EngineDescriptor, bool)],
) -> Result<Vec<ResolvedFallbackEntry>, ScrapeFailure> {
  let descriptor_for = |name: &str| -> Option<&(EngineDescriptor, bool)> {
    descriptors
      .iter()
      .find(|(descriptor, _)| descriptor.name == name)
  };
  let has_raw_base64 = meta.options.has_format("rawBase64");
  let has_network = meta.options.has_format("network");
  if has_raw_base64 {
    if meta.internal.agent_index_only {
      return Err(ScrapeFailure::AgentIndexOnly);
    }
    if meta.internal.min_age.is_some() {
      return Err(ScrapeFailure::NoCachedData);
    }
    if meta.internal.lockdown {
      return Ok(Vec::new());
    }
  }
  if has_network {
    if meta.internal.agent_index_only {
      return Err(ScrapeFailure::AgentIndexOnly);
    }
    if meta.internal.min_age.is_some() {
      return Err(ScrapeFailure::NoCachedData);
    }
  }

  let enabled: Vec<&(EngineDescriptor, bool)> =
    descriptors.iter().filter(|(_, enabled)| *enabled).collect();
  let mut engine_names: Vec<String> = enabled
    .iter()
    .filter(|(descriptor, _)| !descriptor.explicit_only)
    .map(|(descriptor, _)| descriptor.name.clone())
    .collect();
  let cache_engine_names: Vec<String> = enabled
    .iter()
    .filter(|(descriptor, _)| descriptor.cache)
    .map(|(descriptor, _)| descriptor.name.clone())
    .collect();

  let mut forced = forced_engine_names(meta);
  if has_raw_base64 {
    let raw_base64_only = crate::markdown_options::is_raw_base64_only(&meta.options.formats);
    if raw_base64_only && forced.is_empty() {
      if engine_names.iter().any(|name| name == "fetch")
        && descriptor_for("fetch")
          .is_some_and(|(descriptor, _)| is_engine_allowed_by_policy(meta, descriptor))
      {
        let descriptor =
          descriptor_for("fetch").map(|(descriptor, _)| EngineDescriptor::clone(descriptor));
        if let Some(descriptor) = descriptor {
          return Ok(vec![ResolvedFallbackEntry {
            engine: descriptor.name.clone(),
            builtin: Engine::from_name(&descriptor.name),
            descriptor,
            unsupported_features: BTreeSet::new(),
          }]);
        }
      }
      return Ok(Vec::new());
    }
    let allowed: BTreeSet<&str> = if raw_base64_only {
      ["fetch"].into_iter().collect()
    } else {
      ["fetch", "pdf", "document"].into_iter().collect()
    };
    engine_names.retain(|name| allowed.contains(name.as_str()));
  }

  if meta.internal.lockdown || meta.internal.agent_index_only {
    engine_names = cache_engine_names.clone();
    forced = cache_engine_names;
  } else if !crate::request_context::should_allow_cache_engines(meta) {
    engine_names
      .retain(|name| !descriptor_for(name).is_some_and(|(descriptor, _)| descriptor.cache));
  }

  if !crate::wikipedia::is_wikimedia_url(meta.rewritten_url_or_url()) {
    engine_names.retain(|name| name != "wikipedia");
  }

  let raw_current: Vec<String> = if !forced.is_empty() {
    forced.clone()
  } else {
    engine_names
  };
  let current: Vec<String> = if has_raw_base64 {
    raw_current
      .into_iter()
      .filter(|name| {
        descriptor_for(name).is_some_and(|(descriptor, _)| is_raw_base64_capable(descriptor))
      })
      .collect()
  } else {
    raw_current
  };

  let allowed_engines: Vec<EngineDescriptor> = current
    .iter()
    .filter_map(|name| {
      let (descriptor, _) = descriptor_for(name)?;
      is_engine_allowed_by_policy(meta, descriptor).then(|| EngineDescriptor::clone(descriptor))
    })
    .collect();

  // Lockdown/agent-index-only populate `forced` with the cache engines just
  // like upstream mutating `meta.internalOptions.forceEngine = cacheEngines`.
  // Both the network candidate filter and ordering treat that as forced.
  let candidates: Vec<EngineDescriptor> =
    if meta.feature_flags.contains(&FeatureFlag::Network) && forced.is_empty() {
      allowed_engines
        .into_iter()
        .filter(|descriptor| descriptor.supports(FeatureFlag::Network))
        .collect()
    } else {
      allowed_engines
    };

  let was_forced = !forced.is_empty();
  let selected = select_descriptors(
    &meta.feature_flags,
    &candidates,
    was_forced,
    false,
    &meta.feature_priorities(),
  );
  Ok(
    selected
      .into_iter()
      .map(|(descriptor, unsupported_features)| ResolvedFallbackEntry {
        engine: descriptor.name.clone(),
        builtin: Engine::from_name(&descriptor.name),
        descriptor,
        unsupported_features,
      })
      .collect(),
  )
}

impl ScrapeMeta {
  /// Exposes capability, enablement and cache metadata for every built-in and
  /// contributed engine, mirroring `engines/metadata.ts` + the service
  /// registry.
  pub fn engine_metadata(&self, config: &Config) -> Vec<EngineMetadata> {
    let contributed_names: BTreeSet<String> = self
      .contributed_engines()
      .into_iter()
      .map(|engine| engine.name.clone())
      .collect();
    registered_descriptors(self, config)
      .into_iter()
      .map(|(descriptor, enabled)| EngineMetadata {
        contributed: contributed_names.contains(&descriptor.name),
        name: descriptor.name,
        quality: descriptor.quality,
        features: descriptor.features,
        method: descriptor.method,
        explicit_only: descriptor.explicit_only,
        cache: descriptor.cache,
        file_only: descriptor.file_only,
        supports_profile: descriptor.supports_profile,
        prefetches_files: descriptor.prefetches_files,
        allow_empty_content: descriptor.allow_empty_content,
        enabled,
      })
      .collect()
  }

  /// The fallback list for this request over all registered engines.
  pub fn fallback_list(
    &self,
    config: &Config,
  ) -> Result<Vec<ResolvedFallbackEntry>, ScrapeFailure> {
    build_fallback_list(self, config)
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
  /// Shared per-request hook state (the original's `meta.state`).
  pub state: crate::hooks::ScrapeState,
  /// The engine that produced the winning result, set before transformers
  /// run so exchange-style results can be recognized.
  winner_engine: Arc<Mutex<Option<String>>>,
  /// The shared HTTP client, built once per scrape.
  client: GuardedClient,
  cleaned_page: Arc<Mutex<CleanedPage>>,
  /// Request-scoped engine snapshot captured when the meta was built (set by
  /// a service bridge). `None` uses the process-wide contributed registry.
  engine_scope: Option<Arc<crate::engine_registry::EngineScope>>,
  /// Browser-prefetched PDF handoff (upstream `meta.pdfPrefetch`): a browser
  /// engine that captured a PDF response deposits it here and asks the
  /// waterfall for the `pdf` feature; the PDF engine consumes it and runs
  /// `complete_truncated_handoff`. Shared through the `Arc` so a browser task
  /// holding an `Arc<ScrapeMeta>` and the retry loop see the same slot.
  pub(crate) pdf_prefetch: Arc<Mutex<Option<crate::pdf_handoff::PdfPrefetch>>>,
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
    let mut internal = internal;
    // ZDR always verifies TLS, for every engine, even when the request asks to
    // skip verification; restricted modes normalize the explicit flag so every
    // downstream check reads the same state (upstream scrapeURL lines 1452-1460).
    if internal.zero_data_retention_active() {
      internal.zero_data_retention = true;
      options.skip_tls_verification = false;
    }
    let negotiated_headers = crate::markdown_options::with_markdown_negotiation_headers(
      options.headers.as_ref(),
      &options.formats,
    );
    options.headers = negotiated_headers;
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
      state: crate::hooks::ScrapeState::new(),
      winner_engine: Arc::new(Mutex::new(None)),
      client,
      cleaned_page: Arc::default(),
      engine_scope: crate::engine_registry::current_scope(),
      pdf_prefetch: Arc::new(Mutex::new(None)),
    }
  }

  /// Contributed engines visible to this scrape: the request-scoped service
  /// snapshot when one was captured, otherwise the process-wide registry.
  pub(crate) fn contributed_engines(&self) -> Vec<Arc<crate::engine_registry::ContributedEngine>> {
    match &self.engine_scope {
      Some(scope) => scope.registered(),
      None => crate::engine_registry::registered(),
    }
  }

  /// Looks up a contributed engine visible to this scrape.
  pub(crate) fn contributed_engine(
    &self,
    name: &str,
  ) -> Option<Arc<crate::engine_registry::ContributedEngine>> {
    match &self.engine_scope {
      Some(scope) => scope.get(name),
      None => crate::engine_registry::get(name),
    }
  }

  /// Feature priorities in effect for this scrape.
  pub(crate) fn feature_priorities(&self) -> BTreeMap<String, u32> {
    match &self.engine_scope {
      Some(scope) => scope.feature_priorities.clone(),
      None => crate::engine_registry::current_scope()
        .map(|scope| scope.feature_priorities.clone())
        .unwrap_or_default(),
    }
  }

  /// Deposit a browser-captured PDF handoff for the PDF engine, replacing any
  /// earlier unused handoff (whose temp file is removed).
  pub(crate) fn stash_pdf_prefetch(&self, prefetch: crate::pdf_handoff::PdfPrefetch) {
    let mut slot = self
      .pdf_prefetch
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(previous) = slot.replace(prefetch) {
      drop(previous);
    }
  }

  /// Take the browser-captured PDF handoff, if a browser engine deposited one.
  pub(crate) fn take_pdf_prefetch(&self) -> Option<crate::pdf_handoff::PdfPrefetch> {
    self
      .pdf_prefetch
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .take()
  }

  /// Whether a browser-captured PDF handoff is waiting for the PDF engine.
  pub(crate) fn has_pdf_prefetch(&self) -> bool {
    self
      .pdf_prefetch
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner())
      .is_some()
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

  /// The engine that won the waterfall for this scrape.
  pub fn winner_engine(&self) -> Option<String> {
    self
      .winner_engine
      .lock()
      .ok()
      .and_then(|engine| engine.clone())
  }

  pub(crate) fn set_winner_engine(&self, engine: impl Into<String>) {
    if let Ok(mut slot) = self.winner_engine.lock() {
      *slot = Some(engine.into());
    }
  }

  /// The request context carried through every engine attempt.
  pub fn attempt_request_context(&self) -> crate::request_context::AttemptRequestContext {
    crate::request_context::AttemptRequestContext::for_meta(self)
  }

  /// Whether cache-backed engines are eligible for this request.
  pub fn cache_engines_allowed(&self) -> bool {
    crate::request_context::should_allow_cache_engines(self)
  }

  /// The profile the request asks engines to use, if any.
  pub fn profile(&self) -> Option<&str> {
    self.internal.profile.as_deref()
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
  fn network_format_selects_only_network_capable_browser_engines() {
    // The built-in/extended Playwright engine captures browser network
    // responses; Fetch does not, so the network flag must drop it.
    let built_in = select_fallback_list(
      &flags(&[FeatureFlag::Network, FeatureFlag::WaitFor]),
      &[],
      &[Engine::Playwright, Engine::Fetch],
      true,
    );
    assert_eq!(built_in.len(), 1);
    assert_eq!(built_in[0].engine, Engine::Playwright);
    assert!(
      !built_in[0]
        .unsupported_features
        .contains(&FeatureFlag::Network)
    );

    // The base microservice spec does not declare network capture (the
    // sidecar negotiates it at runtime); without an extended browser or a
    // contributed network engine, selection fails closed instead of routing
    // the request to an engine that cannot capture responses.
    let base = select_fallback_list(
      &flags(&[FeatureFlag::Network, FeatureFlag::WaitFor]),
      &[],
      &[Engine::Playwright, Engine::Fetch],
      false,
    );
    assert!(base.is_empty());

    let fetch_only =
      select_fallback_list(&flags(&[FeatureFlag::Network]), &[], &[Engine::Fetch], true);
    assert!(fetch_only.is_empty());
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
  fn zero_data_retention_forces_tls_verification_and_normalizes_flag() {
    let options = ScrapeOptions {
      skip_tls_verification: true,
      ..ScrapeOptions::default()
    };
    let meta = ScrapeMeta::new(
      "zdr".to_string(),
      "https://example.com".to_string(),
      options.clone(),
      InternalOptions {
        zero_data_retention: true,
        ..InternalOptions::default()
      },
    );
    assert!(meta.internal.zero_data_retention);
    assert!(meta.internal.zero_data_retention_active());
    assert!(!meta.options.skip_tls_verification);
    assert!(
      !meta
        .feature_flags
        .contains(&FeatureFlag::SkipTlsVerification)
    );

    // Restricted modes normalize the explicit flag too so every downstream
    // check agrees with upstream's ctx/internalOptions pair.
    for internal in [
      InternalOptions {
        lockdown: true,
        ..InternalOptions::default()
      },
      InternalOptions {
        agent_index_only: true,
        ..InternalOptions::default()
      },
    ] {
      let restricted = ScrapeMeta::new(
        "restricted".to_string(),
        "https://example.com".to_string(),
        options.clone(),
        internal,
      );
      assert!(restricted.internal.zero_data_retention);
      assert!(restricted.internal.zero_data_retention_active());
      assert!(!restricted.options.skip_tls_verification);
      assert!(
        !restricted
          .feature_flags
          .contains(&FeatureFlag::SkipTlsVerification)
      );
    }

    let plain = ScrapeMeta::new(
      "plain".to_string(),
      "https://example.com".to_string(),
      options,
      InternalOptions::default(),
    );
    assert!(!plain.internal.zero_data_retention_active());
    assert!(plain.options.skip_tls_verification);
    assert!(
      plain
        .feature_flags
        .contains(&FeatureFlag::SkipTlsVerification)
    );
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

  #[test]
  fn feature_flag_metadata_matches_upstream_priorities() {
    let expected = [
      (FeatureFlag::Actions, "actions", 20),
      (FeatureFlag::Screenshot, "screenshot", 10),
      (
        FeatureFlag::ScreenshotFullScreen,
        "screenshot@fullScreen",
        10,
      ),
      (FeatureFlag::WaitFor, "waitFor", 1),
      (FeatureFlag::WaitForSelector, "waitForSelector", 10),
      (FeatureFlag::Viewport, "viewport", 10),
      (FeatureFlag::ColorScheme, "colorScheme", 10),
      (FeatureFlag::DismissOverlays, "dismissOverlays", 10),
      (FeatureFlag::IncludeFrames, "includeFrames", 10),
      (FeatureFlag::Network, "network", 25),
      (FeatureFlag::Atsv, "atsv", 90),
      (FeatureFlag::Location, "location", 10),
      (FeatureFlag::Mobile, "mobile", 10),
      (FeatureFlag::SkipTlsVerification, "skipTlsVerification", 10),
      (FeatureFlag::UseFastMode, "useFastMode", 90),
      (FeatureFlag::StealthProxy, "stealthProxy", 20),
      (FeatureFlag::Pdf, "pdf", 100),
      (FeatureFlag::Document, "document", 100),
      (FeatureFlag::Image, "image", 100),
      (FeatureFlag::DisableAdblock, "disableAdblock", 10),
    ];
    assert_eq!(FeatureFlag::ALL_FLAGS.len(), expected.len());
    for (flag, name, priority) in expected {
      assert_eq!(flag.as_str(), name);
      assert_eq!(flag.priority(), priority);
      assert!(FeatureFlag::ALL_FLAGS.contains(&flag));
    }
  }

  #[test]
  fn engine_descriptors_expose_capability_and_cache_metadata() {
    let fetch = Engine::Fetch.descriptor(false);
    assert_eq!(fetch.name, "fetch");
    assert_eq!(fetch.quality, 5);
    assert!(!fetch.cache);
    assert!(!fetch.explicit_only);
    assert!(!fetch.file_only);
    assert_eq!(fetch.method, "scrapeURLWithFetch");
    assert!(fetch.features.contains(&FeatureFlag::UseFastMode));

    let pdf = Engine::Pdf.descriptor(false);
    assert!(pdf.file_only);
    assert!(pdf.prefetches_files);
    assert!(pdf.features.contains(&FeatureFlag::Pdf));
    assert_eq!(pdf.method, "scrapePDF");

    let microservice = Engine::Playwright.descriptor(false);
    assert!(!microservice.features.contains(&FeatureFlag::Actions));
    assert!(!microservice.features.contains(&FeatureFlag::Network));
    let built_in = Engine::Playwright.descriptor(true);
    assert!(built_in.features.contains(&FeatureFlag::Actions));
    assert!(built_in.features.contains(&FeatureFlag::Network));
    assert!(
      built_in
        .features
        .contains(&FeatureFlag::ScreenshotFullScreen)
    );
    assert!(built_in.features.contains(&FeatureFlag::WaitForSelector));
    assert!(!fetch.features.contains(&FeatureFlag::Network));
  }

  #[test]
  fn fallback_list_selects_playwright_for_network_format_in_extended_deployments() {
    use firecrawl_types::options::{NetworkOptions, WaitFor};

    let network = Format::Network(NetworkOptions {
      urls: vec!["https://example.com/api/*".to_string()],
    });
    let mut config = firecrawl_types::Config::from_env();
    config.image_ocr_enabled = false;
    config.wikipedia_enterprise_username = None;
    config.wikipedia_enterprise_password = None;
    config.forced_engine_domains = None;

    // The bundled Compose sidecar endpoint is the extended Rust browser
    // service, so it is credited with network capture like the local browser.
    config.playwright_microservice_url = Some("http://playwright-service:3000/scrape".to_string());
    for formats in [
      vec![Format::markdown(), network.clone()],
      vec![network.clone()],
    ] {
      let options = ScrapeOptions {
        formats,
        wait_for: WaitFor::Selector("#loaded".to_string()),
        ..ScrapeOptions::default()
      };
      let meta = ScrapeMeta::new_with_config(
        "network-job".to_string(),
        "https://example.com".to_string(),
        options,
        InternalOptions::default(),
        &config,
      );
      let list = meta.fallback_list(&config).expect("fallback list");
      let names: Vec<&str> = list.iter().map(|entry| entry.engine.as_str()).collect();
      assert_eq!(names, vec!["playwright"]);
      assert!(!list[0].unsupported_features.contains(&FeatureFlag::Network));
    }

    // The built-in local CDP browser is the normal self-hosted browser
    // deployment and captures network responses itself.
    config.playwright_microservice_url = None;
    let mut local_meta = ScrapeMeta::new(
      "network-local-job".to_string(),
      "https://example.com".to_string(),
      ScrapeOptions {
        formats: vec![Format::markdown(), network.clone()],
        wait_for: WaitFor::Selector("#loaded".to_string()),
        ..ScrapeOptions::default()
      },
      InternalOptions::default(),
    );
    local_meta.local_browser = true;
    let list = local_meta.fallback_list(&config).expect("fallback list");
    let names: Vec<&str> = list.iter().map(|entry| entry.engine.as_str()).collect();
    assert_eq!(names, vec!["playwright"]);
    assert!(!list[0].unsupported_features.contains(&FeatureFlag::Network));

    // An upstream/base Playwright sidecar keeps the upstream spec without
    // network capture, and Fetch cannot capture subresources: selection
    // fails closed with no candidates rather than silently degrading.
    config.playwright_microservice_url = Some("http://localhost:3003/scrape".to_string());
    let options = ScrapeOptions {
      formats: vec![Format::markdown(), network],
      wait_for: WaitFor::Selector("#loaded".to_string()),
      ..ScrapeOptions::default()
    };
    let base_meta = ScrapeMeta::new_with_config(
      "network-base-job".to_string(),
      "https://example.com".to_string(),
      options,
      InternalOptions::default(),
      &config,
    );
    assert!(
      base_meta
        .fallback_list(&config)
        .expect("fallback list")
        .is_empty()
    );
  }

  fn test_descriptor(
    name: &str,
    quality: i32,
    cache: bool,
    features: &[FeatureFlag],
  ) -> EngineDescriptor {
    EngineDescriptor {
      name: name.to_string(),
      quality,
      features: features.iter().copied().collect(),
      file_only: false,
      explicit_only: false,
      cache,
      supports_profile: false,
      prefetches_files: false,
      allow_empty_content: false,
      method: "scrape".to_string(),
    }
  }

  fn meta_with_internal(internal: InternalOptions) -> ScrapeMeta {
    ScrapeMeta::new(
      "test-id".to_string(),
      "https://example.com/page".to_string(),
      ScrapeOptions::default(),
      internal,
    )
  }

  #[test]
  fn lockdown_and_agent_index_only_treat_cache_engines_as_forced() {
    let descriptors = vec![
      (
        test_descriptor("cache-low", 5, true, &[FeatureFlag::WaitFor]),
        true,
      ),
      (test_descriptor("cache-high", 100, true, &[]), true),
      (test_descriptor("fetch", 50, false, &[]), true),
    ];

    for internal in [
      InternalOptions {
        lockdown: true,
        ..InternalOptions::default()
      },
      InternalOptions {
        agent_index_only: true,
        ..InternalOptions::default()
      },
    ] {
      let meta = meta_with_internal(internal);
      let engines: Vec<String> = build_fallback_list_from_descriptors(&meta, &descriptors)
        .expect("fallback list")
        .into_iter()
        .map(|entry| entry.engine)
        .collect();
      // Cache-engine registration order is preserved (not re-sorted by
      // score/quality) and non-cache engines are excluded.
      assert_eq!(engines, vec!["cache-low", "cache-high"]);
    }

    // Without lockdown/agent-index-only, cache engines are still ranked by
    // quality like the original's unforced selection.
    let unforced = meta_with_internal(InternalOptions::default());
    let engines: Vec<String> = build_fallback_list_from_descriptors(&unforced, &descriptors)
      .expect("fallback list")
      .into_iter()
      .map(|entry| entry.engine)
      .collect();
    assert_eq!(engines, vec!["cache-high", "fetch", "cache-low"]);
  }

  #[test]
  fn lockdown_skips_network_candidate_filter_like_forced_engine() {
    let descriptors = vec![
      (
        test_descriptor("cache-network", 10, true, &[FeatureFlag::Network]),
        true,
      ),
      (
        test_descriptor("cache-file", 20, true, &[FeatureFlag::Pdf]),
        true,
      ),
    ];
    let flags = flags(&[FeatureFlag::Network, FeatureFlag::Pdf]);

    // Unforced requests with a network feature still narrow candidates to
    // network-capable engines.
    let mut unforced = meta_with_internal(InternalOptions::default());
    unforced.feature_flags = flags.clone();
    let engines: Vec<String> = build_fallback_list_from_descriptors(&unforced, &descriptors)
      .expect("fallback list")
      .into_iter()
      .map(|entry| entry.engine)
      .collect();
    assert_eq!(engines, vec!["cache-network"]);

    // Under lockdown/agent-index-only, cache engines are implicitly forced,
    // so the network filter must not drop a cache engine that serves another
    // requested feature: `cache-file` (Pdf support) survives candidate
    // filtering and wins the file-capability narrowing instead of being
    // replaced by the network-only engine.
    for internal in [
      InternalOptions {
        lockdown: true,
        ..InternalOptions::default()
      },
      InternalOptions {
        agent_index_only: true,
        ..InternalOptions::default()
      },
    ] {
      let mut meta = meta_with_internal(internal);
      meta.feature_flags = flags.clone();
      let engines: Vec<String> = build_fallback_list_from_descriptors(&meta, &descriptors)
        .expect("fallback list")
        .into_iter()
        .map(|entry| entry.engine)
        .collect();
      assert_eq!(engines, vec!["cache-file"]);
    }
  }
}
