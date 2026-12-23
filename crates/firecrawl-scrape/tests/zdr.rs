#![allow(clippy::expect_used)]

//! Public-entry verification for zero-data-retention plumbing: the job's
//! `zero_data_retention` flag reaches the transformers and blocks
//! `enrich: ["file"]` file hosting with the ZDR warning on both the URL scrape
//! and uploaded-file parse paths.

use std::sync::Arc;

use firecrawl_scrape::engine_registry::{self, AttemptContext, ContributedEngine, EngineFuture};
use firecrawl_scrape::hooks;
use firecrawl_scrape::internal::{InternalOptions, UploadedFile, UploadedFileKind};
use firecrawl_scrape::meta::{FeatureFlag, ScrapeMeta};
use firecrawl_scrape::{EngineScrapeResult, scrape};
use firecrawl_types::Config;
use firecrawl_types::options::ScrapeOptions;

const IMAGE_FILE_ZDR_WARNING: &str = "Image file hosting (enrich: 'file') is disabled under zero data retention or restricted scrape modes.";
const IMAGE_FILE_UNCONFIGURED_WARNING: &str =
  "Image file hosting (enrich: 'file') is not configured on this instance.";

fn config() -> Config {
  let mut config = Config::from_env();
  config.playwright_microservice_url = None;
  config.image_ocr_enabled = false;
  config.wikipedia_enterprise_username = None;
  config.wikipedia_enterprise_password = None;
  config.forced_engine_domains = None;
  config.scrapeurl_engine_waterfall_delay_ms = 0;
  config.ollama_base_url = None;
  config.model_name = None;
  config.openai_api_key = None;
  config.openai_base_url = None;
  config
}

fn image_options() -> ScrapeOptions {
  serde_json::from_value(serde_json::json!({
    "onlyMainContent": false,
    "formats": [{"type": "images", "enrich": ["file"]}]
  }))
  .expect("options")
}

fn scrape_fn<F>(f: F) -> engine_registry::EngineScrapeFn
where
  F: for<'a> Fn(&'a ScrapeMeta, &'a AttemptContext) -> EngineFuture<'a> + Send + Sync + 'static,
{
  Arc::new(f)
}

#[tokio::test]
async fn public_scrape_and_parse_upload_honor_zero_data_retention_for_image_files() {
  engine_registry::clear();
  hooks::clear();
  engine_registry::register(ContributedEngine::new(
    "custom;zdr-html",
    100,
    Vec::<FeatureFlag>::new(),
    scrape_fn(|meta, _attempt| {
      let result = EngineScrapeResult {
        url: meta.url.clone(),
        html: r#"<html><body><main><img src="https://example.com/pic.png" alt="Pic"></main></body></html>"#
          .to_string(),
        status_code: 200,
        ..EngineScrapeResult::default()
      };
      Box::pin(async move { Ok(result) })
    }),
  ));
  let config = config();

  // URL scrape under ZDR: no fileUrl, ZDR warning only.
  let document = scrape(
    "zdr-url".to_string(),
    "https://example.com/page".to_string(),
    image_options(),
    InternalOptions {
      team_id: "bypass".to_string(),
      zero_data_retention: true,
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("zdr scrape");
  let details = document.image_details.clone().unwrap_or_default();
  assert_eq!(details.len(), 1);
  assert_eq!(
    details[0]["url"],
    serde_json::json!("https://example.com/pic.png")
  );
  assert_eq!(details[0]["alt"], serde_json::json!("Pic"));
  assert!(details[0].get("fileUrl").is_none());
  let warning = document.warning.clone().unwrap_or_default();
  assert!(warning.contains(IMAGE_FILE_ZDR_WARNING), "{warning}");
  assert!(
    !warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING),
    "{warning}"
  );

  // Uploaded-file parse path under ZDR behaves the same.
  let uploaded = scrape(
    "zdr-parse".to_string(),
    "https://parse.firecrawl.dev/uploads/page.html".to_string(),
    image_options(),
    InternalOptions {
      team_id: "bypass".to_string(),
      is_parse: true,
      zero_data_retention: true,
      unnormalized_source_url: Some("page.html".to_string()),
      uploaded_file: Some(UploadedFile {
        filename: "page.html".to_string(),
        content_type: Some("text/html; charset=utf-8".to_string()),
        kind: UploadedFileKind::Html,
        data: br#"<html><body><main><img src="https://example.com/uploaded.png" alt="Uploaded"></main></body></html>"#.to_vec(),
      }),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("zdr parse upload");
  let details = uploaded.image_details.clone().unwrap_or_default();
  assert_eq!(details.len(), 1);
  assert_eq!(
    details[0]["url"],
    serde_json::json!("https://example.com/uploaded.png")
  );
  assert_eq!(details[0]["alt"], serde_json::json!("Uploaded"));
  assert!(details[0].get("fileUrl").is_none());
  let warning = uploaded.warning.clone().unwrap_or_default();
  assert!(warning.contains(IMAGE_FILE_ZDR_WARNING), "{warning}");
  assert!(
    !warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING),
    "{warning}"
  );

  // Control without ZDR: unconfigured warning, still no fileUrl (no host).
  let plain = scrape(
    "plain-url".to_string(),
    "https://example.com/page".to_string(),
    image_options(),
    InternalOptions {
      team_id: "bypass".to_string(),
      ..InternalOptions::default()
    },
    &config,
  )
  .await
  .expect("plain scrape");
  let warning = plain.warning.clone().unwrap_or_default();
  assert!(
    warning.contains(IMAGE_FILE_UNCONFIGURED_WARNING),
    "{warning}"
  );
  assert!(!warning.contains(IMAGE_FILE_ZDR_WARNING), "{warning}");

  engine_registry::clear();
  hooks::clear();
}
