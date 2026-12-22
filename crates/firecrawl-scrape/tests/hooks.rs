use firecrawl_scrape::{
  hooks::{self, HookFuture, ScrapeHooks},
  internal::{InternalOptions, UploadedFile, UploadedFileKind},
  meta::ScrapeMeta,
  scrape,
};
use firecrawl_types::{Config, Document, ScrapeFailure, ScrapeOptions};
use std::sync::{Arc, Mutex};

struct Observer(Arc<Mutex<Vec<bool>>>);
impl ScrapeHooks for Observer {
  fn before_clean_async<'a>(
    &'a self,
    _meta: &'a ScrapeMeta,
    raw: &'a str,
  ) -> HookFuture<'a, Option<String>> {
    Box::pin(async move {
      if raw.contains("stalled transform") {
        return std::future::pending().await;
      }
      tokio::task::yield_now().await;
      Some(raw.replace("before cleaning", "after processing"))
    })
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
  for (valid, html, marker) in [
    (true, "before cleaning", Some("after processing")),
    (true, "stalled transform", Some("stalled transform")),
    (false, "invalid PDF", None),
  ] {
    let file = UploadedFile {
      filename: if valid { "file.html" } else { "file.pdf" }.into(),
      content_type: None,
      kind: if valid {
        UploadedFileKind::Html
      } else {
        UploadedFileKind::Pdf
      },
      data: format!("<html><body><main><h1>{html}</h1></main></body></html>").into_bytes(),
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
    if let Some(marker) = marker {
      assert!(result?.markdown.unwrap_or_default().contains(marker));
    } else {
      assert!(result.is_err());
    }
  }
  assert_eq!(
    *events.lock().unwrap_or_else(|e| e.into_inner()),
    vec![true, true, false]
  );
  Ok(())
}
