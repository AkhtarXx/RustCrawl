//! HTML cleaning glue, ported from `lib/removeUnwantedElements.ts`
//! (`htmlTransform`).
//!
//! The real implementation lives in the vendored `firecrawl-core` crate
//! (`transform_html` / `transform_html_checked`); the original TypeScript
//! keeps a Cheerio fallback and shadow-mode telemetry around it for the
//! cloud rollout of that native module. In a fully-Rust port there is no
//! second implementation to fall back to, so this glue only keeps the
//! misfire-fallback behavior, which is a quality feature, not rollout
//! scaffolding.

use firecrawl_core::html::{TransformHtmlOptions, transform_html, transform_html_checked};
use firecrawl_types::ScrapeOptions;

use crate::markdown::parse_markdown;

/// `ONLY_MAIN_CONTENT_MISFIRE_FALLBACK`: off / shadow / enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MisfireFallbackMode {
  Off,
  Shadow,
  Enforce,
}

impl MisfireFallbackMode {
  /// Reads the environment like `getOnlyMainContentMisfireFallbackMode`, but
  /// defaults to `off`. Upstream's default, `shadow`, returns the same HTML and
  /// only logs how often the rule misfires, at about 15% of a scrape's time.
  pub fn from_env() -> Self {
    match std::env::var("ONLY_MAIN_CONTENT_MISFIRE_FALLBACK") {
      Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
        "shadow" => Self::Shadow,
        "enforce" => Self::Enforce,
        _ => Self::Off,
      },
      Err(_) => Self::Off,
    }
  }
}

/// The flags the native transform receives. Both are opt-in via their
/// environment variables (`ONLY_MAIN_CONTENT_SECTION_HEADERS_MODE`,
/// `ONLY_MAIN_CONTENT_BOILERPLATE_MODE`); the shipped default is `shadow`,
/// which leaves them off exactly like the original.
fn transform_options(html: String, url: &str, options: &ScrapeOptions) -> TransformHtmlOptions {
  TransformHtmlOptions {
    html,
    url: url.to_string(),
    include_tags: options
      .include_tags
      .as_ref()
      .map(|tags| {
        tags
          .iter()
          .map(|tag| tag.trim().to_string())
          .filter(|tag| !tag.is_empty())
          .collect()
      })
      .unwrap_or_default(),
    exclude_tags: {
      let mut excluded: Vec<String> = options
        .exclude_tags
        .as_ref()
        .map(|tags| {
          tags
            .iter()
            .map(|tag| tag.trim().to_string())
            .filter(|tag| !tag.is_empty())
            .collect()
        })
        .unwrap_or_default();
      if let Some(firecrawl_types::options::IncludeFrames::Flag(false)) = options.include_frames {
        excluded.extend(
          [
            "iframe",
            "frame",
            r#"div[data-original-tag="iframe"]"#,
            r#"div[data-original-tag="frame"]"#,
          ]
          .map(str::to_owned),
        );
      }
      excluded
    },
    only_main_content: options.only_main_content,
    preserve_section_headers: env_mode_is_enforce("ONLY_MAIN_CONTENT_SECTION_HEADERS_MODE"),
    strip_permalinks_and_boilerplate: env_mode_is_enforce("ONLY_MAIN_CONTENT_BOILERPLATE_MODE"),
  }
}

fn env_mode_is_enforce(key: &str) -> bool {
  std::env::var(key).is_ok_and(|value| value.trim().eq_ignore_ascii_case("enforce"))
}

/// `htmlTransform`: clean raw HTML for the requested options. A failure inside
/// the transformer surfaces as an error — in the original this is where it
/// fell back to Cheerio, but there is no second implementation here.
pub fn html_transform(
  html: &str,
  url: &str,
  options: &ScrapeOptions,
  mode: MisfireFallbackMode,
) -> Result<String, firecrawl_types::ScrapeFailure> {
  let opts = transform_options(html.to_string(), url, options);

  if !options.only_main_content || mode == MisfireFallbackMode::Off {
    return transform_html(opts).map_err(|error| firecrawl_types::ScrapeFailure::Unknown {
      inner: error.to_string(),
    });
  }

  let result =
    transform_html_checked(opts, mode == MisfireFallbackMode::Enforce).map_err(|error| {
      firecrawl_types::ScrapeFailure::Unknown {
        inner: error.to_string(),
      }
    })?;

  if result.main_content_misfired {
    tracing::info!(
      fallback_status = if mode == MisfireFallbackMode::Enforce {
        "recovered"
      } else {
        "no_recovery"
      },
      text_before_chars = result.text_before_chars,
      text_after_chars = result.text_after_chars,
      retention_percent = result.retention_percent,
      "only_main_content_misfire"
    );
  }
  Ok(result.html)
}

