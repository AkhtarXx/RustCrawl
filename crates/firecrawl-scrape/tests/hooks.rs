use firecrawl_scrape::{
  hooks::{self, ScrapeHooks},
  internal::{InternalOptions, UploadedFile, UploadedFileKind},
  meta::ScrapeMeta,
  scrape,
};
use firecrawl_types::{Config, Document, ScrapeFailure, ScrapeOptions};
use std::sync::{Arc, Mutex};

struct Observer(Arc<Mutex<Vec<bool>>>);
impl ScrapeHooks for Observer {
  fn before_clean(&self, _meta: &ScrapeMeta, raw: &str) -> Option<String> {
    Some(raw.replace("before cleaning", "after processing"))
  }
  fn finished(&self, _meta: &ScrapeMeta, outcome: Result<&Document, &ScrapeFailure>) {
    self
      .0
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .push(outcome.is_ok());
  }
}

#[tokio::test]
async fn hook_runs_once_on_success_and_reports_upload_errors()
-> Result<(), Box<dyn std::error::Error>> {
  let events = Arc::new(Mutex::new(Vec::new()));
  assert!(hooks::install(Box::new(Observer(events.clone()))).is_ok());
  let config = Config::from_env();
  for valid in [true, false] {
    let file = UploadedFile {
      filename: if valid { "file.html" } else { "file.pdf" }.into(),
      content_type: None,
      kind: if valid {
        UploadedFileKind::Html
      } else {
        UploadedFileKind::Pdf
      },
      data: b"<html><body><main><h1>before cleaning</h1></main></body></html>".to_vec(),
    };
    let opts = InternalOptions {
      is_parse: true,
      uploaded_file: Some(file),
      ..Default::default()
    };
    let result = scrape(
      "test".into(),
      "https://example.org/".into(),
      ScrapeOptions::default(),
      opts,
      &config,
    )
    .await;
    if valid {
      assert!(
        result?
          .markdown
          .unwrap_or_default()
          .contains("after processing")
      );
    } else {
      assert!(result.is_err());
    }
  }
  assert_eq!(
    *events.lock().unwrap_or_else(|e| e.into_inner()),
    vec![true, false]
  );
  Ok(())
}
