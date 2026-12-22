//! The browser rendering service, ported from
//! `apps/playwright-service-ts/api.ts`. The HTTP side lives in the
//! `firecrawl-browser` binary.

use std::collections::BTreeMap;
use std::time::Duration;

use chromiumoxide::Page;
use firecrawl_types::Config;
use firecrawl_types::net::check_target;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::browser::{BrowserPool, PageSettings};
use crate::browser_outputs::{BrowserExtras, BrowserFile, Capture};
use crate::guard_proxy::ProxyRules;
use crate::playwright::{
  DocumentResponse, DocumentWatch, PdfResponseWatch, apply_request_headers, browser_document_pdf,
  captured_pdf, document_body, get_error, wait_for_selector,
};

const DEFAULT_TIMEOUT_MS: u64 = 15_000;

/// `AD_SERVING_DOMAINS`: hosts containing one of these are not contacted.
const AD_SERVING_DOMAINS: &[&str] = &[
  "doubleclick.net",
  "adservice.google.com",
  "googlesyndication.com",
  "googletagservices.com",
  "googletagmanager.com",
  "google-analytics.com",
  "adsystem.com",
  "adservice.com",
  "adnxs.com",
  "ads-twitter.com",
  "facebook.net",
  "fbcdn.net",
  "amazon-adsystem.com",
];

/// What `BLOCK_MEDIA` keeps the page from loading.
const MEDIA_EXTENSIONS: &[&str] = &[
  "png", "jpg", "jpeg", "gif", "svg", "mp3", "mp4", "avi", "flac", "ogg", "wav", "webm",
];

/// The `/scrape` request body, `UrlModel` in api.ts.
#[derive(Debug, Default, Deserialize)]
pub struct BrowserRequest {
  #[serde(flatten)]
  pub extras: BrowserExtras,
  pub screenshot: Option<firecrawl_types::options::Format>,
  pub actions: Option<Vec<firecrawl_types::options::Action>>,
  pub url: Option<String>,
  pub wait_after_load: Option<u64>,
  pub timeout: Option<u64>,
  pub headers: Option<BTreeMap<String, String>>,
  pub check_selector: Option<String>,
  pub viewport: Option<firecrawl_types::options::Viewport>,
  pub color_scheme: Option<firecrawl_types::options::ColorScheme>,
  #[serde(default)]
  pub mobile: bool,
  pub skip_tls_verification: Option<bool>,
}

/// Browser capabilities this service advertises to clients, matching the
/// extended fields its `/scrape` route understands.
pub const BROWSER_CAPABILITIES: &[&str] = &[
  "screenshot",
  "actions",
  "includeFrames",
  "network",
  "dismissOverlays",
  "waitForSelector",
];

fn advertised_capabilities() -> Vec<String> {
  BROWSER_CAPABILITIES
    .iter()
    .map(|capability| (*capability).to_string())
    .collect()
}

/// The `/scrape` response body.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPage {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub network: Option<Vec<firecrawl_types::document::NetworkResponse>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub etag: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub screenshot: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub actions: Option<firecrawl_types::document::ActionsResult>,
  pub content: String,
  pub page_status_code: i32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub content_type: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub content_is_raw_markdown: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub page_error: Option<String>,
  /// A captured file body (base64), for a PDF response the browser could not
  /// render; clients hand it to the PDF engine (`file.content` of the
  /// fire-engine handoff schema).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub file: Option<BrowserFile>,
  /// Response headers of the captured document, carrying the declared
  /// Content-Length for the truncated-handoff check.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub response_headers: Option<BTreeMap<String, String>>,
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub capabilities: Vec<String>,
}

impl BrowserPage {
  /// The answer for a target the network policy refuses.
  fn blocked(url: &str, reason: &str) -> Self {
    Self {
      content: String::new(),
      page_status_code: 403,
      network: None,
      etag: None,
      screenshot: None,
      actions: None,
      content_type: None,
      content_is_raw_markdown: None,
      url: None,
      page_error: Some(format!("Blocked insecure target URL \"{url}\": {reason}")),
      file: None,
      response_headers: None,
      capabilities: advertised_capabilities(),
    }
  }
}

