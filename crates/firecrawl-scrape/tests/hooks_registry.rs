//! Registry semantics for the process-wide scrape hooks: `install` is
//! one-shot, while `replace` and `clear` are the explicit reconfiguration
//! paths.

use firecrawl_scrape::{
  hooks::{self, ScrapeHooks},
  internal::{InternalOptions, UploadedFile, UploadedFileKind},
  meta::ScrapeMeta,
  scrape,
};
use firecrawl_types::{Config, ScrapeOptions};

struct Rewrite {
  from: &'static str,
  to: &'static str,
}

impl ScrapeHooks for Rewrite {
  fn before_clean(&self, _meta: &ScrapeMeta, raw: &str) -> Option<String> {
    Some(raw.replace(self.from, self.to))
  }
}

async fn scrape_markdown(
  marker: &str,
  config: &Config,
) -> Result<String, Box<dyn std::error::Error>> {
  let file = UploadedFile {
    filename: "file.html".into(),
    content_type: None,
    kind: UploadedFileKind::Html,
    data: format!("<html><body><main><h1>{marker}</h1></main></body></html>").into_bytes(),
  };
  let document = scrape(
    "hooks-registry".into(),
    "https://example.org/".into(),
    ScrapeOptions::default(),
    InternalOptions {
      is_parse: true,
      uploaded_file: Some(file),
      ..Default::default()
    },
    config,
  )
  .await?;
  Ok(document.markdown.unwrap_or_default())
}

#[tokio::test]
async fn install_is_one_shot_and_replace_clear_reconfigure()
-> Result<(), Box<dyn std::error::Error>> {
  hooks::clear();
  let config = Config::from_env();

  // First install succeeds and takes effect.
  assert!(
    hooks::install(Box::new(Rewrite {
      from: "before cleaning",
      to: "first-hook"
    }))
    .is_ok()
  );
  assert!(
    scrape_markdown("before cleaning", &config)
      .await?
      .contains("first-hook")
  );

  // A second install fails, hands the rejected hooks back, and leaves the
  // first hook set installed.
  let rejected = hooks::install(Box::new(Rewrite {
    from: "before cleaning",
    to: "second-hook",
  }));
  assert!(rejected.is_err());
  drop(rejected);
  let markdown = scrape_markdown("before cleaning", &config).await?;
  assert!(markdown.contains("first-hook"));
  assert!(!markdown.contains("second-hook"));

  // `replace` intentionally swaps the process-wide hook set.
  hooks::replace(std::sync::Arc::new(Rewrite {
    from: "before cleaning",
    to: "replacement-hook",
  }));
  assert!(
    scrape_markdown("before cleaning", &config)
      .await?
      .contains("replacement-hook")
  );

  // `clear` removes hooks; a later `install` succeeds again.
  hooks::clear();
  assert!(
    scrape_markdown("before cleaning", &config)
      .await?
      .contains("before cleaning")
  );
  assert!(
    hooks::install(Box::new(Rewrite {
      from: "before cleaning",
      to: "third-hook"
    }))
    .is_ok()
  );
  assert!(
    scrape_markdown("before cleaning", &config)
      .await?
      .contains("third-hook")
  );

  hooks::clear();
  Ok(())
}