/// The page a scrape cleaned last, with its Markdown. The quality check and the
/// transformers need the same conversion of the same page, and it is most of
/// what a scrape costs.
#[derive(Debug, Default)]
pub(crate) struct CleanedPage {
  source: Option<CleaningInput>,
  html: String,
  markdown: Option<String>,
}

/// Everything the cleaned HTML depends on.
#[derive(Debug, PartialEq)]
struct CleaningInput {
  html: String,
  url: String,
  only_main_content: bool,
  include_tags: Option<Vec<String>>,
  exclude_tags: Option<Vec<String>>,
  enforce: bool,
}

impl CleanedPage {
  /// [`html_transform`], or its remembered result for the same input.
  pub(crate) fn clean(
    &mut self,
    html: &str,
    url: &str,
    options: &ScrapeOptions,
    mode: MisfireFallbackMode,
  ) -> Result<String, firecrawl_types::ScrapeFailure> {
    let source = CleaningInput {
      html: html.to_string(),
      url: url.to_string(),
      only_main_content: options.only_main_content,
      include_tags: options.include_tags.clone(),
      exclude_tags: options.exclude_tags.clone(),
      enforce: mode == MisfireFallbackMode::Enforce,
    };
    if self.source.as_ref() != Some(&source) {
      *self = Self {
        html: html_transform(html, url, options, mode)?,
        source: Some(source),
        markdown: None,
      };
    }
    Ok(self.html.clone())
  }

  /// `parse_markdown`, remembered when `html` is the page cleaned last.
  pub(crate) fn markdown(&mut self, html: &str) -> String {
    if self.source.is_none() || self.html != html {
      return parse_markdown(html);
    }
    self
      .markdown
      .get_or_insert_with(|| parse_markdown(html))
      .clone()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn strips_scripts_and_navigation() {
    let html = r#"<html><head><title>T</title></head><body>
      <header>nav stuff</header>
      <main><p>Real content</p></main>
      <footer>footer</footer>
      <script>evil()</script>
    </body></html>"#;
    let options = ScrapeOptions::default();
    let cleaned = html_transform(
      html,
      "https://example.com",
      &options,
      MisfireFallbackMode::Off,
    )
    .expect("transform");
    let lower = cleaned.to_ascii_lowercase();
    assert!(lower.contains("real content"));
    assert!(!lower.contains("script"));
    assert!(!lower.contains("footer"));
  }

  #[test]
  fn a_remembered_page_is_only_reused_for_the_same_input() {
    let html = "<html><body><nav>menu</nav><p>Content</p></body></html>";
    let url = "https://example.com";
    let main = ScrapeOptions::default();
    let full = ScrapeOptions {
      only_main_content: false,
      ..ScrapeOptions::default()
    };
    let mut page = CleanedPage::default();
    let mut clean = |html: &str, options: &ScrapeOptions| {
      let cleaned = page
        .clean(html, url, options, MisfireFallbackMode::Off)
        .expect("transform");
      let fresh = html_transform(html, url, options, MisfireFallbackMode::Off).expect("transform");
      assert_eq!(cleaned, fresh);
      assert_eq!(page.markdown(&cleaned), parse_markdown(&fresh));
    };
    clean(html, &main);
    clean(html, &main);
    clean(html, &full);
    clean("<p>Other</p>", &full);
    clean(html, &main);
  }

  #[test]
  fn keeps_everything_without_only_main_content() {
    let html = "<html><body><header>nav</header><p>Content</p><footer>f</footer></body></html>";
    let options = ScrapeOptions {
      only_main_content: false,
      ..ScrapeOptions::default()
    };
    let cleaned = html_transform(
      html,
      "https://example.com",
      &options,
      MisfireFallbackMode::Off,
    )
    .expect("transform");
    assert!(cleaned.contains("nav"));
    assert!(cleaned.contains("Content"));
    assert!(cleaned.contains("footer"));
  }
}