#[derive(Debug)]
pub enum BrowserError {
  /// The caller's fault, with the message to send back.
  BadRequest(&'static str),
  /// The page could not be fetched; the reason is for the log.
  Failed(String),
  /// A requested browser action failed; clients map this to their action
  /// error instead of a generic page failure.
  Action(String),
  Capacity,
  Timeout,
}

impl From<String> for BrowserError {
  fn from(reason: String) -> Self {
    Self::Failed(reason)
  }
}

#[allow(missing_debug_implementations)]
pub struct BrowserService {
  pool: BrowserPool,
  rules: ProxyRules,
  allow_local: bool,
  block_media: bool,
  max_pages: usize,
}

impl BrowserService {
  pub fn new(config: &Config, max_pages: usize, block_media: bool) -> Result<Self, String> {
    Ok(Self {
      pool: BrowserPool::new(
        max_pages,
        config.browser_max_queued_pages,
        config.browser_queue_timeout_ms,
      ),
      rules: ProxyRules::from_config(config, AD_SERVING_DOMAINS)?,
      allow_local: config.allow_local_webhooks,
      block_media,
      max_pages: max_pages.max(1),
    })
  }

  pub fn max_pages(&self) -> usize {
    self.max_pages
  }

  /// The capability names this sidecar advertises on `/health` and `/scrape`.
  pub fn capabilities(&self) -> &'static [&'static str] {
    BROWSER_CAPABILITIES
  }

  pub fn active_pages(&self) -> usize {
    self.max_pages.saturating_sub(self.pool.free_pages())
  }

  /// Checks Chrome without waiting behind customer pages.
  pub async fn check_health(&self) -> Result<(), String> {
    self.pool.check_health(&self.rules).await
  }

  pub async fn shutdown(&self) {
    self.pool.shutdown().await;
  }

  pub async fn scrape(&self, request: &BrowserRequest) -> Result<BrowserPage, BrowserError> {
    let url = request
      .url
      .as_deref()
      .filter(|url| !url.is_empty())
      .ok_or(BrowserError::BadRequest("URL is required"))?;
    let target = Url::parse(url).map_err(|_| BrowserError::BadRequest("Invalid URL"))?;
    if let Err(reason) = check_target(&target, self.allow_local).await {
      return Ok(BrowserPage::blocked(url, &reason));
    }

    let mut blocked_files = vec!["favicon.ico".to_string()];
    if self.block_media {
      blocked_files.extend(
        MEDIA_EXTENSIONS
          .iter()
          .map(|extension| format!("*.{extension}")),
      );
    }
    if request
      .viewport
      .as_ref()
      .is_some_and(|v| !(240..=7680).contains(&v.width) || !(240..=4320).contains(&v.height))
    {
      return Err(BrowserError::BadRequest("Invalid viewport dimensions"));
    }
    if let Some(network) = &request.extras.network {
      network
        .validate()
        .map_err(|_| BrowserError::BadRequest("Invalid network capture"))?;
    }
    let controls = firecrawl_types::ScrapeOptions {
      actions: request.actions.clone(),
      formats: request.screenshot.iter().cloned().collect(),
      ..Default::default()
    };
    controls
      .validate()
      .map_err(|_| BrowserError::BadRequest("Invalid browser controls"))?;
    let settings = PageSettings {
      mobile: request.mobile,
      viewport: request.viewport.clone(),
      color_scheme: request.color_scheme,
      blocked_files,
      skip_tls_verification: request.skip_tls_verification.unwrap_or(false),
    };
    let started = std::time::Instant::now();
    let budget = match request.timeout.unwrap_or(DEFAULT_TIMEOUT_MS) {
      0 => Duration::MAX,
      timeout => {
        Duration::from_millis(timeout.saturating_add(request.wait_after_load.unwrap_or_default()))
      }
    };
    let opened = self
      .pool
      .open(&self.rules, settings, budget)
      .await
      .map_err(|error| match error {
        crate::browser::BrowserOpenError::Capacity => BrowserError::Capacity,
        crate::browser::BrowserOpenError::Failed(reason) => BrowserError::Failed(reason),
      })?;
    let page = &opened.page;
    let load = Box::pin(async {
      apply_request_headers(page, request.headers.as_ref(), request.mobile, &target).await?;
      Box::pin(self.load(page, request, &target)).await
    });
    tokio::time::timeout(budget.saturating_sub(started.elapsed()), load)
      .await
      .map_err(|_| BrowserError::Timeout)?
  }

