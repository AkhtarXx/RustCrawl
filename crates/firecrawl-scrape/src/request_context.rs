//! Request-shape helpers carried through engine selection and every attempt,
//! ported from `apps/api/src/scraper/scrapeURL/lib/request-context.ts` and the
//! cache-eligibility predicates of `engines/index.ts`.

use firecrawl_types::options::{Format, ImageEncoding, ScrapeOptions};

use crate::meta::ScrapeMeta;

/// `hasCustomRequestContext`: headers, browser actions or a profile make the
/// request specific to this caller, so a shared cached response cannot be
/// served and anonymous engines must not replace an authenticated profile.
pub fn has_custom_request_context(options: &ScrapeOptions, profile: Option<&str>) -> bool {
  options
    .headers
    .as_ref()
    .is_some_and(|headers| !headers.is_empty())
    || options
      .actions
      .as_ref()
      .is_some_and(|actions| !actions.is_empty())
    || profile.is_some()
}

/// `hasCustomRenderingOptions`: rendering controls that a cached snapshot
/// cannot satisfy.
pub fn has_custom_rendering_options(options: &ScrapeOptions) -> bool {
  options.viewport.is_some()
    || options.color_scheme.is_some()
    || options.wait_for.selector().is_some()
    || options.dismiss_cookies == Some(true)
    || options.dismiss_popups == Some(true)
    || options.include_frames.is_some()
}

/// The screenshot-format half of `shouldAllowCacheEngines`: non-default
/// capture settings make the cached snapshot ineligible.
fn has_custom_screenshot_settings(options: &ScrapeOptions) -> bool {
  let Some(Format::Screenshot {
    quality,
    viewport,
    capture,
    ..
  }) = options.format_of_type("screenshot")
  else {
    return false;
  };
  quality.is_some()
    || viewport.is_some()
    || capture.selector.is_some()
    || capture.clip.is_some()
    || capture
      .format
      .is_some_and(|format| format != ImageEncoding::Png)
    || !capture.settle_animations
}

/// `shouldAllowCacheEngines`: cache-backed engines join the normal waterfall
/// only when the request could be answered by a cached snapshot.
pub fn should_allow_cache_engines(meta: &ScrapeMeta) -> bool {
  if meta.internal.is_parse {
    return false;
  }
  !has_custom_screenshot_settings(&meta.options)
    && !meta.options.has_format("network")
    && !meta.options.has_format("rawBase64")
    && !crate::markdown_options::prefers_markdown_direct(&meta.options.formats)
    && meta.internal.max_age != Some(0)
    && !has_custom_request_context(&meta.options, meta.internal.profile.as_deref())
    && !has_custom_rendering_options(&meta.options)
}

/// What a single engine attempt is allowed to know about the request context:
/// the profile that must be honored and whether cached results are eligible.
/// Every racing engine receives the same snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRequestContext {
  pub profile: Option<String>,
  pub cache_eligible: bool,
  pub custom_request_context: bool,
  pub custom_rendering_options: bool,
}

impl AttemptRequestContext {
  pub fn for_meta(meta: &ScrapeMeta) -> Self {
    Self {
      profile: meta.internal.profile.clone(),
      cache_eligible: should_allow_cache_engines(meta),
      custom_request_context: has_custom_request_context(
        &meta.options,
        meta.internal.profile.as_deref(),
      ),
      custom_rendering_options: has_custom_rendering_options(&meta.options),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::internal::InternalOptions;
  use crate::meta::ScrapeMeta;

  fn meta(options: ScrapeOptions, internal: InternalOptions) -> ScrapeMeta {
    ScrapeMeta::new(
      "test".to_string(),
      "https://example.com".to_string(),
      options,
      internal,
    )
  }

  #[test]
  fn custom_request_context_detects_headers_actions_and_profile() {
    let mut options = ScrapeOptions::default();
    assert!(!has_custom_request_context(&options, None));

    let mut headers = std::collections::BTreeMap::new();
    headers.insert("X-Test".to_string(), "1".to_string());
    options.headers = Some(headers);
    assert!(has_custom_request_context(&options, None));
    options.headers = None;

    options.actions = Some(vec![firecrawl_types::options::Action::Wait {
      milliseconds: Some(10),
      selector: None,
    }]);
    assert!(has_custom_request_context(&options, None));
    options.actions = None;

    assert!(has_custom_request_context(&options, Some("profile-1")));
  }

  #[test]
  fn custom_rendering_options_detect_each_control() {
    let mut options = ScrapeOptions::default();
    assert!(!has_custom_rendering_options(&options));

    options.viewport = Some(firecrawl_types::options::Viewport {
      width: 1024,
      height: 768,
    });
    assert!(has_custom_rendering_options(&options));
    options.viewport = None;

    options.color_scheme = Some(firecrawl_types::options::ColorScheme::Dark);
    assert!(has_custom_rendering_options(&options));
    options.color_scheme = None;

    options.wait_for = firecrawl_types::options::WaitFor::Selector("#content".to_string());
    assert!(has_custom_rendering_options(&options));
    options.wait_for = firecrawl_types::options::WaitFor::Milliseconds(100);
    assert!(!has_custom_rendering_options(&options));

    options.dismiss_cookies = Some(true);
    assert!(has_custom_rendering_options(&options));
    options.dismiss_cookies = None;

    options.dismiss_popups = Some(true);
    assert!(has_custom_rendering_options(&options));
    options.dismiss_popups = None;

    options.include_frames = Some(firecrawl_types::options::IncludeFrames::Flag(true));
    assert!(has_custom_rendering_options(&options));
  }

  #[test]
  fn cache_eligibility_follows_request_shape_and_max_age() {
    let plain = meta(ScrapeOptions::default(), InternalOptions::default());
    assert!(should_allow_cache_engines(&plain));

    let fresh = meta(
      ScrapeOptions::default(),
      InternalOptions {
        max_age: Some(0),
        ..Default::default()
      },
    );
    assert!(!should_allow_cache_engines(&fresh));

    let cached = meta(
      ScrapeOptions::default(),
      InternalOptions {
        max_age: Some(60_000),
        ..Default::default()
      },
    );
    assert!(should_allow_cache_engines(&cached));

    let parse = meta(
      ScrapeOptions::default(),
      InternalOptions {
        is_parse: true,
        ..Default::default()
      },
    );
    assert!(!should_allow_cache_engines(&parse));

    let mut with_headers = ScrapeOptions::default();
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("Authorization".to_string(), "Bearer x".to_string());
    with_headers.headers = Some(headers);
    assert!(!should_allow_cache_engines(&meta(
      with_headers,
      InternalOptions::default()
    )));

    let with_profile = meta(
      ScrapeOptions::default(),
      InternalOptions {
        profile: Some("profile-1".to_string()),
        ..Default::default()
      },
    );
    assert!(!should_allow_cache_engines(&with_profile));
  }

  #[test]
  fn attempt_context_is_a_stable_snapshot() {
    let m = meta(
      ScrapeOptions::default(),
      InternalOptions {
        profile: Some("p".to_string()),
        max_age: Some(60_000),
        ..Default::default()
      },
    );
    let attempt = AttemptRequestContext::for_meta(&m);
    assert_eq!(attempt.profile.as_deref(), Some("p"));
    assert!(!attempt.cache_eligible);
    assert!(attempt.custom_request_context);
    assert!(!attempt.custom_rendering_options);
  }
}