  /// A PDF captured by the browser is returned as a file handoff for the
  /// client's PDF engine: prefix bytes in `file.content` plus the response
  /// headers that declare the full Content-Length.
  async fn pdf_page(
    page: &Page,
    document: DocumentResponse,
    bytes: Vec<u8>,
    capture: Option<Capture>,
  ) -> BrowserPage {
    use base64::Engine as _;
    let content = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let url = page
      .url()
      .await
      .ok()
      .flatten()
      .filter(|url| !url.is_empty())
      .or_else(|| Some(document.url.clone()));
    BrowserPage {
      network: Capture::finish(capture, page).await,
      content: String::new(),
      page_status_code: document.status,
      etag: document.etag,
      screenshot: None,
      actions: None,
      content_type: document.content_type,
      content_is_raw_markdown: None,
      url,
      page_error: get_error(document.status),
      file: Some(BrowserFile {
        content: Some(content),
        gcs_uri: None,
      }),
      response_headers: Some(document.headers),
      capabilities: advertised_capabilities(),
    }
  }

  /// `scrapePage`: navigate, wait, read.
  async fn load(
    &self,
    page: &Page,
    request: &BrowserRequest,
    target: &Url,
  ) -> Result<BrowserPage, BrowserError> {
    // Zero switches the limit off, as it does in Playwright.
    let timeout = match request.timeout.unwrap_or(DEFAULT_TIMEOUT_MS) {
      0 => Duration::MAX,
      timeout => Duration::from_millis(timeout),
    };
    let capture = Capture::start(page, &request.extras, self.allow_local).await?;
    let watch = DocumentWatch::start(page).await;
    let pdf_watch = PdfResponseWatch::start(page).await;
    match tokio::time::timeout(timeout, page.goto(target.as_str())).await {
      Ok(Ok(_)) => {}
      Ok(Err(error)) => {
        if let Some((bytes, document)) =
          captured_pdf(page, &pdf_watch, Some(Duration::from_millis(250))).await
        {
          return Ok(Self::pdf_page(page, document, bytes, capture).await);
        }
        return match watch.refused_url(self.allow_local).await {
          Some((url, _)) => Ok(BrowserPage::blocked(
            &url,
            "navigation to private/internal resource is not allowed",
          )),
          None => Err(BrowserError::Failed(error.to_string())),
        };
      }
      Err(_) => return Err(BrowserError::Timeout),
    }
    // Chrome can render a PDF with its built-in viewer (an HTML document), so
    // check the network-level PDF response before reading the rendered DOM.
    if let Some((bytes, document)) = captured_pdf(page, &pdf_watch, None).await {
      return Ok(Self::pdf_page(page, document, bytes, capture).await);
    }
    let (request_id, document) = watch
      .response()
      .await
      .ok_or_else(|| BrowserError::Failed("No response received".to_string()))?;

    if let Some(bytes) = Box::pin(browser_document_pdf(
      page,
      &request_id,
      document.content_type.as_deref(),
    ))
    .await
    {
      return Ok(Self::pdf_page(page, document, bytes, capture).await);
    }

    if let Some(wait) = request.wait_after_load.filter(|wait| *wait > 0) {
      tokio::time::sleep(Duration::from_millis(wait)).await;
    }
    if let Some(selector) = request
      .check_selector
      .as_deref()
      .filter(|selector| !selector.is_empty())
    {
      wait_for_selector(page, selector, timeout).await?;
    }

    request.extras.prepare(page).await?;
    let actions = crate::playwright::execute_actions(page, request.actions.as_deref(), timeout)
      .await
      .map_err(|e| BrowserError::Action(e.to_string()))?;
    let screenshot =
      crate::playwright::capture_format_screenshot(page, request.screenshot.as_ref())
        .await
        .map_err(|e| BrowserError::Failed(e.to_string()))?;
    // JSON and text come back as the server sent them, not as the document
    // Chrome builds to display them.
    let content_is_raw_markdown =
      crate::transformers::is_markdown_content_type(document.content_type.as_deref());
    let is_raw = content_is_raw_markdown
      || document
        .content_type
        .as_deref()
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"));
    let (content, url) = if is_raw {
      (document_body(page, request_id).await?, Some(document.url))
    } else {
      let content = request.extras.content(page).await?;
      (content, page.url().await.ok().flatten())
    };
    Ok(BrowserPage {
      network: Capture::finish(capture, page).await,
      content,
      page_status_code: document.status,
      etag: document.etag,
      actions,
      screenshot,
      content_type: document.content_type,
      content_is_raw_markdown: content_is_raw_markdown.then_some(true),
      url,
      page_error: get_error(document.status),
      file: None,
      response_headers: None,
      capabilities: advertised_capabilities(),
    })
  }
}

#[cfg(test)]
mod tests {
  #![allow(clippy::unwrap_used)]

  use super::*;

  fn service() -> BrowserService {
    let config = Config {
      allow_local_webhooks: false,
      proxy_server: None,
      ..Config::from_env()
    };
    BrowserService::new(&config, 2, false).unwrap()
  }

  fn request(url: &str) -> BrowserRequest {
    BrowserRequest {
      url: Some(url.to_string()),
      ..BrowserRequest::default()
    }
  }

  #[tokio::test]
  async fn bad_urls_are_the_callers_fault() {
    let service = service();
    for (url, message) in [("", "URL is required"), ("nonsense", "Invalid URL")] {
      let result = service.scrape(&request(url)).await;
      assert!(matches!(result, Err(BrowserError::BadRequest(text)) if text == message));
    }
  }

  #[tokio::test]
  async fn private_targets_answer_403_without_a_browser() {
    let page = service()
      .scrape(&request("http://127.0.0.1/"))
      .await
      .unwrap();
    let json = serde_json::to_value(page).unwrap();
    assert_eq!(json.get("pageStatusCode"), Some(&serde_json::json!(403)));
    assert_eq!(json.get("content"), Some(&serde_json::json!("")));
    assert!(json.get("url").is_none());
  }

  #[test]
  fn pdf_file_handoff_serializes_like_the_browser_schema() {
    let page = BrowserPage {
      network: None,
      etag: None,
      screenshot: None,
      actions: None,
      content: String::new(),
      page_status_code: 200,
      content_type: Some("application/pdf".to_string()),
      content_is_raw_markdown: None,
      url: Some("http://127.0.0.1/doc.pdf".to_string()),
      page_error: None,
      file: Some(BrowserFile {
        content: Some("JVBERi0xLjQ=".to_string()),
        gcs_uri: None,
      }),
      response_headers: Some(BTreeMap::from([(
        "Content-Length".to_string(),
        "1000".to_string(),
      )])),
      capabilities: advertised_capabilities(),
    };
    let json = serde_json::to_value(page).unwrap();
    assert_eq!(json["file"]["content"], "JVBERi0xLjQ=");
    assert_eq!(json["responseHeaders"]["Content-Length"], "1000");
    assert_eq!(json["pageStatusCode"], 200);
    assert_eq!(json["content"], "");
  }

  #[test]
  fn service_advertises_its_extended_browser_capabilities() {
    let service = service();
    assert_eq!(service.capabilities(), BROWSER_CAPABILITIES);
    assert!(service.capabilities().contains(&"screenshot"));
    assert!(service.capabilities().contains(&"actions"));
    assert!(service.capabilities().contains(&"includeFrames"));
    assert!(service.capabilities().contains(&"network"));
    let page = BrowserPage::blocked("http://127.0.0.1/", "private");
    let json = serde_json::to_value(page).unwrap();
    let capabilities = json
      .get("capabilities")
      .and_then(|value| value.as_array())
      .expect("capabilities array");
    assert_eq!(capabilities.len(), BROWSER_CAPABILITIES.len());
    assert!(capabilities.contains(&serde_json::json!("actions")));
  }
}
