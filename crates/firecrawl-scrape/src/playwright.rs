//! The browser engine, ported from
//! `apps/api/src/scraper/scrapeURL/engines/playwright/index.ts`.
//!
//! Two implementations serve the engine, selected the way the original picks
//! deployments:
//!
//! * When `PLAYWRIGHT_MICROSERVICE_URL` is configured, the browser lives in
//!   a separate Playwright microservice (`apps/playwright-service-ts`) and
//!   this engine is its HTTP client. The request body follows the service's
//!   `UrlModel` (snake_case keys, `timeout`/`headers` omitted when unset),
//!   and the response follows the original engine's zod schema
//!   (`content`/`pageStatusCode`/`pageError?`/`contentType?`/`url?`).
//! * Otherwise, when a local Chrome/Chromium is discoverable, the engine
//!   drives it directly over CDP (`chromiumoxide`), porting Firecrawl's own
//!   built-in browser engine from `apps/local/src/browser.rs` (headless
//!   launch in a throwaway profile, no downloads) plus the navigation,
//!   `waitAfterLoad`, header, cookie and status handling of the TypeScript
//!   service's `/scrape` handler in `apps/playwright-service-ts/api.ts`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chromiumoxide::cdp::browser_protocol::dom::GetDocumentParams;
use chromiumoxide::cdp::browser_protocol::fetch::{
  ContinueRequestParams as FetchContinueRequestParams,
  ContinueResponseParams as FetchContinueResponseParams, EnableParams as FetchEnableParams,
  EventRequestPaused as EventFetchRequestPaused,
  GetResponseBodyParams as FetchGetResponseBodyParams, RequestPattern as FetchRequestPattern,
  RequestStage as FetchRequestStage,
};
use chromiumoxide::cdp::browser_protocol::input::{DispatchKeyEventParams, DispatchKeyEventType};
use chromiumoxide::cdp::browser_protocol::network::{
  CookieParam, EventRequestWillBeSent, EventResponseReceived, GetResponseBodyParams, Headers,
  RequestId, ResourceType, Response as NetworkResponse, SetCookiesParams,
  SetExtraHttpHeadersParams,
};
use chromiumoxide::cdp::browser_protocol::page::{
  CaptureScreenshotFormat, FrameId, FrameTree, GetFrameTreeParams, PrintToPdfParams,
  Viewport as CaptureViewport,
};
use chromiumoxide::cdp::browser_protocol::target::{
  AttachToTargetParams, EventReceivedMessageFromTarget, GetTargetsParams,
};
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
use chromiumoxide::keys::get_key_definition;
use chromiumoxide::page::ScreenshotParams;
use firecrawl_types::net::{check_target, check_url_target, redact_url};
use futures::StreamExt;

use base64::Engine as _;
use firecrawl_types::document::{ActionsResult, JavaScriptReturn, ScrapeActionContent};
use firecrawl_types::options::{Action, PdfFormat, ScrollDirection, Viewport};
use firecrawl_types::{Config, ProxyUsed, ScrapeFailure};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use url::Url;

use crate::EngineScrapeResult;
use crate::browser::{BrowserPool, PageSettings};
use crate::browser_outputs::{BrowserExtras, BrowserFile, Capture};
use crate::guard_proxy::ProxyRules;
use crate::meta::{FeatureFlag, ScrapeMeta};

/// Request body for the microservice's `/scrape` route, from `UrlModel` in
/// `apps/playwright-service-ts/api.ts`.
#[derive(Debug, Serialize)]
struct PlaywrightScrapeRequest<'a> {
  #[serde(flatten)]
  extras: BrowserExtras,
  url: &'a str,
  wait_after_load: u64,
  #[serde(skip_serializing_if = "Option::is_none")]
  screenshot: Option<&'a firecrawl_types::options::Format>,
  #[serde(skip_serializing_if = "Option::is_none")]
  actions: Option<&'a [Action]>,
  #[serde(skip_serializing_if = "Option::is_none")]
  check_selector: Option<&'a str>,
  #[serde(skip_serializing_if = "Option::is_none")]
  viewport: Option<&'a Viewport>,
  #[serde(skip_serializing_if = "Option::is_none")]
  color_scheme: Option<firecrawl_types::options::ColorScheme>,
  mobile: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  timeout: Option<u64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  headers: Option<&'a BTreeMap<String, String>>,
  skip_tls_verification: bool,
}

/// Response schema, from the original engine's zod object. `pageStatusCode`
/// is required; the rest are optional (older service builds omit them).
#[derive(Debug, Deserialize)]
struct PlaywrightScrapeResponse {
  network: Option<Vec<firecrawl_types::document::NetworkResponse>>,
  screenshot: Option<String>,
  actions: Option<ActionsResult>,
  etag: Option<String>,
  content: String,
  #[serde(rename = "pageStatusCode")]
  page_status_code: i32,
  #[serde(rename = "pageError", default)]
  page_error: Option<String>,
  #[serde(rename = "contentType", default)]
  content_type: Option<String>,
  #[serde(rename = "contentIsRawMarkdown", default)]
  content_is_raw_markdown: bool,
  #[serde(default)]
  url: Option<String>,
  /// Capability names advertised by extended browser sidecars. Absent for
  /// the upstream TypeScript playwright-service.
  #[serde(default)]
  capabilities: Option<Vec<String>>,
  /// A file captured by the browser (`SpecialtyHandoffResponse.file` in
  /// `specialtyHandler.ts`), used for the PDF prefetch handoff.
  #[serde(default)]
  file: Option<BrowserFile>,
  /// Response headers the browser saw for the captured document
  /// (`SpecialtyHandoffResponse.responseHeaders`); carries the declared
  /// Content-Length of an inline file handoff.
  #[serde(rename = "responseHeaders", default)]
  response_headers: Option<BTreeMap<String, String>>,
  #[serde(rename = "usedMobileProxy", default)]
  used_mobile_proxy: Option<bool>,
}

/// Capabilities a browser sidecar advertises on `/health` and `/scrape`.
///
/// The upstream TypeScript `playwright-service-ts` only understands `url`,
/// `wait_after_load`, `timeout`, `headers`, `check_selector` and
/// `skip_tls_verification`, so a sidecar without an advertisement is treated
/// as base. The bundled Rust browser service advertises the extended set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SidecarCapabilities {
  pub screenshot: bool,
  pub actions: bool,
  pub include_frames: bool,
  pub network: bool,
  pub dismiss_overlays: bool,
  pub wait_for_selector: bool,
}

impl SidecarCapabilities {
  /// Upstream `playwright-service-ts` capabilities.
  pub const fn base() -> Self {
    Self {
      screenshot: false,
      actions: false,
      include_frames: false,
      network: false,
      dismiss_overlays: false,
      wait_for_selector: true,
    }
  }

  /// The bundled Rust browser service capabilities.
  pub const fn extended() -> Self {
    Self {
      screenshot: true,
      actions: true,
      include_frames: true,
      network: true,
      dismiss_overlays: true,
      wait_for_selector: true,
    }
  }

  pub fn from_names(names: &[String]) -> Self {
    let mut capabilities = Self::base();
    for name in names {
      match name.as_str() {
        "screenshot" => capabilities.screenshot = true,
        "actions" => capabilities.actions = true,
        "includeFrames" => capabilities.include_frames = true,
        "network" => capabilities.network = true,
        "dismissOverlays" => capabilities.dismiss_overlays = true,
        "waitForSelector" => capabilities.wait_for_selector = true,
        _ => {}
      }
    }
    capabilities
  }
}

const DEFAULT_SIDECAR_URL: &str = "http://playwright-service:3000/scrape";
const CAPABILITY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Capability health responses are tiny JSON documents.
const SIDECAR_HEALTH_MAX_BYTES: usize = 64 * 1024;
/// Upper bound on a `/scrape` sidecar response (HTML plus optional base64
/// screenshot). Keeps a misbehaving sidecar from exhausting process memory.
const SIDECAR_SCRAPE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Reads a sidecar HTTP body while enforcing a byte cap.
async fn read_sidecar_body(
  mut response: reqwest::Response,
  limit: usize,
) -> Result<String, String> {
  if let Some(length) = response.content_length()
    && length > limit as u64
  {
    return Err(format!(
      "Playwright microservice response exceeded {limit} bytes"
    ));
  }
  let mut buffer: Vec<u8> = Vec::new();
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|error| format!("Playwright microservice body read failed: {error}"))?
  {
    if buffer.len().saturating_add(chunk.len()) > limit {
      return Err(format!(
        "Playwright microservice response exceeded {limit} bytes"
      ));
    }
    buffer.extend_from_slice(&chunk);
  }
  Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// Bounded, single-line sidecar text for debug logging only; never returned
/// to API callers.
fn sidecar_log_excerpt(text: &str, limit: usize) -> String {
  let cleaned: String = text
    .chars()
    .map(|character| {
      if character.is_control() {
        ' '
      } else {
        character
      }
    })
    .collect();
  cleaned.chars().take(limit).collect()
}

fn sidecar_capabilities_cache() -> &'static Mutex<HashMap<String, SidecarCapabilities>> {
  static CACHE: OnceLock<Mutex<HashMap<String, SidecarCapabilities>>> = OnceLock::new();
  CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_sidecar_capabilities(url: &str) -> Option<SidecarCapabilities> {
  sidecar_capabilities_cache()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .get(url)
    .copied()
}

fn remember_sidecar_capabilities(url: &str, capabilities: SidecarCapabilities) {
  sidecar_capabilities_cache()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .insert(url.to_string(), capabilities);
}

/// What to assume when a sidecar cannot be probed: the bundled Compose
/// endpoint and `RUSTCRAWL_BROWSER_EXTENSIONS=true` opt into the extended Rust
/// browser service, everything else follows the upstream base service.
fn default_sidecar_capabilities(url: &str) -> SidecarCapabilities {
  let extensions_enabled =
    std::env::var("RUSTCRAWL_BROWSER_EXTENSIONS").is_ok_and(|value| value == "true");
  if url == DEFAULT_SIDECAR_URL || extensions_enabled {
    SidecarCapabilities::extended()
  } else {
    SidecarCapabilities::base()
  }
}

/// Derive the `/health` URL from a `/scrape` microservice URL.
fn sidecar_health_url(microservice_url: &str) -> Option<String> {
  let mut url = Url::parse(microservice_url).ok()?;
  let path = url.path().trim_end_matches('/');
  let prefix = path.strip_suffix("/scrape")?;
  url.set_path(&format!("{prefix}/health"));
  url.set_query(None);
  Some(url.to_string())
}

fn capabilities_from_health(payload: &serde_json::Value) -> SidecarCapabilities {
  match payload.get("capabilities") {
    Some(serde_json::Value::Array(items)) => {
      let names: Vec<String> = items
        .iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect();
      SidecarCapabilities::from_names(&names)
    }
    // A health response without a capability advertisement is the upstream
    // TypeScript service (or an older build): base capabilities only.
    _ => SidecarCapabilities::base(),
  }
}

async fn probe_sidecar_capabilities(
  client: &reqwest::Client,
  microservice_url: &str,
) -> SidecarCapabilities {
  let fallback = default_sidecar_capabilities(microservice_url);
  let Some(health_url) = sidecar_health_url(microservice_url) else {
    return fallback;
  };
  let response = match client
    .get(&health_url)
    .timeout(CAPABILITY_PROBE_TIMEOUT)
    .send()
    .await
  {
    Ok(response) => response,
    Err(_) => return fallback,
  };
  if !response.status().is_success() {
    return fallback;
  }
  let body = match read_sidecar_body(response, SIDECAR_HEALTH_MAX_BYTES).await {
    Ok(body) => body,
    Err(error) => {
      tracing::debug!(%error, "Browser sidecar health probe body was rejected");
      return fallback;
    }
  };
  match serde_json::from_str::<serde_json::Value>(&body) {
    Ok(payload) => capabilities_from_health(&payload),
    Err(_) => fallback,
  }
}

/// Negotiate capabilities once per sidecar URL. The result is cached for the
/// process and refreshed from `/scrape` responses when they advertise
/// capabilities.
async fn negotiate_sidecar_capabilities(
  client: &reqwest::Client,
  microservice_url: &str,
) -> SidecarCapabilities {
  if let Some(cached) = cached_sidecar_capabilities(microservice_url) {
    return cached;
  }
  let capabilities = probe_sidecar_capabilities(client, microservice_url).await;
  remember_sidecar_capabilities(microservice_url, capabilities);
  capabilities
}

/// Return the failure for the first requested browser feature the negotiated
/// sidecar cannot serve. Actions get their dedicated error; other rendering
/// capabilities make the engine decline so the waterfall can pick another.
fn unsupported_capability(
  options: &firecrawl_types::ScrapeOptions,
  capabilities: SidecarCapabilities,
  sidecar_url: &str,
) -> Option<ScrapeFailure> {
  let has_actions = options
    .actions
    .as_ref()
    .is_some_and(|actions| !actions.is_empty());
  if has_actions && !capabilities.actions {
    return Some(ScrapeFailure::ActionsNotSupported {
      message: format!(
        "Actions are not supported by the browser sidecar at {}. Use a sidecar that advertises the actions capability.",
        redact_url(sidecar_url)
      ),
    });
  }
  if options.has_format("screenshot") && !capabilities.screenshot {
    return Some(ScrapeFailure::EngineUnsuccessful {
      engine: "playwright".to_string(),
    });
  }
  if matches!(
    options.include_frames,
    Some(firecrawl_types::options::IncludeFrames::Flag(true))
      | Some(firecrawl_types::options::IncludeFrames::Auto(_))
  ) && !capabilities.include_frames
  {
    return Some(ScrapeFailure::EngineUnsuccessful {
      engine: "playwright".to_string(),
    });
  }
  if options.has_format("network") && !capabilities.network {
    return Some(ScrapeFailure::EngineUnsuccessful {
      engine: "playwright".to_string(),
    });
  }
  if (options.dismiss_cookies == Some(true) || options.dismiss_popups == Some(true))
    && !capabilities.dismiss_overlays
  {
    return Some(ScrapeFailure::EngineUnsuccessful {
      engine: "playwright".to_string(),
    });
  }
  if options.wait_for.selector().is_some() && !capabilities.wait_for_selector {
    return Some(ScrapeFailure::EngineUnsuccessful {
      engine: "playwright".to_string(),
    });
  }
  None
}

/// `scrapeURLWithPlaywright`: the microservice HTTP client when configured,
/// otherwise the built-in CDP engine when a local Chrome was discovered.
pub async fn scrape_url_with_playwright(
  meta: &ScrapeMeta,
  config: &Config,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  // The meta-level endpoint (set via `ScrapeMeta::with_config`) wins; the
  // deployment config is the fallback for metas built without it.
  let microservice_url = meta
    .playwright_url
    .as_deref()
    .or(config.playwright_microservice_url.as_deref());
  if let Some(microservice_url) = microservice_url {
    return scrape_url_with_microservice(meta, microservice_url).await;
  }
  // `local_browser` is decided by `ScrapeMeta::with_config`, never probed
  // here, so metas built without deployment config fail deterministically
  // like the original's unconfigured-engine error.
  if meta.local_browser {
    return scrape_url_with_local_browser(meta, config).await;
  }
  Err(ScrapeFailure::Unknown {
    inner: "PLAYWRIGHT_MICROSERVICE_URL is not configured and no local Chrome/Chromium installation was found".to_string(),
  })
}

/// The HTTP client of `apps/playwright-service-ts`, kept unchanged when the
/// microservice deployment is configured.
async fn scrape_url_with_microservice(
  meta: &ScrapeMeta,
  microservice_url: &str,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  let body = PlaywrightScrapeRequest {
    url: meta.rewritten_url_or_url(),
    extras: BrowserExtras::from(&meta.options),
    wait_after_load: meta.options.wait_for.millis(),
    actions: meta.options.actions.as_deref(),
    screenshot: meta.options.format_of_type("screenshot"),
    check_selector: meta.options.wait_for.selector(),
    viewport: meta.options.viewport.as_ref(),
    color_scheme: meta.options.color_scheme,
    mobile: meta.options.mobile,
    timeout: meta.options.timeout,
    headers: meta.options.headers.as_ref(),
    skip_tls_verification: meta.options.skip_tls_verification,
  };

  // The service address is deployment config and usually private, so it
  // bypasses the guard; the service guards the target itself.
  static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
  let client = CLIENT.get_or_init(reqwest::Client::new);
  // Negotiate once per sidecar: probe `/health` for advertised capabilities,
  // falling back to the deployment defaults when the sidecar cannot answer.
  let mut capabilities = negotiate_sidecar_capabilities(client, microservice_url).await;
  if let Some(failure) = unsupported_capability(&meta.options, capabilities, microservice_url) {
    return Err(failure);
  }
  let has_actions = meta
    .options
    .actions
    .as_ref()
    .is_some_and(|actions| !actions.is_empty());
  let mut request = client.post(microservice_url).json(&body);
  if let Some(timeout) = meta.options.timeout {
    request = request.timeout(Duration::from_millis(timeout));
  }

  let response = request.send().await.map_err(|error| {
    if error.is_timeout() {
      ScrapeFailure::Timeout { processing: None }
    } else if error.is_connect() {
      ScrapeFailure::UpstreamConnection
    } else {
      tracing::warn!(
        url = %redact_url(microservice_url),
        %error,
        "Playwright microservice request failed"
      );
      ScrapeFailure::Unknown {
        inner: "Playwright microservice request failed".to_string(),
      }
    }
  })?;

  let status = response.status();
  if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
    || status == reqwest::StatusCode::TOO_MANY_REQUESTS
  {
    return Err(ScrapeFailure::CapacityExceeded);
  }
  if status == reqwest::StatusCode::GATEWAY_TIMEOUT {
    return Err(ScrapeFailure::Timeout { processing: None });
  }
  let payload = read_sidecar_body(response, SIDECAR_SCRAPE_MAX_BYTES)
    .await
    .map_err(|error| {
      tracing::warn!(
        url = %redact_url(microservice_url),
        %error,
        "Playwright microservice response failed"
      );
      ScrapeFailure::Unknown {
        inner: "Playwright microservice response failed".to_string(),
      }
    })?;

  // `robustFetch` throws on failure statuses and malformed JSON; both are
  // unexpected engine errors the waterfall logs and moves on from. A failed
  // request that asked for actions is surfaced as the action error. Sidecar
  // bodies are only logged (bounded) and never echoed to API callers.
  if !status.is_success() {
    if has_actions {
      return Err(ScrapeFailure::Action {
        error_code: "BROWSER_ACTION_FAILED".to_string(),
      });
    }
    tracing::warn!(
      url = %redact_url(microservice_url),
      status = status.as_u16(),
      body_bytes = payload.len(),
      body = %sidecar_log_excerpt(&payload, 512),
      "Playwright microservice returned a failure status"
    );
    return Err(ScrapeFailure::Unknown {
      inner: format!("Playwright microservice sent failure status {status}"),
    });
  }
  let parsed: PlaywrightScrapeResponse = serde_json::from_str(&payload).map_err(|error| {
    tracing::warn!(
      url = %redact_url(microservice_url),
      %error,
      "Playwright microservice response did not match the expected schema"
    );
    ScrapeFailure::Unknown {
      inner: "Playwright microservice response does not match the expected schema".to_string(),
    }
  })?;

  // Refresh the negotiated capabilities from the response: an explicit
  // advertisement wins; otherwise any extended output the sidecar returned
  // proves it supports that feature.
  if let Some(advertised) = parsed.capabilities.as_deref() {
    capabilities = SidecarCapabilities::from_names(advertised);
  } else {
    if parsed.screenshot.is_some() {
      capabilities.screenshot = true;
    }
    if parsed.actions.is_some() {
      capabilities.actions = true;
    }
    if parsed.network.is_some() {
      capabilities.network = true;
    }
  }
  remember_sidecar_capabilities(microservice_url, capabilities);
  if let Some(failure) = unsupported_capability(&meta.options, capabilities, microservice_url) {
    return Err(failure);
  }
  // A browser that captured a PDF (sidecar `file.content` or an inline PDF
  // body) hands the bytes to the PDF engine, like the fire-engine handoff of
  // `specialtyHandler.ts`. The PDF engine runs `complete_truncated_handoff`
  // on the captured prefix and extracts the recovered file.
  if let Some(bytes) = crate::pdf_handoff::browser_pdf_body(
    parsed.file.as_ref(),
    &parsed.content,
    parsed.content_type.as_deref(),
  ) {
    let prefetch = crate::pdf_handoff::browser_prefetch(
      meta,
      crate::pdf_handoff::BrowserPdfPrefetch {
        bytes,
        url: landed_http_url(parsed.url.as_deref())
          .unwrap_or_else(|| meta.rewritten_url_or_url())
          .to_string(),
        status: parsed.page_status_code,
        proxy_used: if parsed.used_mobile_proxy == Some(true) {
          ProxyUsed::Stealth
        } else {
          ProxyUsed::Basic
        },
        content_type: parsed.content_type.clone(),
        response_headers: parsed.response_headers.clone().unwrap_or_default(),
      },
    )
    .await?;
    meta.stash_pdf_prefetch(crate::pdf_handoff::PdfPrefetch::new(prefetch));
    return Err(ScrapeFailure::AddFeature {
      feature_flags: vec![FeatureFlag::Pdf.as_str().to_string()],
    });
  }
  if has_actions && parsed.actions.is_none() {
    return Err(ScrapeFailure::Action {
      error_code: "BROWSER_ACTION_FAILED".to_string(),
    });
  }
  if meta.options.has_format("screenshot") && parsed.screenshot.is_none() {
    return Err(ScrapeFailure::EngineUnsuccessful {
      engine: "playwright".to_string(),
    });
  }
  if meta.options.has_format("network") && parsed.network.is_none() {
    return Err(ScrapeFailure::EngineUnsuccessful {
      engine: "playwright".to_string(),
    });
  }

  let mut content = parsed.content;
  if let Some(json) = unwrap_json_content(parsed.content_type.as_deref(), &content) {
    content = json.map_err(|error| ScrapeFailure::Unknown { inner: error })?;
  }
  let markdown = (parsed.content_is_raw_markdown
    && crate::transformers::is_markdown_content_type(parsed.content_type.as_deref()))
  .then(|| content.clone());

  Ok(EngineScrapeResult {
    // The landed URL the service reported; non-http(s) values (about:blank)
    // fall back to the requested URL.
    url: landed_http_url(parsed.url.as_deref())
      .map(str::to_string)
      .unwrap_or_else(|| meta.rewritten_url_or_url().to_string()),
    html: content,
    markdown,
    status_code: parsed.page_status_code,
    network: parsed.network,
    error: parsed.page_error,
    content_type: parsed.content_type,
    etag: parsed.etag,
    screenshot: parsed.screenshot,
    actions: parsed.actions,
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  })
}

/// The engine-level `application/json` unwrap of
/// `scrapeURLWithPlaywright`: `getInnerJson` when the content type carries
/// JSON. Shared by both engine implementations.
fn unwrap_json_content(
  content_type: Option<&str>,
  content: &str,
) -> Option<Result<String, String>> {
  content_type
    .is_some_and(|content_type| content_type.contains("application/json"))
    .then(|| firecrawl_core::html::get_inner_json(content).map_err(|error| error.to_string()))
}

/// `landedHttpUrl`: keep the reported URL only when it is http(s).
fn landed_http_url(url: Option<&str>) -> Option<&str> {
  let url = url?;
  let parsed = url::Url::parse(url).ok()?;
  (parsed.scheme() == "http" || parsed.scheme() == "https").then_some(url)
}

// ---------------------------------------------------------------------------
// Error mapping: the service's per-status messages
// (`apps/playwright-service-ts/helpers/get_error.ts`) and the CDP
// `net::ERR_*` codes of the original browser engine.
// ---------------------------------------------------------------------------

/// `getError`: the message table for non-2xx page statuses.
pub(crate) fn get_error(status_code: i32) -> Option<String> {
  if status_code < 300 {
    return None;
  }
  let message = match status_code {
    300 => "Multiple Choices",
    301 => "Moved Permanently",
    302 => "Found",
    303 => "See Other",
    304 => "Not Modified",
    305 => "Use Proxy",
    307 => "Temporary Redirect",
    308 => "Permanent Redirect",
    309 => "Resume Incomplete",
    310 => "Too Many Redirects",
    311 => "Unavailable For Legal Reasons",
    312 => "Previously Used",
    313 => "I'm Used",
    314 => "Switch Proxy",
    315 => "Temporary Redirect",
    316 => "Resume Incomplete",
    317 => "Too Many Redirects",
    400 => "Bad Request",
    401 => "Unauthorized",
    403 => "Forbidden",
    404 => "Not Found",
    405 => "Method Not Allowed",
    406 => "Not Acceptable",
    407 => "Proxy Authentication Required",
    408 => "Request Timeout",
    409 => "Conflict",
    410 => "Gone",
    411 => "Length Required",
    412 => "Precondition Failed",
    413 => "Payload Too Large",
    414 => "URI Too Long",
    415 => "Unsupported Media Type",
    416 => "Range Not Satisfiable",
    417 => "Expectation Failed",
    418 => "I'm a teapot",
    421 => "Misdirected Request",
    422 => "Unprocessable Entity",
    423 => "Locked",
    424 => "Failed Dependency",
    425 => "Too Early",
    426 => "Upgrade Required",
    428 => "Precondition Required",
    429 => "Too Many Requests",
    431 => "Request Header Fields Too Large",
    451 => "Unavailable For Legal Reasons",
    500 => "Internal Server Error",
    501 => "Not Implemented",
    502 => "Bad Gateway",
    503 => "Service Unavailable",
    504 => "Gateway Timeout",
    505 => "HTTP Version Not Supported",
    506 => "Variant Also Negotiates",
    507 => "Insufficient Storage",
    508 => "Loop Detected",
    510 => "Not Extended",
    511 => "Network Authentication Required",
    599 => "Network Connect Timeout Error",
    _ => "Unknown Error",
  };
  Some(message.to_string())
}

/// The CDP error code inside a navigation failure, e.g. `ERR_TIMED_OUT`
/// out of `net::ERR_TIMED_OUT at ...`.
fn site_error_code(message: &str) -> Option<&str> {
  let start = message.find("ERR_")?;
  let code = message[start..]
    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
    .next()?;
  (!code.is_empty()).then_some(code)
}

/// Map a browser failure onto the original's taxonomy: DNS failures like
/// the fetch engine's `classifyFetchError`, certificate failures like
/// `ScrapeFailure::ssl`, CDP load errors onto the `SiteError` table.
fn classify_browser_error(error: String, meta: &ScrapeMeta) -> ScrapeFailure {
  let lowered = error.to_ascii_lowercase();
  if lowered.contains("err_name_not_resolved") || lowered.contains("dns") {
    let hostname = Url::parse(meta.rewritten_url_or_url())
      .ok()
      .and_then(|parsed| parsed.host_str().map(str::to_string))
      .unwrap_or_default();
    return ScrapeFailure::DnsResolution { hostname };
  }
  if lowered.contains("cert") {
    return ScrapeFailure::ssl(
      meta.options.skip_tls_verification,
      meta.internal.zero_data_retention_active(),
    );
  }
  match site_error_code(&error) {
    // The guard proxy is ours; to the caller the site was unreachable.
    Some("ERR_SOCKS_CONNECTION_FAILED") => return ScrapeFailure::site("ERR_CONNECTION_FAILED"),
    Some(code) => return ScrapeFailure::site(code),
    None => {}
  }
  ScrapeFailure::Unknown { inner: error }
}

// ---------------------------------------------------------------------------
// The built-in engine.
// ---------------------------------------------------------------------------

/// Desktop user agent. The service generates a random `new UserAgent()`
/// per context; this port pins the strings instead of shipping a generator.
const DESKTOP_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// Mobile user agent applied when the request sets `mobile` (the upstream
/// self-host service has no mobile handling; this follows the cloud engine).
const MOBILE_USER_AGENT: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1";

/// The service's default `timeout` when the request omits one.
const NAVIGATION_TIMEOUT_MS: u64 = 15_000;

/// What one built-in page load produced.
struct BuiltInOutput {
  network: Option<Vec<firecrawl_types::document::NetworkResponse>>,
  etag: Option<String>,
  html: String,
  content_is_raw_markdown: bool,
  status_code: i32,
  content_type: Option<String>,
  landed_url: Option<String>,
  screenshot: Option<String>,
  actions: Option<ActionsResult>,
}

/// The process's shared browser, sized by `BROWSER_POOL_SIZE`.
static POOL: OnceLock<BrowserPool> = OnceLock::new();

/// Stops the shared browser. Called on shutdown: statics are never dropped,
/// so Chrome would outlive the process.
pub async fn shutdown_browser() {
  if let Some(pool) = POOL.get() {
    pool.shutdown().await;
  }
}

/// The built-in engine: load the page in a context of its own in the shared
/// Chrome.
async fn scrape_url_with_local_browser(
  meta: &ScrapeMeta,
  config: &Config,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  let started = std::time::Instant::now();
  let timeout_ms = meta.options.timeout.unwrap_or(NAVIGATION_TIMEOUT_MS);
  let budget = Duration::from_millis(
    meta
      .options
      .timeout
      .unwrap_or_else(|| timeout_ms.saturating_add(meta.options.wait_for.millis())),
  );
  let target = meta.rewritten_url_or_url().to_string();
  let parsed = Url::parse(&target).map_err(|error| ScrapeFailure::Unknown {
    inner: format!("the request URL does not parse: {error}"),
  })?;

  // The SSRF guard, like the service's `assertSafeTargetUrl`: blocked
  // targets answer with the service's 403 page response instead of an
  // engine failure.
  let allow_local = config.allow_local_webhooks;
  if let Err(reason) = check_target(&parsed, allow_local).await {
    return Ok(ssrf_blocked_result(&target, &reason));
  }
  let failed = |inner: String| ScrapeFailure::Unknown { inner };
  let rules = ProxyRules::from_config(config, &[]).map_err(failed)?;
  let settings = PageSettings {
    mobile: meta.options.mobile,
    viewport: meta.options.viewport.clone(),
    color_scheme: meta.options.color_scheme,
    skip_tls_verification: meta.options.skip_tls_verification,
    blocked_files: vec!["favicon.ico".to_string()],
  };
  let opened = POOL
    .get_or_init(|| {
      BrowserPool::new(
        config.browser_pool_size as usize,
        config.browser_max_queued_pages,
        config.browser_queue_timeout_ms,
      )
    })
    .open(&rules, settings, budget.saturating_sub(started.elapsed()))
    .await
    .map_err(|error| match error {
      crate::browser::BrowserOpenError::Capacity => ScrapeFailure::CapacityExceeded,
      crate::browser::BrowserOpenError::Failed(reason) => failed(reason),
    })?;
  let page = &opened.page;

  // Context setup, ported from the service's `createContext` plus its
  // `/scrape` header plumbing (api.ts): user-agent at the page level,
  // cookies seeded into the jar, the rest as extra HTTP headers.
  apply_request_headers(
    page,
    meta.options.headers.as_ref(),
    meta.options.mobile,
    &parsed,
  )
  .await
  .map_err(failed)?;

  // The service's timeout budget: `timeout` (default 15 s) for the
  // navigation plus the `waitAfterLoad` sleep after it. The page-driving
  // future is boxed so the debug/async state machine stays small.
  let drive = Box::pin(drive_page(
    page,
    meta,
    &parsed,
    allow_local,
    Duration::from_millis(timeout_ms),
  ));
  let outcome = tokio::time::timeout(budget.saturating_sub(started.elapsed()), drive).await;

  match outcome {
    Ok(Ok(output)) => assemble_built_in_result(meta, output),
    Ok(Err(failure)) => Err(failure),
    Err(_) => Err(ScrapeFailure::Timeout { processing: None }),
  }
}

/// One page load: navigate, wait, act, capture, read â€” the service's
/// `scrapePage` plus the screenshot/action handling of the engine result.
async fn drive_page(
  page: &chromiumoxide::Page,
  meta: &ScrapeMeta,
  target: &Url,
  allow_local: bool,
  timeout: Duration,
) -> Result<BuiltInOutput, ScrapeFailure> {
  // The document watcher must be subscribed before the navigation starts so
  // the main document's request is seen: the service reads `status()` and
  // the Content-Type header from `page.goto`'s response, which is the
  // navigation's document (never a subresource's).
  let extras = BrowserExtras::from(&meta.options);
  let capture = Capture::start(page, &extras, allow_local)
    .await
    .map_err(|inner| ScrapeFailure::Unknown { inner })?;
  let watch = DocumentWatch::start(page).await;
  let pdf_watch = PdfResponseWatch::start(page).await;
  if let Err(error) = page.goto(target.as_str()).await {
    // Chrome may abort a PDF navigation whose body was truncated (e.g. a
    // Content-Length mismatch) after the response event; still hand the
    // captured prefix to the PDF engine for truncated-handoff recovery.
    if let Some((bytes, document)) = Box::pin(captured_pdf(
      page,
      &pdf_watch,
      Some(Duration::from_millis(250)),
    ))
    .await
    {
      handoff_built_in_pdf(meta, bytes, &document).await?;
    }
    if let Some((url, reason)) = watch.refused_url(allow_local).await {
      return Err(ScrapeFailure::Unknown {
        inner: format!("the page navigated to a forbidden address ({url}): {reason}"),
      });
    }
    return Err(classify_browser_error(error.to_string(), meta));
  }
  // A PDF response the browser received (even when Chrome rendered it with
  // its PDF viewer) is handed to the PDF engine as a prefetch.
  if let Some((bytes, document)) = Box::pin(captured_pdf(page, &pdf_watch, None)).await {
    handoff_built_in_pdf(meta, bytes, &document).await?;
  }
  let Some((request_id, document)) = watch.response().await else {
    return Err(ScrapeFailure::Unknown {
      inner: "No response received".to_string(),
    });
  };
  let status_code = document.status;
  let content_type = document.content_type.clone();
  let etag = document.etag.clone();

  // A PDF document response is handed to the PDF engine as a prefetch, like
  // fire-engine's file handoff: capture the prefix bytes, the declared
  // Content-Length and the final URL; the PDF engine recovers a truncated
  // transfer and extracts the file.
  if let Some(bytes) = Box::pin(browser_document_pdf(
    page,
    &request_id,
    content_type.as_deref(),
  ))
  .await
  {
    handoff_built_in_pdf(meta, bytes, &document).await?;
  }

  // `waitAfterLoad` semantics of the service's `scrapePage`.
  if let Some(selector) = meta.options.wait_for.selector() {
    Box::pin(wait_for_selector(
      page,
      selector,
      timeout.min(Duration::from_secs(10)),
    ))
    .await
    .map_err(|_| ScrapeFailure::Timeout { processing: None })?;
  }
  if meta.options.wait_for.millis() > 0 {
    tokio::time::sleep(Duration::from_millis(meta.options.wait_for.millis())).await;
  }

  extras
    .prepare(page)
    .await
    .map_err(|inner| ScrapeFailure::Unknown { inner })?;
  let actions = Box::pin(execute_actions(
    page,
    meta.options.actions.as_deref(),
    timeout,
  ))
  .await?;
  let screenshot = Box::pin(capture_format_screenshot(
    page,
    meta.options.format_of_type("screenshot"),
  ))
  .await?;

  // The landed URL, like the service's `page.url()`; apps/local also
  // discards a page that navigated itself somewhere forbidden.
  let landed_url = page.url().await.ok().flatten();
  if let Some(landed) = landed_url.as_deref().and_then(|url| Url::parse(url).ok())
    && let Err(reason) = check_url_target(&landed, allow_local)
  {
    return Err(ScrapeFailure::Unknown {
      inner: format!("the page navigated to a forbidden address: {reason}"),
    });
  }

  // Chromium wraps text responses in a generated HTML page. Keep the wire
  // body for unmodified text documents so the Markdown transformer gets text.
  let content_is_raw_markdown =
    crate::transformers::is_markdown_content_type(content_type.as_deref())
      && meta.options.actions.as_ref().is_none_or(Vec::is_empty)
      && landed_url.as_deref() == Some(document.url.as_str());
  let html = if content_is_raw_markdown {
    document_body(page, request_id).await
  } else {
    extras.content(page).await
  }
  .map_err(|error| ScrapeFailure::Unknown { inner: error })?;

  Ok(BuiltInOutput {
    network: Capture::finish(capture, page).await,
    html,
    content_is_raw_markdown,
    status_code,
    content_type,
    etag,
    landed_url,
    screenshot,
    actions,
  })
}

pub(crate) async fn document_body_bytes(
  page: &chromiumoxide::Page,
  request_id: RequestId,
) -> Result<Vec<u8>, String> {
  let body = page
    .execute(GetResponseBodyParams::new(request_id))
    .await
    .map_err(|error| format!("could not read the response body: {error}"))?
    .result;
  if !body.base64_encoded {
    return Ok(body.body.into_bytes());
  }
  base64::engine::general_purpose::STANDARD
    .decode(body.body)
    .map_err(|error| format!("could not decode the response body: {error}"))
}

pub(crate) async fn document_body(
  page: &chromiumoxide::Page,
  request_id: RequestId,
) -> Result<String, String> {
  let bytes = document_body_bytes(page, request_id).await?;
  Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The raw body of a navigation's document when it is a PDF: either the
/// response content type names a PDF or the bytes open with the PDF magic
/// (for mislabeled `application/octet-stream`/header-less downloads). `None`
/// for an ordinary page or a non-PDF download.
pub(crate) async fn browser_document_pdf(
  page: &chromiumoxide::Page,
  request_id: &RequestId,
  content_type: Option<&str>,
) -> Option<Vec<u8>> {
  let pdf_type = crate::browser_outputs::is_pdf_content_type(content_type);
  let might_be_pdf = pdf_type
    || content_type.is_none_or(|value| {
      let lower = value.to_ascii_lowercase();
      lower.contains("octet-stream") || lower.contains("download")
    });
  if !might_be_pdf {
    return None;
  }
  let bytes = document_body_bytes(page, request_id.clone()).await.ok()?;
  (pdf_type || crate::pdf::is_pdf_buffer(&bytes)).then_some(bytes)
}

/// The main document response of a navigation, what Playwright's
/// `page.goto` resolves to and what the service reads `status()` and the
/// Content-Type header from (`scrapePage` in api.ts) — never a
/// subresource's response.
#[derive(Debug, Clone)]
pub(crate) struct DocumentResponse {
  pub(crate) etag: Option<String>,
  pub(crate) status: i32,
  pub(crate) content_type: Option<String>,
  pub(crate) url: String,
  /// All response headers of the document response (for the PDF handoff's
  /// declared Content-Length / Content-Encoding checks).
  pub(crate) headers: BTreeMap<String, String>,
}

impl DocumentResponse {
  /// From the CDP `Network.Response` of the document request: the
  /// Content-Type header like the service's `allHeaders()` lookup, the
  /// browser's mime type only as a fallback.
  fn from_response(response: &NetworkResponse) -> Self {
    let headers = response
      .headers
      .inner()
      .as_object()
      .map(|object| {
        object
          .iter()
          .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
          .collect()
      })
      .unwrap_or_default();
    Self {
      status: response.status as i32,
      etag: header_value(response.headers.inner(), "etag"),
      url: response.url.clone(),
      content_type: header_value(response.headers.inner(), "content-type")
        .or_else(|| (!response.mime_type.is_empty()).then(|| response.mime_type.clone())),
      headers,
    }
  }

  /// From a Fetch `requestPaused` event at the response stage. Header names
  /// are lowercased like the Network domain's response headers.
  fn from_fetch_event(event: &EventFetchRequestPaused) -> Self {
    let headers: BTreeMap<String, String> = event
      .response_headers
      .as_ref()
      .map(|entries| {
        entries
          .iter()
          .map(|header| (header.name.to_ascii_lowercase(), header.value.clone()))
          .collect()
      })
      .unwrap_or_default();
    let header_json = serde_json::Value::Object(
      headers
        .iter()
        .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
        .collect(),
    );
    Self {
      status: event.response_status_code.unwrap_or(0) as i32,
      etag: header_value(&header_json, "etag"),
      url: event.request.url.clone(),
      content_type: header_value(&header_json, "content-type"),
      headers,
    }
  }
}

/// One header out of a CDP `Headers` JSON value, by case-insensitive name
/// (Chrome reports lowercased keys).
pub(crate) fn header_value(headers: &serde_json::Value, name: &str) -> Option<String> {
  headers
    .as_object()?
    .iter()
    .find(|(key, _)| key.eq_ignore_ascii_case(name))
    .and_then(|(_, value)| value.as_str())
    .map(str::to_string)
}

/// Identifies the navigation's document response: the first document response
/// in the main frame. `wait_for_navigation_response` hands back the last
/// request that finished in the frame, which on most pages is a script or an
/// image. Only the final hop of a redirect gets a response event, so this is
/// the landed document, like what `page.goto` returns in the service.
pub(crate) struct DocumentWatch {
  response: watch::Receiver<Option<(RequestId, DocumentResponse)>>,
  /// Where the navigation is heading, after the redirects seen so far.
  url: watch::Receiver<Option<String>>,
  tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Events travel apart from the navigation's own result, so either may be
/// seen first. This is far more than the gap between them.
const EVENT_LAG: Duration = Duration::from_secs(2);

impl DocumentWatch {
  /// Subscribe before the navigation begins, like apps/local's `NetWatch`.
  pub(crate) async fn start(page: &chromiumoxide::Page) -> Self {
    let main_frame = page.mainframe().await.ok().flatten();
    let (response_sender, response) = watch::channel(None);
    let (url_sender, url) = watch::channel(None);
    let mut tasks = Vec::new();
    if let Ok(mut events) = page.event_listener::<EventRequestWillBeSent>().await {
      let main_frame = main_frame.clone();
      tasks.push(tokio::spawn(async move {
        while let Some(event) = events.next().await {
          if event.r#type == Some(ResourceType::Document) && event.frame_id == main_frame {
            url_sender.send_replace(Some(event.request.url.clone()));
          }
        }
      }));
    }
    if let Ok(mut events) = page.event_listener::<EventResponseReceived>().await {
      tasks.push(tokio::spawn(async move {
        while let Some(event) = events.next().await {
          if event.r#type == ResourceType::Document && event.frame_id == main_frame {
            let response = DocumentResponse::from_response(&event.response);
            response_sender.send_replace(Some((event.request_id.clone(), response)));
            // A later one belongs to a page that navigated itself away.
            break;
          }
        }
      }));
    }
    Self {
      response,
      url,
      tasks,
    }
  }

  /// The document's response, with the request id its body is read by.
  pub(crate) async fn response(&self) -> Option<(RequestId, DocumentResponse)> {
    let mut response = self.response.clone();
    let seen = tokio::time::timeout(EVENT_LAG, response.wait_for(Option::is_some)).await;
    seen.ok()?.ok()?.clone()
  }

  /// After a failed navigation: the URL it was refused for and why, when the
  /// network policy is the cause. Chrome itself only reports a failed proxy
  /// connection.
  pub(crate) async fn refused_url(&self, allow_local: bool) -> Option<(String, String)> {
    // The redirect that led to the refusal may still be on its way here.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let url = self.url.borrow().clone()?;
    let parsed = Url::parse(&url).ok()?;
    let reason = check_target(&parsed, allow_local).await.err()?;
    Some((url, reason))
  }
}

impl Drop for DocumentWatch {
  fn drop(&mut self) {
    for task in &self.tasks {
      task.abort();
    }
  }
}

/// A PDF document response captured for the handoff. With the Fetch domain
/// enabled the body is read from the intercepted response before Chrome swaps
/// the navigation for its built-in PDF viewer; the legacy network watch only
/// records the request id and reads the body later.
#[derive(Clone, Debug)]
enum CapturedPdf {
  Body {
    bytes: Vec<u8>,
    document: DocumentResponse,
  },
  Pending {
    request_id: RequestId,
    document: DocumentResponse,
  },
}

/// Watches the main frame for a PDF document response. Chrome 159 renders a
/// PDF navigation with its built-in HTML PDF viewer and replaces the
/// navigation's stored network body with the viewer wrapper, so
/// `Network.getResponseBody` no longer returns the PDF bytes. Intercepting
/// Document responses with the Fetch domain at the response stage yields the
/// original PDF body; if interception cannot be enabled the legacy network
/// watch is kept as a fallback.
pub(crate) struct PdfResponseWatch {
  response: watch::Receiver<Option<CapturedPdf>>,
  tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl PdfResponseWatch {
  pub(crate) async fn start(page: &chromiumoxide::Page) -> Self {
    let main_frame = page.mainframe().await.ok().flatten();
    let (sender, response) = watch::channel(None);
    let mut tasks = Vec::new();
    let fetch_enabled = start_fetch_pdf_watch(page, main_frame.as_ref(), &sender, &mut tasks).await;
    if !fetch_enabled && let Ok(mut events) = page.event_listener::<EventResponseReceived>().await {
      let main_frame = main_frame.clone();
      let sender = sender.clone();
      tasks.push(tokio::spawn(async move {
        while let Some(event) = events.next().await {
          if event.frame_id != main_frame {
            continue;
          }
          let response = &event.response;
          let is_pdf = crate::browser_outputs::is_pdf_content_type(
            header_value(response.headers.inner(), "content-type").as_deref(),
          ) || response.mime_type.eq_ignore_ascii_case("application/pdf");
          if is_pdf {
            sender.send_replace(Some(CapturedPdf::Pending {
              request_id: event.request_id.clone(),
              document: DocumentResponse::from_response(response),
            }));
            break;
          }
        }
      }));
    }
    Self { response, tasks }
  }

  fn current(&self) -> Option<CapturedPdf> {
    self.response.borrow().clone()
  }

  async fn seen_within(&self, wait: Duration) -> Option<CapturedPdf> {
    let mut response = self.response.clone();
    let seen = tokio::time::timeout(wait, response.wait_for(Option::is_some)).await;
    seen.ok()?.ok()?.clone()
  }
}

impl Drop for PdfResponseWatch {
  fn drop(&mut self) {
    for task in &self.tasks {
      task.abort();
    }
  }
}

/// Enable response-stage Fetch interception for Document requests and spawn
/// the task that captures PDF bodies and resumes every paused document.
async fn start_fetch_pdf_watch(
  page: &chromiumoxide::Page,
  main_frame: Option<&FrameId>,
  sender: &watch::Sender<Option<CapturedPdf>>,
  tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) -> bool {
  let Ok(mut events) = page.event_listener::<EventFetchRequestPaused>().await else {
    return false;
  };
  let pattern = FetchRequestPattern::builder()
    .url_pattern("*")
    .resource_type(ResourceType::Document)
    .request_stage(FetchRequestStage::Response)
    .build();
  if page
    .execute(FetchEnableParams::builder().patterns([pattern]).build())
    .await
    .is_err()
  {
    return false;
  }
  let page = page.clone();
  let main_frame = main_frame.cloned();
  let sender = sender.clone();
  tasks.push(tokio::spawn(async move {
    while let Some(event) = events.next().await {
      capture_fetch_pdf(&page, main_frame.as_ref(), &sender, &event).await;
    }
  }));
  true
}

/// Handle one response-stage Document pause: read the original PDF body when
/// the response looks like a PDF, store it, then always resume the request so
/// the page load cannot stall on the interception.
async fn capture_fetch_pdf(
  page: &chromiumoxide::Page,
  main_frame: Option<&FrameId>,
  sender: &watch::Sender<Option<CapturedPdf>>,
  event: &EventFetchRequestPaused,
) {
  let status = event.response_status_code.unwrap_or(0);
  let redirect = (300..400).contains(&status);
  let failed = event.response_error_reason.is_some();
  let is_main = event.resource_type == ResourceType::Document
    && main_frame.is_some_and(|frame| frame == &event.frame_id);
  let can_read_body = is_main
    && !failed
    && !redirect
    && (200..300).contains(&status)
    && status != 204
    && status != 304;
  if can_read_body {
    let document = DocumentResponse::from_fetch_event(event);
    let content_type = document.content_type.clone();
    let pdf_type = crate::browser_outputs::is_pdf_content_type(content_type.as_deref());
    let might_be_pdf = pdf_type
      || content_type.as_deref().is_none_or(|value| {
        let lower = value.to_ascii_lowercase();
        lower.contains("octet-stream") || lower.contains("download")
      });
    if might_be_pdf {
      let body = tokio::time::timeout(
        Duration::from_secs(2),
        page.execute(FetchGetResponseBodyParams::new(event.request_id.clone())),
      )
      .await;
      if let Ok(Ok(body)) = body {
        let bytes = if body.result.base64_encoded {
          base64::engine::general_purpose::STANDARD
            .decode(body.result.body)
            .ok()
        } else {
          Some(body.result.body.into_bytes())
        };
        if let Some(bytes) = bytes
          && (pdf_type || crate::pdf::is_pdf_buffer(&bytes))
        {
          sender.send_replace(Some(CapturedPdf::Body { bytes, document }));
        }
      }
    }
  }
  let request_id = event.request_id.clone();
  if redirect || failed || status == 0 || status == 204 || status == 304 {
    let _ = page
      .execute(FetchContinueRequestParams::new(request_id))
      .await;
  } else {
    let _ = page
      .execute(FetchContinueResponseParams::new(request_id))
      .await;
  }
}

/// Read the body of a captured PDF response when it really is a PDF. With
/// `wait = None` only an already-delivered response event is considered (no
/// delay for ordinary pages); `Some(duration)` waits for the event after a
/// failed navigation.
pub(crate) async fn captured_pdf(
  page: &chromiumoxide::Page,
  watch: &PdfResponseWatch,
  wait: Option<Duration>,
) -> Option<(Vec<u8>, DocumentResponse)> {
  let captured = match wait {
    Some(wait) => watch.seen_within(wait).await?,
    None => watch.current()?,
  };
  match captured {
    CapturedPdf::Body { bytes, document } => Some((bytes, document)),
    CapturedPdf::Pending {
      request_id,
      document,
    } => {
      let bytes = browser_document_pdf(page, &request_id, document.content_type.as_deref()).await?;
      Some((bytes, document))
    }
  }
}

/// Deposit a PDF captured by the built-in browser for the PDF engine and ask
/// the waterfall for the `pdf` feature.
async fn handoff_built_in_pdf(
  meta: &ScrapeMeta,
  bytes: Vec<u8>,
  document: &DocumentResponse,
) -> Result<(), ScrapeFailure> {
  let prefetch = crate::pdf_handoff::browser_prefetch(
    meta,
    crate::pdf_handoff::BrowserPdfPrefetch {
      bytes,
      url: landed_http_url(Some(document.url.as_str()))
        .unwrap_or_else(|| meta.rewritten_url_or_url())
        .to_string(),
      status: document.status,
      proxy_used: ProxyUsed::Basic,
      content_type: document.content_type.clone(),
      response_headers: document.headers.clone(),
    },
  )
  .await?;
  meta.stash_pdf_prefetch(crate::pdf_handoff::PdfPrefetch::new(prefetch));
  Err(ScrapeFailure::AddFeature {
    feature_flags: vec![FeatureFlag::Pdf.as_str().to_string()],
  })
}

/// The service's 403 answer for refused targets (`content: ''`,
/// `pageStatusCode: 403`, `pageError`).
fn ssrf_blocked_result(url: &str, reason: &str) -> EngineScrapeResult {
  EngineScrapeResult {
    url: url.to_string(),
    html: String::new(),
    status_code: 403,
    error: Some(format!("Blocked insecure target URL \"{url}\": {reason}")),
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  }
}

/// Turn a page load into the engine result: the service's `getError` for
/// non-2xx statuses, the original engine's JSON unwrap and landed-URL
/// fallback.
fn assemble_built_in_result(
  meta: &ScrapeMeta,
  output: BuiltInOutput,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  let BuiltInOutput {
    network,
    mut html,
    content_is_raw_markdown,
    status_code,
    content_type,
    etag,
    landed_url,
    screenshot,
    actions,
  } = output;
  if let Some(json) = unwrap_json_content(content_type.as_deref(), &html) {
    html = json.map_err(|error| ScrapeFailure::Unknown { inner: error })?;
  }
  let markdown = content_is_raw_markdown.then(|| html.clone());
  Ok(EngineScrapeResult {
    url: landed_http_url(landed_url.as_deref())
      .map(str::to_string)
      .unwrap_or_else(|| meta.rewritten_url_or_url().to_string()),
    html,
    markdown,
    status_code,
    error: get_error(status_code),
    network,
    etag,
    content_type,
    screenshot,
    actions,
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  })
}

/// The service's header plumbing (api.ts `/scrape`): user-agent at the page
/// level, `Cookie` seeded into the jar (scoped to the registrable domain so
/// it survives sibling-subdomain redirects), the rest forwarded verbatim.
pub(crate) async fn apply_request_headers(
  page: &chromiumoxide::Page,
  headers: Option<&BTreeMap<String, String>>,
  mobile: bool,
  target: &Url,
) -> Result<(), String> {
  let header = |name: &str| {
    headers.and_then(|headers| {
      headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
    })
  };

  let user_agent = header("user-agent")
    .or_else(|| mobile.then(|| MOBILE_USER_AGENT.to_string()))
    .unwrap_or_else(|| DESKTOP_USER_AGENT.to_string());
  page
    .set_user_agent(user_agent.as_str())
    .await
    .map_err(|error| format!("could not set the user agent: {error}"))?;

  if let Some(cookie_header) = header("cookie")
    && let Err(error) = seed_cookies(page, &cookie_header, target).await
  {
    tracing::warn!(%error, "Failed to seed cookies from Cookie header");
  }

  let extra: serde_json::Map<String, serde_json::Value> = headers
    .iter()
    .flat_map(|headers| headers.iter())
    .filter(|(key, _)| {
      let lower = key.to_ascii_lowercase();
      lower != "user-agent" && lower != "cookie"
    })
    .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
    .collect();
  if !extra.is_empty() {
    let params = SetExtraHttpHeadersParams {
      headers: Headers::new(serde_json::Value::Object(extra)),
    };
    page
      .execute(params)
      .await
      .map_err(|error| format!("could not set the extra HTTP headers: {error}"))?;
  }
  Ok(())
}

/// The registrable-domain scoping of api.ts: the last two labels when the
/// host has more than two (`example.com` out of `app.example.com`), else
/// the host itself.
fn cookie_domain_for(host: &str) -> String {
  let mut tail: Vec<&str> = host.split('.').rev().take(2).collect();
  if host.split('.').count() > 2 {
    tail.reverse();
    tail.join(".")
  } else {
    host.to_string()
  }
}

/// Seed the cookie jar like api.ts does: each `Cookie` header pair becomes
/// a domain cookie (`.example.com`, path `/`), scoped broadly enough to
/// survive sibling-subdomain redirects.
async fn seed_cookies(
  page: &chromiumoxide::Page,
  cookie_header: &str,
  target: &Url,
) -> Result<(), String> {
  let host = target
    .host_str()
    .map(cookie_domain_for)
    .unwrap_or_else(|| target.as_str().to_string());
  let mut cookies: Vec<CookieParam> = Vec::new();
  for pair in cookie_header
    .split(';')
    .map(str::trim)
    .filter(|pair| !pair.is_empty())
  {
    let Some((name, value)) = pair.split_once('=') else {
      continue;
    };
    let cookie = CookieParam::builder()
      .name(name.trim().to_string())
      .value(value.trim().to_string())
      .domain(format!(".{host}"))
      .path("/".to_string())
      .build();
    match cookie {
      Ok(cookie) => cookies.push(cookie),
      Err(error) => tracing::warn!(%error, "skipping an unparsable cookie pair"),
    }
  }
  if cookies.is_empty() {
    return Ok(());
  }
  // `Page::set_cookies` refuses while the page is still about:blank.
  page
    .execute(SetCookiesParams::new(cookies))
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())
}

/// Temporary attribute marking a frame owner element with its frame id while
/// cross-origin frame content is injected; removed before extraction returns.
const FRAME_MARKER_ATTR: &str = "data-fc-frame";

/// Upper bound on frames flattened per page, matching the original `frameCount`
/// guard in the TypeScript renderer.
const MAX_FRAMES: usize = 64;

/// Read the rendered DOM, porting how apps/local extracts it: open shadow
/// roots flattened into their hosts, same-origin frames flattened through
/// `contentDocument`, cross-origin frames flattened from the per-frame CDP
/// serialization in [`extract_with_frames`], else the
/// `documentElement.outerHTML` evaluation that is `Page::content`.
///
/// `__CROSS_FRAME_CONTENT__` maps frame ids (marked on the owner element with
/// `data-fc-frame`) to the already serialized inner HTML of frames whose
/// documents this JavaScript world cannot read because of the same-origin
/// policy. `__BODY_ONLY__` serializes a child frame's `document.body` children
/// instead of the whole document.
const FLATTEN_SHADOW_DOM: &str = r#"(() => {
  let has = false;
  for (const el of document.querySelectorAll('*')) { if (el.shadowRoot) { has = true; break; } }
  const frames = __FRAME_MODE__;
  if (!has && frames === null) return null;
  const cross = __CROSS_FRAME_CONTENT__;
  let frameCount = 0;
  const VOID = new Set(['area','base','br','col','embed','hr','img','input','link','meta','source','track','wbr']);
  const SKIP = new Set(['script','style','noscript','template','svg']);
  const esc = s => s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');
  const escA = s => s.replace(/&/g,'&amp;').replace(/"/g,'&quot;');
  const ser = n => {
    if (n.nodeType === 3) return esc(n.nodeValue);
    if (n.nodeType !== 1) return '';
    const t = n.localName;
    if (SKIP.has(t)) return '';
    // Serialize frame content without mounting nodes in the live document.
    if (frames !== null && (t === 'iframe' || t === 'frame')) {
      if (!frames || ++frameCount > 64) return '';
      // Same-origin frames are readable from this world; the browser still
      // enforces access to each nested document.
      try {
        const doc = n.contentDocument;
        if (doc && doc.body) return '<div data-original-tag="' + t + '">' +
          Array.from(doc.body.childNodes, ser).join('') + '</div>';
      } catch {}
      // Cross-origin frames were serialized in their own CDP execution
      // context and are keyed by the frame id on their owner element.
      const id = n.getAttribute('data-fc-frame');
      if (id && Object.prototype.hasOwnProperty.call(cross, id)) {
        return '<div data-original-tag="' + t + '">' + cross[id] + '</div>';
      }
      return '';
    }
    let a = '';
    for (const at of n.attributes) {
      if (at.name === 'data-fc-frame') continue;
      a += ' ' + at.name + '="' + escA(at.value) + '"';
    }
    if (VOID.has(t)) return '<' + t + a + '>';
    let inner = '';
    if (n.shadowRoot) for (const c of n.shadowRoot.childNodes) inner += ser(c);
    for (const c of n.childNodes) inner += ser(c);
    return '<' + t + a + '>' + inner + '</' + t + '>';
  };
  if (__BODY_ONLY__) {
    if (!document.body) return '';
    let out = '';
    for (const c of document.body.childNodes) out += ser(c);
    return out;
  }
  return '<!doctype html>' + ser(document.documentElement);
})()"#;

fn flatten_script(mode: Option<bool>, cross: &BTreeMap<String, String>, body_only: bool) -> String {
  let frame_mode = match mode {
    Some(true) => "true",
    Some(false) => "false",
    None => "null",
  };
  let cross_json = serde_json::to_string(cross).unwrap_or_else(|_| "{}".to_string());
  FLATTEN_SHADOW_DOM
    .replace("__BODY_ONLY__", if body_only { "true" } else { "false" })
    .replace("__FRAME_MODE__", frame_mode)
    .replace("__CROSS_FRAME_CONTENT__", &cross_json)
}

/// Collect every non-root frame id in frame-tree order (parents before
/// children, so reversing the list yields a children-before-parents order).
fn collect_child_frames(tree: &FrameTree, is_root: bool, out: &mut Vec<FrameId>) {
  if !is_root {
    out.push(tree.frame.id.clone());
  }
  if let Some(children) = &tree.child_frames {
    for child in children {
      collect_child_frames(child, false, out);
    }
  }
}

/// An out-of-process iframe target attached to the page's session.
struct OopifTarget {
  session_id: String,
  frame_id: FrameId,
  parent_frame_id: Option<FrameId>,
}

/// The CDP session a frame belongs to: the page's main session or an
/// out-of-process iframe's own session.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FrameSession {
  Main,
  Oopif(String),
}

/// A raw CDP command sent through the page's own session (`Page::execute`),
/// used where the frame extractor works at the JSON level.
#[derive(Debug)]
struct RawCdpCommand {
  method: &'static str,
  params: serde_json::Value,
}

impl Serialize for RawCdpCommand {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    self.params.serialize(serializer)
  }
}

impl chromiumoxide::Method for RawCdpCommand {
  fn identifier(&self) -> chromiumoxide::types::MethodId {
    self.method.into()
  }
}

impl chromiumoxide::Command for RawCdpCommand {
  type Response = serde_json::Value;
}

/// `Target.sendMessageToTarget` (deprecated, so absent from chromiumoxide's
/// generated bindings) carries a JSON-encoded CDP command to a non-flattened
/// target session such as an OOPIF.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SendMessageToTargetParams {
  session_id: String,
  message: String,
}

#[derive(Debug, Deserialize)]
struct SendMessageToTargetReturns {}

impl chromiumoxide::Method for SendMessageToTargetParams {
  fn identifier(&self) -> chromiumoxide::types::MethodId {
    "Target.sendMessageToTarget".into()
  }
}

impl chromiumoxide::Command for SendMessageToTargetParams {
  type Response = SendMessageToTargetReturns;
}

/// Sends CDP commands either on the page session or inside an OOPIF session,
/// correlating non-flattened session replies from
/// `Target.receivedMessageFromTarget` events by their inner command id.
struct FrameCdp<'a> {
  page: &'a chromiumoxide::Page,
  received: Option<chromiumoxide::listeners::EventStream<EventReceivedMessageFromTarget>>,
  next_id: u64,
}

impl FrameCdp<'_> {
  async fn call(
    &mut self,
    session: &FrameSession,
    method: &'static str,
    params: serde_json::Value,
  ) -> Result<serde_json::Value, String> {
    match session {
      FrameSession::Main => self
        .page
        .execute(RawCdpCommand { method, params })
        .await
        .map(|response| response.result)
        .map_err(|error| error.to_string()),
      FrameSession::Oopif(session_id) => {
        let page = self.page;
        let received = self
          .received
          .as_mut()
          .ok_or_else(|| "OOPIF session stream is unavailable".to_string())?;
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let message = serde_json::json!({
          "id": id,
          "method": method,
          "params": params,
        })
        .to_string();
        page
          .execute(SendMessageToTargetParams {
            session_id: session_id.clone(),
            message,
          })
          .await
          .map_err(|error| error.to_string())?;
        let now = tokio::time::Instant::now();
        let deadline = now.checked_add(Duration::from_secs(3)).unwrap_or(now);
        loop {
          let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
          if remaining.is_zero() {
            return Err(format!(
              "timed out waiting for {method} in an OOPIF session"
            ));
          }
          let event = tokio::time::timeout(remaining, received.next())
            .await
            .map_err(|_| format!("timed out waiting for {method} in an OOPIF session"))?
            .ok_or_else(|| "the OOPIF session event stream ended".to_string())?;
          if event.session_id.as_ref() != session_id {
            continue;
          }
          let Ok(reply) = serde_json::from_str::<serde_json::Value>(&event.message) else {
            continue;
          };
          if reply.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
            continue;
          }
          if let Some(error) = reply.get("error") {
            return Err(
              error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("the OOPIF session command failed")
                .to_string(),
            );
          }
          return Ok(
            reply
              .get("result")
              .cloned()
              .unwrap_or(serde_json::Value::Null),
          );
        }
      }
    }
  }
}

/// Attach to the out-of-process iframe targets of the page's browser context
/// through the Target domain. Each iframe target is attached in non-flattened
/// mode from the page session, so its replies arrive as
/// `Target.receivedMessageFromTarget` events and its commands travel through
/// `Target.sendMessageToTarget`.
async fn attach_oopifs(
  page: &chromiumoxide::Page,
) -> (
  Vec<OopifTarget>,
  Option<chromiumoxide::listeners::EventStream<EventReceivedMessageFromTarget>>,
) {
  let Ok(received) = page
    .event_listener::<EventReceivedMessageFromTarget>()
    .await
  else {
    return (Vec::new(), None);
  };
  let Ok(targets) = page.execute(GetTargetsParams::default()).await else {
    return (Vec::new(), None);
  };
  let infos = targets.result.target_infos;
  let page_target_id = page.target_id().inner();
  // Every page in the shared browser gets a browser context of its own, so
  // iframe targets in the page's context belong to this page.
  let Some(context) = infos
    .iter()
    .find(|info| info.target_id.inner() == page_target_id)
    .and_then(|info| info.browser_context_id.clone())
  else {
    return (Vec::new(), None);
  };
  let mut oopifs = Vec::new();
  for info in &infos {
    if info.r#type != "iframe"
      || info
        .browser_context_id
        .as_ref()
        .is_none_or(|id| id.inner() != context.inner())
    {
      continue;
    }
    let mut attach = AttachToTargetParams::new(info.target_id.clone());
    attach.flatten = Some(false);
    let Ok(attached) = page.execute(attach).await else {
      continue;
    };
    oopifs.push(OopifTarget {
      session_id: attached.result.session_id.as_ref().to_string(),
      frame_id: FrameId::new(info.target_id.as_ref()),
      parent_frame_id: info.parent_frame_id.clone(),
    });
  }
  if oopifs.is_empty() {
    return (Vec::new(), None);
  }
  (oopifs, Some(received))
}

/// Nesting depth of an OOPIF target among the attached iframe targets, so
/// children are serialized before their parents.
fn oopif_depth(target: &OopifTarget, oopifs: &[OopifTarget]) -> usize {
  let mut depth = 0usize;
  let mut parent = target.parent_frame_id.as_ref();
  while let Some(frame_id) = parent {
    let Some(upstream) = oopifs
      .iter()
      .find(|candidate| candidate.frame_id.inner() == frame_id.inner())
    else {
      break;
    };
    depth = depth.saturating_add(1);
    parent = upstream.parent_frame_id.as_ref();
    if depth > MAX_FRAMES {
      break;
    }
  }
  depth
}

/// Serialize a frame's body in an isolated world of that frame's own origin.
/// The isolated world sees the frame's DOM and same-origin child documents;
/// nested cross-origin frames come from `cross`, which already holds every
/// descendant frame processed before this one.
async fn serialize_frame(
  cdp: &mut FrameCdp<'_>,
  session: &FrameSession,
  frame_id: &FrameId,
  cross: &BTreeMap<String, String>,
) -> Option<String> {
  let world = cdp
    .call(
      session,
      "Page.createIsolatedWorld",
      serde_json::json!({
        "frameId": frame_id.as_ref(),
        "worldName": "firecrawl-frame-extract",
        "grantUniveralAccess": true,
      }),
    )
    .await
    .ok()?;
  let context_id = world.get("executionContextId")?.as_i64()?;
  let value = cdp
    .call(
      session,
      "Runtime.evaluate",
      serde_json::json!({
        "contextId": context_id,
        "expression": flatten_script(Some(true), cross, true),
        "returnByValue": true,
        "awaitPromise": true,
      }),
    )
    .await
    .ok()?;
  value
    .get("result")?
    .get("value")?
    .as_str()
    .map(str::to_string)
}

/// Mark a frame owner element with its frame id in the parent document (in
/// the main session or inside an OOPIF session).
async fn mark_frame_owner(
  cdp: &mut FrameCdp<'_>,
  parent: &FrameSession,
  frame_id: &FrameId,
  frame_key: &str,
  marked: &mut Vec<(FrameSession, i64)>,
) -> bool {
  let Ok(owner) = cdp
    .call(
      parent,
      "DOM.getFrameOwner",
      serde_json::json!({ "frameId": frame_id.as_ref() }),
    )
    .await
  else {
    return false;
  };
  let mut node_id = owner
    .get("nodeId")
    .and_then(serde_json::Value::as_i64)
    .filter(|id| *id > 0);
  if node_id.is_none()
    && let Some(backend_node_id) = owner
      .get("backendNodeId")
      .and_then(serde_json::Value::as_i64)
  {
    let pushed = cdp
      .call(
        parent,
        "DOM.pushNodesByBackendIdsToFrontend",
        serde_json::json!({ "backendNodeIds": [backend_node_id] }),
      )
      .await
      .ok();
    node_id = pushed
      .as_ref()
      .and_then(|value| value.get("nodeIds"))
      .and_then(|ids| ids.get(0))
      .and_then(serde_json::Value::as_i64)
      .filter(|id| *id > 0);
  }
  let Some(node_id) = node_id else {
    return false;
  };
  if cdp
    .call(
      parent,
      "DOM.setAttributeValue",
      serde_json::json!({
        "nodeId": node_id,
        "name": FRAME_MARKER_ATTR,
        "value": frame_key,
      }),
    )
    .await
    .is_ok()
  {
    marked.push((parent.clone(), node_id));
    true
  } else {
    false
  }
}

/// Remove the temporary frame markers from every document they were set in.
async fn clear_frame_markers(cdp: &mut FrameCdp<'_>, marked: &[(FrameSession, i64)]) {
  for (session, node_id) in marked {
    let _ = cdp
      .call(
        session,
        "DOM.removeAttribute",
        serde_json::json!({ "nodeId": node_id, "name": FRAME_MARKER_ATTR }),
      )
      .await;
  }
}

/// Cross-origin frame extraction over CDP: frame owner elements are marked
/// with their frame id, every child frame's body is serialized in its own
/// isolated world bottom-up, and the main-frame serializer inlines those
/// bodies where `contentDocument` is blocked by the same-origin policy.
/// Out-of-process iframes (true cross-site frames) live in separate targets
/// outside the page's frame tree; they are attached through the Target domain
/// and serialized in their own sessions. Markers are removed before returning.
/// Returns `None` when the frame tree cannot be read so the caller can fall
/// back to the plain same-origin serializer.
async fn extract_with_frames(page: &chromiumoxide::Page) -> Option<String> {
  // DOM.getDocument enables the DOM domain used by getFrameOwner /
  // setAttributeValue / removeAttribute below.
  page.execute(GetDocumentParams::default()).await.ok()?;
  let tree = page
    .execute(GetFrameTreeParams::default())
    .await
    .ok()?
    .result
    .frame_tree;
  let main_frame_id = tree.frame.id.clone();
  let mut main_frames = Vec::new();
  collect_child_frames(&tree, true, &mut main_frames);
  main_frames.truncate(MAX_FRAMES);

  let (oopifs, received) = attach_oopifs(page).await;
  let mut cdp = FrameCdp {
    page,
    received,
    next_id: 1,
  };
  let mut marked: Vec<(FrameSession, i64)> = Vec::new();
  let mut serialized: BTreeMap<String, String> = BTreeMap::new();

  // Frames inside each OOPIF's own process: enable the DOM domain, mark their
  // owner elements inside the OOPIF document, and serialize them bottom-up.
  for target in &oopifs {
    let session = FrameSession::Oopif(target.session_id.clone());
    let _ = cdp
      .call(
        &session,
        "DOM.getDocument",
        serde_json::json!({ "depth": 0 }),
      )
      .await;
    let mut children = Vec::new();
    if let Ok(result) = cdp
      .call(&session, "Page.getFrameTree", serde_json::json!({}))
      .await
      && let Some(tree) = result
        .get("frameTree")
        .cloned()
        .and_then(|value| serde_json::from_value::<FrameTree>(value).ok())
    {
      collect_child_frames(&tree, true, &mut children);
    }
    children.truncate(MAX_FRAMES);
    for frame_id in &children {
      let key: String = frame_id.clone().into();
      mark_frame_owner(&mut cdp, &session, frame_id, &key, &mut marked).await;
    }
    for frame_id in children.iter().rev() {
      if let Some(html) = serialize_frame(&mut cdp, &session, frame_id, &serialized).await {
        serialized.insert(frame_id.clone().into(), html);
      }
    }
  }

  // Mark each OOPIF's owner element in the document that contains its
  // iframe: the main frame, or a same-process frame / another OOPIF session
  // identified by the target's parent frame id.
  for target in &oopifs {
    let key: String = target.frame_id.clone().into();
    let parent = match target.parent_frame_id.as_ref() {
      Some(parent) if parent.inner() == main_frame_id.inner() => FrameSession::Main,
      Some(parent) => oopifs
        .iter()
        .find(|candidate| candidate.frame_id.inner() == parent.inner())
        .map(|candidate| FrameSession::Oopif(candidate.session_id.clone()))
        .unwrap_or(FrameSession::Main),
      None => FrameSession::Main,
    };
    mark_frame_owner(&mut cdp, &parent, &target.frame_id, &key, &mut marked).await;
  }

  // Serialize each OOPIF root in its own session, children before parents.
  let mut oopif_order: Vec<_> = oopifs.iter().collect();
  oopif_order.sort_by_key(|target| std::cmp::Reverse(oopif_depth(target, &oopifs)));
  for target in oopif_order {
    let key: String = target.frame_id.clone().into();
    if serialized.contains_key(&key) {
      continue;
    }
    let session = FrameSession::Oopif(target.session_id.clone());
    if let Some(html) = serialize_frame(&mut cdp, &session, &target.frame_id, &serialized).await {
      serialized.insert(key, html);
    }
  }

  // Same-process child frames of the main target.
  for frame_id in &main_frames {
    let key: String = frame_id.clone().into();
    mark_frame_owner(&mut cdp, &FrameSession::Main, frame_id, &key, &mut marked).await;
  }
  // Children before parents: reversing pre-order guarantees every descendant
  // is serialized before the frame that can contain it.
  for frame_id in main_frames.iter().rev() {
    let key: String = frame_id.clone().into();
    if let Some(html) = serialize_frame(&mut cdp, &FrameSession::Main, frame_id, &serialized).await
    {
      serialized.insert(key, html);
    }
  }

  let script = flatten_script(Some(true), &serialized, false);
  let html = match page.evaluate_expression(script).await {
    Ok(value) => value.into_value::<Option<String>>().ok().flatten(),
    Err(_) => None,
  };
  clear_frame_markers(&mut cdp, &marked).await;
  // Detach the auto-attached OOPIF sessions so a later extraction on the
  // same page receives fresh `Target.attachedToTarget` events.
  for target in &oopifs {
    let _ = cdp
      .call(
        &FrameSession::Main,
        "Target.detachFromTarget",
        serde_json::json!({ "sessionId": target.session_id }),
      )
      .await;
  }
  html
}

pub(crate) async fn extract_content(
  page: &chromiumoxide::Page,
  frames: Option<bool>,
) -> Result<String, String> {
  if frames == Some(true)
    && let Some(html) = Box::pin(extract_with_frames(page)).await
  {
    return Ok(html);
  }
  // The flattening IIFE must run as an expression. `Page::evaluate` routes
  // function-looking scripts to `Runtime.callFunctionOn`, which rejects an
  // IIFE ("Given expression does not evaluate to a function") on current
  // Chrome — the evaluation would always error and the flattening would
  // silently never happen, leaving shadow-root content unread.
  let script = flatten_script(frames, &BTreeMap::new(), false);
  let flattened = match page.evaluate_expression(script).await {
    Ok(value) => value.into_value::<Option<String>>().ok().flatten(),
    Err(_) => None,
  };
  match flattened {
    Some(html) => Ok(html),
    None => page
      .content()
      .await
      .map_err(|error| format!("could not read the page: {error}")),
  }
}

// ------------------------------ screenshots --------------------------------

/// The screenshot parameters for a capture: JPEG at the requested quality
/// when one is given (Playwright's `type: 'jpeg'` semantics), PNG
/// otherwise; `fullPage` and the requested viewport clip.
fn screenshot_params(
  full_page: bool,
  quality: Option<u8>,
  viewport: Option<&Viewport>,
) -> ScreenshotParams {
  let mut builder = ScreenshotParams::builder();
  builder = match quality {
    Some(quality) => builder
      .format(CaptureScreenshotFormat::Jpeg)
      .quality(i64::from(quality)),
    None => builder.format(CaptureScreenshotFormat::Png),
  };
  builder = builder.full_page(full_page);
  if let Some(viewport) = viewport {
    builder = builder.clip(CaptureViewport {
      x: 0.0,
      y: 0.0,
      width: f64::from(viewport.width),
      height: f64::from(viewport.height),
      scale: 1.0,
    });
  }
  builder.build()
}

/// Capture one screenshot as a `data:` URI.
async fn capture_screenshot(
  page: &chromiumoxide::Page,
  full_page: bool,
  quality: Option<u8>,
  viewport: Option<&Viewport>,
) -> Result<String, String> {
  let params = screenshot_params(full_page, quality, viewport);
  let bytes = page
    .screenshot(params)
    .await
    .map_err(|error| error.to_string())?;
  let kind = if quality.is_some() { "jpeg" } else { "png" };
  let data = base64::engine::general_purpose::STANDARD.encode(bytes);
  Ok(format!("data:image/{kind};base64,{data}"))
}

/// The `screenshot` format's capture, from the request's format entry.
pub(crate) async fn capture_format_screenshot(
  page: &chromiumoxide::Page,
  screenshot: Option<&firecrawl_types::options::Format>,
) -> Result<Option<String>, ScrapeFailure> {
  use firecrawl_types::options::{Clip, ImageEncoding};
  let Some(firecrawl_types::options::Format::Screenshot {
    full_page,
    quality,
    viewport,
    capture,
  }) = screenshot
  else {
    return Ok(None);
  };
  let failed = |inner: String| ScrapeFailure::Unknown { inner };
  if capture.settle_animations {
    page
      .evaluate_expression("document.getAnimations().forEach(a=>{try{a.finish()}catch{a.pause()}})")
      .await
      .map_err(|e| failed(e.to_string()))?;
  }
  let clip = if let Some(css) = capture.selector.as_deref() {
    let element = page
      .find_element(css.trim())
      .await
      .map_err(|e| failed(e.to_string()))?;
    let bounds = element
      .bounding_box()
      .await
      .map_err(|e| failed(e.to_string()))?;
    Some(Clip {
      x: bounds.x,
      y: bounds.y,
      width: bounds.width,
      height: bounds.height,
    })
  } else {
    capture.clip.clone()
  };
  let encoding = capture.format.unwrap_or(if quality.is_some() {
    ImageEncoding::Jpeg
  } else {
    ImageEncoding::Png
  });
  let mut params = screenshot_params(*full_page, *quality, viewport.as_ref());
  let (format, label) = match encoding {
    ImageEncoding::Jpeg => (CaptureScreenshotFormat::Jpeg, "jpeg"),
    ImageEncoding::Webp => (CaptureScreenshotFormat::Webp, "webp"),
    ImageEncoding::Png => (CaptureScreenshotFormat::Png, "png"),
  };
  params.cdp_params.format = Some(format);
  if encoding == ImageEncoding::Png {
    params.cdp_params.quality = None;
  }
  if let Some(c) = clip {
    if !c.valid(encoding == ImageEncoding::Webp) {
      return Err(failed("Invalid screenshot bounds".into()));
    }
    params.cdp_params.clip = Some(CaptureViewport {
      x: c.x,
      y: c.y,
      width: c.width,
      height: c.height,
      scale: 1.0,
    });
    params.cdp_params.capture_beyond_viewport = Some(true);
  }
  let bytes = page
    .screenshot(params)
    .await
    .map_err(|e| failed(e.to_string()))?;
  Ok(Some(format!(
    "data:image/{label};base64,{}",
    base64::engine::general_purpose::STANDARD.encode(bytes)
  )))
}

// -------------------------------- actions ----------------------------------

/// The minimal action set of the built-in engine: `wait`, `click`,
/// `screenshot`, `write`, `press`, `scroll`, `scrape`, `executeJavascript`
/// and `pdf` (`Page.printToPDF`). Upstream runs actions in the cloud
/// fire-engine only; the built-in engine ports the semantics onto CDP.
pub(crate) async fn execute_actions(
  page: &chromiumoxide::Page,
  actions: Option<&[Action]>,
  timeout: Duration,
) -> Result<Option<ActionsResult>, ScrapeFailure> {
  let Some(actions) = actions else {
    return Ok(None);
  };
  let action_error = |_message: String| ScrapeFailure::Action {
    error_code: "BROWSER_ACTION_FAILED".into(),
  };
  let mut result = ActionsResult::default();
  for (index, action) in actions.iter().enumerate() {
    let started = std::time::Instant::now();
    match action {
      Action::Wait {
        milliseconds,
        selector,
      } => match (milliseconds, selector) {
        (Some(milliseconds), None) => {
          tokio::time::sleep(Duration::from_millis(*milliseconds)).await;
        }
        (None, Some(selector)) => {
          Box::pin(wait_for_selector(page, selector, timeout))
            .await
            .map_err(action_error)?;
        }
        _ => {}
      },
      Action::Click { selector, all } => {
        Box::pin(click(page, selector, *all))
          .await
          .map_err(action_error)?;
      }
      Action::Screenshot {
        full_page,
        quality,
        viewport,
      } => {
        let shot = Box::pin(capture_screenshot(
          page,
          *full_page,
          *quality,
          viewport.as_ref(),
        ))
        .await
        .map_err(action_error)?;
        result.screenshots.push(shot);
      }
      Action::Write { text } => {
        Box::pin(type_text(page, text))
          .await
          .map_err(action_error)?;
      }
      Action::Press { key } => {
        Box::pin(press_key(page, key)).await.map_err(action_error)?;
      }
      Action::Scroll {
        direction,
        selector,
        amount,
        max_scrolls,
      } => {
        Box::pin(scroll(
          page,
          *direction,
          selector.as_deref(),
          *amount,
          max_scrolls.unwrap_or(1),
        ))
        .await
        .map_err(action_error)?;
      }
      Action::Scrape => {
        let url = page.url().await.ok().flatten().unwrap_or_default();
        let html = Box::pin(page.content())
          .await
          .map_err(|error| action_error(error.to_string()))?;
        result.scrapes.push(ScrapeActionContent { url, html });
      }
      Action::ExecuteJavascript { script } => {
        // Expression-first, with chromiumoxide's own fallback for statements
        // that are bare function declarations: an IIFE evaluates directly
        // (where `Page::evaluate`'s function detection would misroute it to
        // `Runtime.callFunctionOn`), while `() => 42` still gets called and
        // returns 42, like Playwright's `page.evaluate`.
        let evaluate = |script: &str| {
          let mut params = EvaluateParams::from(script);
          params.eval_as_function_fallback = Some(true);
          Box::pin(page.evaluate(params))
        };
        let mut evaluated = evaluate(script).await;
        // A script written as a function body does not parse on its own, so
        // nothing of it has run yet.
        if let Err(error) = &evaluated
          && error.to_string().contains("Illegal return")
        {
          evaluated = evaluate(&format!("(() => {{ {script}\n}})()")).await;
        }
        let value = evaluated
          .ok()
          .and_then(|evaluation| evaluation.into_value::<serde_json::Value>().ok());
        let (kind, value) = match value {
          Some(value) => (javascript_kind(&value), value),
          None => ("undefined".to_string(), serde_json::Value::Null),
        };
        result
          .javascript_returns
          .push(JavaScriptReturn { kind, value });
      }
      Action::Pdf {
        landscape,
        scale,
        format,
      } => {
        let (paper_width, paper_height) = pdf_paper_size(*format);
        let params = PrintToPdfParams {
          landscape: Some(*landscape),
          scale: Some(*scale),
          paper_width: Some(paper_width),
          paper_height: Some(paper_height),
          ..PrintToPdfParams::default()
        };
        let bytes = Box::pin(page.pdf(params))
          .await
          .map_err(|error| action_error(error.to_string()))?;
        result
          .pdfs
          .push(base64::engine::general_purpose::STANDARD.encode(bytes));
      }
    }
    result.outcomes.push(serde_json::json!({"index":index,"type":action.kind(),"status":"applied","durationMs":started.elapsed().as_millis()}));
  }
  Ok(Some(result))
}

/// `waitForSelector` semantics of the service's `scrapePage`: poll until the
/// selector appears, fail when the timeout expires.
pub(crate) async fn wait_for_selector(
  page: &chromiumoxide::Page,
  selector: &str,
  timeout: Duration,
) -> Result<(), String> {
  let started = std::time::Instant::now();
  loop {
    if page.find_element(selector).await.is_ok() {
      return Ok(());
    }
    if started.elapsed() >= timeout {
      return Err(format!("Required selector not found: {selector}"));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
}

/// `click`: one element, or every match with `all: true`; a click that
/// triggers a navigation waits (bounded) for it to settle.
async fn click(page: &chromiumoxide::Page, selector: &str, all: bool) -> Result<(), String> {
  let elements = if all {
    page.find_elements(selector).await
  } else {
    page
      .find_element(selector)
      .await
      .map(|element| vec![element])
  };
  let elements = elements.map_err(|error| format!("element not found ({selector}): {error}"))?;
  for element in elements {
    element.click().await.map_err(|error| error.to_string())?;
    // A click may trigger a navigation; give it a bounded window to settle.
    let _ = tokio::time::timeout(Duration::from_secs(2), page.wait_for_navigation()).await;
  }
  Ok(())
}

/// CDP key events for one key press, mirroring chromiumoxide's own
/// `PageInner::press_key` (which the public API only exposes on elements).
async fn press_key(page: &chromiumoxide::Page, key: &str) -> Result<(), String> {
  let definition = get_key_definition(key).ok_or_else(|| format!("Key not found: {key}"))?;
  let mut builder = DispatchKeyEventParams::builder();
  // Text-carrying keys fire KeyDown, bare modifiers RawKeyDown
  // (puppeteer's distinction, kept by chromiumoxide).
  let down_type = if let Some(text) = definition.text {
    builder = builder.text(text);
    DispatchKeyEventType::KeyDown
  } else if definition.key.len() == 1 {
    builder = builder.text(definition.key);
    DispatchKeyEventType::KeyDown
  } else {
    DispatchKeyEventType::RawKeyDown
  };
  builder = builder
    .key(definition.key)
    .code(definition.code)
    .windows_virtual_key_code(definition.key_code)
    .native_virtual_key_code(definition.key_code);
  let down = builder
    .clone()
    .r#type(down_type)
    .build()
    .map_err(|error| error.to_string())?;
  let up = builder
    .r#type(DispatchKeyEventType::KeyUp)
    .build()
    .map_err(|error| error.to_string())?;
  page
    .execute(down)
    .await
    .map_err(|error| error.to_string())?;
  page.execute(up).await.map_err(|error| error.to_string())?;
  Ok(())
}

/// `write`: type the text into the focused element, one key event pair per
/// character, like Playwright's `keyboard.type`.
async fn type_text(page: &chromiumoxide::Page, text: &str) -> Result<(), String> {
  for character in text.chars() {
    let builder = DispatchKeyEventParams::builder()
      .key(character.to_string())
      .text(character.to_string());
    let down = builder
      .clone()
      .r#type(DispatchKeyEventType::KeyDown)
      .build()
      .map_err(|error| error.to_string())?;
    let up = builder
      .r#type(DispatchKeyEventType::KeyUp)
      .build()
      .map_err(|error| error.to_string())?;
    page
      .execute(down)
      .await
      .map_err(|error| error.to_string())?;
    page.execute(up).await.map_err(|error| error.to_string())?;
  }
  Ok(())
}

/// `scroll`: scroll an element into view when a selector is given, else
/// scroll the page by one viewport in the requested direction.
async fn scroll(
  page: &chromiumoxide::Page,
  direction: ScrollDirection,
  selector: Option<&str>,
  amount: Option<firecrawl_types::options::ScrollAmount>,
  count: u8,
) -> Result<(), String> {
  let args = serde_json::json!({"direction":direction,"selector":selector,"amount":amount});
  let script = r#"(() => {
    const {direction, selector, amount}=ARGS;
    const el=selector?document.querySelector(selector):document.scrollingElement;
    if(!el) return false;
    const x=direction==='left'||direction==='right';
    const view=x?el.clientWidth:el.clientHeight;
    const size=x?el.scrollWidth:el.scrollHeight;
    const step=amount==='max'?size:(typeof amount==='number'?amount:view);
    const delta=(direction==='up'||direction==='left')?-step:step;
    el.scrollBy({left:x?delta:0,top:x?0:delta,behavior:'instant'});
    return true;
  })()"#
    .replace("ARGS", &args.to_string());
  for i in 0..count {
    if i > 0 {
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let ok = page
      .evaluate_expression(script.clone())
      .await
      .map_err(|e| e.to_string())?
      .into_value::<bool>()
      .map_err(|e| e.to_string())?;
    if !ok {
      return Err("the scroll target was not found".into());
    }
  }
  Ok(())
}

/// The JS `typeof`-style tag recorded for an `executeJavascript` return:
/// derived from the serialized value (the cloud engine records the CDP
/// remote-object type).
fn javascript_kind(value: &serde_json::Value) -> String {
  match value {
    serde_json::Value::Null => "undefined".to_string(),
    serde_json::Value::Bool(_) => "boolean".to_string(),
    serde_json::Value::Number(_) => "number".to_string(),
    serde_json::Value::String(_) => "string".to_string(),
    serde_json::Value::Array(_) | serde_json::Value::Object(_) => "object".to_string(),
  }
}

/// Paper size in inches for the `pdf` action, per the `format` field.
fn pdf_paper_size(format: PdfFormat) -> (f64, f64) {
  match format {
    PdfFormat::A0 => (33.1, 46.8),
    PdfFormat::A1 => (23.4, 33.1),
    PdfFormat::A2 => (16.5, 23.4),
    PdfFormat::A3 => (11.7, 16.5),
    PdfFormat::A4 => (8.27, 11.69),
    PdfFormat::A5 => (5.83, 8.27),
    PdfFormat::A6 => (4.13, 5.83),
    PdfFormat::Letter => (8.5, 11.0),
    PdfFormat::Legal => (8.5, 14.0),
    PdfFormat::Tabloid => (11.0, 17.0),
    PdfFormat::Ledger => (17.0, 11.0),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::internal::InternalOptions;
  use firecrawl_types::ScrapeOptions;
  use std::collections::BTreeMap;

  async fn scrape_text_fixture(
    engine: crate::meta::Engine,
    content_type: &'static str,
    body: &'static str,
  ) -> Result<firecrawl_types::Document, ScrapeFailure> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let url = format!(
      "http://{}/plain.txt",
      listener.local_addr().expect("address")
    );
    let server = tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.expect("accept request");
      let mut request = Vec::new();
      while !request.ends_with(b"\r\n\r\n") {
        assert!(socket.read_buf(&mut request).await.expect("read request") > 0);
      }
      let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
      );
      socket
        .write_all(response.as_bytes())
        .await
        .expect("write fixture");
    });

    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config.playwright_microservice_url = None;
    config.proxy_server = None;
    let result = crate::scrape(
      "browser-text-test".to_string(),
      url,
      ScrapeOptions {
        timeout: Some(15_000),
        ..ScrapeOptions::default()
      },
      InternalOptions {
        force_engine: vec![engine],
        ..InternalOptions::default()
      },
      &config,
    )
    .await;
    server.await.expect("fixture response");
    result
  }

  const RAW_MARKDOWN: &str = "# Report\n\n| Key | Value |\n| --- | --- |\n| foo_bar | 日本語 |\n\n```rs\nlet a = [1, 2];\n```\n";

  #[tokio::test]
  async fn fetch_preserves_raw_markdown_through_the_scrape_pipeline() {
    let document = scrape_text_fixture(crate::meta::Engine::Fetch, "text/x-markdown", RAW_MARKDOWN)
      .await
      .expect("scrape Markdown over HTTP");
    assert_eq!(document.markdown.as_deref(), Some(RAW_MARKDOWN));
  }

  #[test]
  #[ignore = "requires a local Chrome or Chromium"]
  fn built_in_browser_preserves_raw_text_through_the_scrape_pipeline() {
    run_live(|| async {
      let plain = "Plain *text* with <tags> and & symbols.\nSecond line.";
      let plain_result =
        scrape_text_fixture(crate::meta::Engine::Playwright, "text/plain", plain).await;
      let markdown_result = scrape_text_fixture(
        crate::meta::Engine::Playwright,
        "text/markdown",
        RAW_MARKDOWN,
      )
      .await;
      shutdown_browser().await;

      let plain_document = plain_result.expect("scrape plain text with built-in browser");
      assert_eq!(plain_document.markdown.as_deref(), Some(plain));
      let markdown_document = markdown_result.expect("scrape Markdown with built-in browser");
      assert_eq!(markdown_document.markdown.as_deref(), Some(RAW_MARKDOWN));
    });
  }

  #[test]
  fn request_serializes_like_the_service_expects() {
    let headers = BTreeMap::from([("X-Test".to_string(), "1".to_string())]);
    let body = PlaywrightScrapeRequest {
      url: "https://example.com",
      viewport: None,
      color_scheme: None,
      check_selector: None,
      actions: None,
      screenshot: None,
      mobile: false,
      extras: BrowserExtras::default(),
      wait_after_load: 500,
      timeout: Some(15_000),
      headers: Some(&headers),
      skip_tls_verification: true,
    };
    let json = serde_json::to_value(&body).expect("serialize request");
    assert_eq!(
      json.get("url"),
      Some(&serde_json::json!("https://example.com"))
    );
    assert_eq!(json.get("wait_after_load"), Some(&serde_json::json!(500)));
    assert_eq!(json.get("timeout"), Some(&serde_json::json!(15_000)));
    assert_eq!(
      json.get("skip_tls_verification"),
      Some(&serde_json::json!(true))
    );
    assert_eq!(
      json.get("headers"),
      Some(&serde_json::json!({"X-Test": "1"}))
    );
  }

  #[test]
  fn request_omits_unset_fields_like_json_stringify() {
    let body = PlaywrightScrapeRequest {
      url: "https://example.com",
      viewport: None,
      color_scheme: None,
      check_selector: None,
      actions: None,
      screenshot: None,
      mobile: false,
      extras: BrowserExtras::default(),
      wait_after_load: 0,
      timeout: None,
      headers: None,
      skip_tls_verification: false,
    };
    let json = serde_json::to_value(&body).expect("serialize request");
    let object = json.as_object().expect("object");
    assert!(!object.contains_key("timeout"));
    assert!(!object.contains_key("headers"));
  }

  #[test]
  fn response_parses_the_microservice_schema() {
    let parsed: PlaywrightScrapeResponse = serde_json::from_str(
      r#"{"content":"<html></html>","pageStatusCode":200,"contentType":"text/html; charset=utf-8","url":"https://example.com/"}"#,
    )
    .expect("parse full response");
    assert_eq!(parsed.content, "<html></html>");
    assert_eq!(parsed.page_status_code, 200);
    assert_eq!(parsed.page_error, None);
    assert_eq!(
      parsed.content_type.as_deref(),
      Some("text/html; charset=utf-8")
    );

    // Older service builds send only the required fields.
    let minimal: PlaywrightScrapeResponse =
      serde_json::from_str(r#"{"content":"x","pageStatusCode":500}"#).expect("parse minimal");
    assert_eq!(minimal.page_status_code, 500);
    assert!(minimal.url.is_none());
    assert!(minimal.content_type.is_none());
  }

  #[test]
  fn landed_url_only_accepts_http_s() {
    assert_eq!(
      landed_http_url(Some("https://example.com/a")),
      Some("https://example.com/a")
    );
    assert_eq!(
      landed_http_url(Some("http://example.com")),
      Some("http://example.com")
    );
    assert_eq!(landed_http_url(Some("about:blank")), None);
    assert_eq!(landed_http_url(Some("not a url")), None);
    assert_eq!(landed_http_url(None), None);
  }

  #[tokio::test]
  async fn missing_microservice_url_fails_like_the_original() {
    let meta = ScrapeMeta::new(
      "id".to_string(),
      "https://example.com".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    );
    let config = Config {
      playwright_microservice_url: None,
      ..Config::from_env()
    };
    let failure = scrape_url_with_playwright(&meta, &config)
      .await
      .expect_err("engine must fail without a microservice URL");
    assert!(
      matches!(failure, ScrapeFailure::Unknown { ref inner } if inner.contains("PLAYWRIGHT_MICROSERVICE_URL"))
    );
  }

  #[test]
  fn get_error_matches_the_service_table() {
    assert_eq!(get_error(200), None);
    assert_eq!(get_error(299), None);
    assert_eq!(get_error(404).as_deref(), Some("Not Found"));
    assert_eq!(get_error(418).as_deref(), Some("I'm a teapot"));
    assert_eq!(get_error(429).as_deref(), Some("Too Many Requests"));
    assert_eq!(
      get_error(311).as_deref(),
      Some("Unavailable For Legal Reasons")
    );
    assert_eq!(
      get_error(599).as_deref(),
      Some("Network Connect Timeout Error")
    );
    assert_eq!(get_error(598).as_deref(), Some("Unknown Error"));
  }

  #[test]
  fn cdp_error_codes_are_extracted_for_site_errors() {
    assert_eq!(
      site_error_code("net::ERR_TIMED_OUT at https://example.com"),
      Some("ERR_TIMED_OUT")
    );
    assert_eq!(
      site_error_code("net::ERR_NAME_NOT_RESOLVED"),
      Some("ERR_NAME_NOT_RESOLVED")
    );
    assert_eq!(site_error_code("no error here"), None);
  }

  #[test]
  fn browser_failures_map_onto_the_error_taxonomy() {
    let meta = ScrapeMeta::new(
      "id".to_string(),
      "https://example.com".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    );
    assert!(matches!(
      classify_browser_error("net::ERR_NAME_NOT_RESOLVED".to_string(), &meta),
      ScrapeFailure::DnsResolution { hostname, .. } if hostname == "example.com"
    ));
    assert!(matches!(
      classify_browser_error("net::ERR_CERT_AUTHORITY_INVALID".to_string(), &meta),
      ScrapeFailure::Ssl { .. }
    ));
    assert!(matches!(
      classify_browser_error("net::ERR_TIMED_OUT".to_string(), &meta),
      ScrapeFailure::Site { error_code, .. } if error_code == "ERR_TIMED_OUT"
    ));
    assert!(matches!(
      classify_browser_error("the tab exploded".to_string(), &meta),
      ScrapeFailure::Unknown { .. }
    ));
  }

  #[test]
  fn screenshot_params_follow_quality_and_viewport() {
    let jpeg = screenshot_params(true, Some(80), None);
    assert!(
      jpeg
        .cdp_params
        .format
        .is_some_and(|format| { format == CaptureScreenshotFormat::Jpeg })
    );
    assert_eq!(jpeg.cdp_params.quality, Some(80));
    assert_eq!(jpeg.full_page, Some(true));

    let png = screenshot_params(
      false,
      None,
      Some(&Viewport {
        width: 1280,
        height: 800,
      }),
    );
    assert!(
      png
        .cdp_params
        .format
        .is_some_and(|format| { format == CaptureScreenshotFormat::Png })
    );
    assert_eq!(png.full_page, Some(false));
    assert!(
      png
        .cdp_params
        .clip
        .as_ref()
        .is_some_and(|clip| clip.width == 1280.0 && clip.height == 800.0)
    );
  }

  #[test]
  fn cookie_domains_scope_like_the_service() {
    assert_eq!(cookie_domain_for("app.example.com"), "example.com");
    assert_eq!(cookie_domain_for("example.com"), "example.com");
    assert_eq!(cookie_domain_for("localhost"), "localhost");
  }

  #[test]
  fn ssrf_blocks_answer_with_the_service_403_shape() {
    let result = ssrf_blocked_result("http://127.0.0.1:8080/", "127.0.0.1 is a private address");
    assert_eq!(result.status_code, 403);
    assert_eq!(result.html, "");
    assert!(
      result
        .error
        .as_deref()
        .is_some_and(|error| error.contains("Blocked insecure target URL"))
    );
  }

  #[test]
  fn javascript_returns_record_the_serialized_kind() {
    assert_eq!(javascript_kind(&serde_json::json!("x")), "string");
    assert_eq!(javascript_kind(&serde_json::json!(1)), "number");
    assert_eq!(javascript_kind(&serde_json::json!(true)), "boolean");
    assert_eq!(javascript_kind(&serde_json::json!({})), "object");
    assert_eq!(javascript_kind(&serde_json::Value::Null), "undefined");
  }

  #[test]
  fn pdf_action_paper_sizes_come_from_the_format() {
    assert_eq!(pdf_paper_size(PdfFormat::Letter), (8.5, 11.0));
    assert_eq!(pdf_paper_size(PdfFormat::A4), (8.27, 11.69));
    assert_eq!(pdf_paper_size(PdfFormat::Legal), (8.5, 14.0));
  }

  // ---- sidecar capability negotiation ------------------------------------

  #[test]
  fn sidecar_capabilities_parse_names_and_health_urls() {
    assert_eq!(
      SidecarCapabilities::base(),
      SidecarCapabilities {
        screenshot: false,
        actions: false,
        include_frames: false,
        network: false,
        dismiss_overlays: false,
        wait_for_selector: true,
      }
    );
    let all = SidecarCapabilities::from_names(
      &[
        "screenshot",
        "actions",
        "includeFrames",
        "network",
        "dismissOverlays",
        "waitForSelector",
      ]
      .map(str::to_string),
    );
    assert_eq!(all, SidecarCapabilities::extended());
    let partial = SidecarCapabilities::from_names(&["screenshot".to_string()]);
    assert!(partial.screenshot);
    assert!(!partial.actions && !partial.include_frames && partial.wait_for_selector);

    assert_eq!(
      sidecar_health_url("http://playwright-service:3000/scrape").as_deref(),
      Some("http://playwright-service:3000/health")
    );
    assert_eq!(
      sidecar_health_url("http://localhost:3003/api/scrape/").as_deref(),
      Some("http://localhost:3003/api/health")
    );
    assert_eq!(sidecar_health_url("http://localhost:3003/custom"), None);

    let base_health =
      serde_json::json!({"status": "healthy", "maxConcurrentPages": 10, "activePages": 0});
    assert_eq!(
      capabilities_from_health(&base_health),
      SidecarCapabilities::base()
    );
    let extended_health = serde_json::json!({
      "status": "healthy",
      "capabilities": ["screenshot", "actions", "includeFrames", "network", "dismissOverlays", "waitForSelector"],
    });
    assert_eq!(
      capabilities_from_health(&extended_health),
      SidecarCapabilities::extended()
    );
  }

  #[test]
  fn unsupported_capability_classifies_requested_features() {
    use firecrawl_types::options::{Format, IncludeFrames, NetworkOptions, WaitFor};
    let base = SidecarCapabilities::base();
    let extended = SidecarCapabilities::extended();

    let actions = ScrapeOptions {
      actions: Some(vec![Action::Click {
        selector: "#go".into(),
        all: false,
      }]),
      ..ScrapeOptions::default()
    };
    assert!(matches!(
      unsupported_capability(&actions, base, "http://sidecar/scrape"),
      Some(ScrapeFailure::ActionsNotSupported { .. })
    ));
    assert!(unsupported_capability(&actions, extended, "http://sidecar/scrape").is_none());

    let screenshot = ScrapeOptions {
      formats: vec![Format::Screenshot {
        full_page: false,
        quality: None,
        viewport: None,
        capture: Default::default(),
      }],
      ..ScrapeOptions::default()
    };
    assert!(matches!(
      unsupported_capability(&screenshot, base, "http://sidecar/scrape"),
      Some(ScrapeFailure::EngineUnsuccessful { .. })
    ));
    assert!(unsupported_capability(&screenshot, extended, "http://sidecar/scrape").is_none());

    let frames = ScrapeOptions {
      include_frames: Some(IncludeFrames::Flag(true)),
      ..ScrapeOptions::default()
    };
    assert!(unsupported_capability(&frames, base, "http://sidecar/scrape").is_some());
    assert!(unsupported_capability(&frames, extended, "http://sidecar/scrape").is_none());
    let frames_off = ScrapeOptions {
      include_frames: Some(IncludeFrames::Flag(false)),
      ..ScrapeOptions::default()
    };
    assert!(unsupported_capability(&frames_off, base, "http://sidecar/scrape").is_none());

    let network = ScrapeOptions {
      formats: vec![Format::Network(NetworkOptions {
        urls: vec!["https://example.com/*".into()],
      })],
      ..ScrapeOptions::default()
    };
    assert!(unsupported_capability(&network, base, "http://sidecar/scrape").is_some());
    assert!(unsupported_capability(&network, extended, "http://sidecar/scrape").is_none());

    let dismiss = ScrapeOptions {
      dismiss_cookies: Some(true),
      ..ScrapeOptions::default()
    };
    assert!(unsupported_capability(&dismiss, base, "http://sidecar/scrape").is_some());
    assert!(unsupported_capability(&dismiss, extended, "http://sidecar/scrape").is_none());

    let selector = ScrapeOptions {
      wait_for: WaitFor::Selector("#ready".into()),
      ..ScrapeOptions::default()
    };
    assert!(unsupported_capability(&selector, base, "http://sidecar/scrape").is_none());
    let no_selector = SidecarCapabilities {
      wait_for_selector: false,
      ..SidecarCapabilities::base()
    };
    assert!(unsupported_capability(&selector, no_selector, "http://sidecar/scrape").is_some());
  }

  #[derive(Debug, Clone)]
  struct RecordedRequest {
    method: String,
    path: String,
    body: String,
  }

  /// A minimal HTTP sidecar fixture: answers GET `/health` and POST `/scrape`
  /// with scripted responses and records every request.
  async fn sidecar_fixture(
    health: (u16, String),
    scrape: (u16, String),
  ) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
    tokio::task::JoinHandle<()>,
  ) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind sidecar");
    let addr = listener.local_addr().expect("sidecar address");
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&recorded);
    let task = tokio::spawn(async move {
      loop {
        let Ok((mut socket, _)) = listener.accept().await else {
          break;
        };
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
          let received = match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break None,
            Ok(received) => received,
          };
          raw.extend_from_slice(&buf[..received]);
          if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break Some(pos.saturating_add(4));
          }
        };
        let Some(header_end) = header_end else {
          continue;
        };
        let headers = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let content_length = headers
          .lines()
          .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name
              .eq_ignore_ascii_case("content-length")
              .then(|| value.trim().parse::<usize>().ok())
              .flatten()
          })
          .unwrap_or(0);
        while raw.len() < header_end.saturating_add(content_length) {
          match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(received) => raw.extend_from_slice(&buf[..received]),
          }
        }
        let request_line = headers.lines().next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let body_end = (header_end.saturating_add(content_length)).min(raw.len());
        let body = String::from_utf8_lossy(&raw[header_end..body_end]).to_string();
        log.lock().unwrap().push(RecordedRequest {
          method,
          path: path.clone(),
          body,
        });
        let (status, response_body) = if path.starts_with("/health") {
          &health
        } else {
          &scrape
        };
        let reason = match status {
          200 => "OK",
          404 => "Not Found",
          422 => "Unprocessable Entity",
          500 => "Internal Server Error",
          _ => "Status",
        };
        let response = format!(
          "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
          response_body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
      }
    });
    (format!("http://{addr}/scrape"), recorded, task)
  }

  fn sidecar_meta(options: ScrapeOptions) -> ScrapeMeta {
    ScrapeMeta::new(
      "sidecar-test".to_string(),
      "https://example.com/page".to_string(),
      options,
      InternalOptions::default(),
    )
  }

  fn screenshot_format() -> firecrawl_types::options::Format {
    firecrawl_types::options::Format::Screenshot {
      full_page: false,
      quality: None,
      viewport: None,
      capture: Default::default(),
    }
  }

  const EXTENDED_CAPABILITIES: &str =
    r#"["screenshot","actions","includeFrames","network","dismissOverlays","waitForSelector"]"#;

  #[tokio::test]
  async fn extended_sidecar_serves_screenshots_and_actions() {
    let scrape_body = format!(
      r#"{{"content":"<html><body>ok</body></html>","pageStatusCode":200,"screenshot":"data:image/png;base64,AAAA","actions":{{"outcomes":[{{"index":0,"type":"click","status":"applied"}}],"screenshots":[],"scrapes":[],"javascriptReturns":[],"pdfs":[]}},"capabilities":{EXTENDED_CAPABILITIES}}}"#
    );
    let (url, recorded, server) = sidecar_fixture(
      (
        200,
        format!(r#"{{"status":"healthy","capabilities":{EXTENDED_CAPABILITIES}}}"#),
      ),
      (200, scrape_body),
    )
    .await;
    let meta = sidecar_meta(ScrapeOptions {
      formats: vec![screenshot_format()],
      actions: Some(vec![Action::Click {
        selector: "#go".into(),
        all: false,
      }]),
      ..ScrapeOptions::default()
    });
    let result = scrape_url_with_microservice(&meta, &url)
      .await
      .expect("extended sidecar scrape");
    server.abort();
    assert_eq!(
      result.screenshot.as_deref(),
      Some("data:image/png;base64,AAAA")
    );
    let actions = result.actions.expect("action results");
    assert_eq!(actions.outcomes.len(), 1);
    assert_eq!(result.status_code, 200);

    let requests = recorded.lock().unwrap();
    assert_eq!(requests.len(), 2, "health probe + scrape");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/health");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].path, "/scrape");
    let body: serde_json::Value = serde_json::from_str(&requests[1].body).expect("request JSON");
    assert_eq!(
      body.get("actions").and_then(|a| a.as_array()).map(Vec::len),
      Some(1)
    );
    assert!(
      body.get("screenshot").is_some(),
      "screenshot request field: {body}"
    );
  }

  #[tokio::test]
  async fn extended_sidecar_serves_network_capture() {
    let scrape_body = format!(
      r#"{{"content":"<html><body><p>Count 137</p></body></html>","pageStatusCode":200,"network":[{{"url":"https://example.com/data/stock","status":200,"contentType":"application/json","body":"{{\"n\":137}}","encoding":"utf8"}}],"capabilities":{EXTENDED_CAPABILITIES}}}"#
    );
    let (url, recorded, server) = sidecar_fixture(
      (
        200,
        format!(r#"{{"status":"healthy","capabilities":{EXTENDED_CAPABILITIES}}}"#),
      ),
      (200, scrape_body),
    )
    .await;
    let meta = sidecar_meta(ScrapeOptions {
      formats: vec![firecrawl_types::options::Format::Network(
        firecrawl_types::options::NetworkOptions {
          urls: vec!["https://example.com/data/*".into()],
        },
      )],
      ..ScrapeOptions::default()
    });
    let result = scrape_url_with_microservice(&meta, &url)
      .await
      .expect("extended sidecar network scrape");
    server.abort();
    let network = result.network.expect("captured network responses");
    assert_eq!(network.len(), 1);
    assert_eq!(network[0].url, "https://example.com/data/stock");
    assert_eq!(network[0].status, 200);
    assert_eq!(network[0].encoding, "utf8");
    assert_eq!(network[0].body, "{\"n\":137}");

    let requests = recorded.lock().unwrap();
    assert_eq!(requests.len(), 2, "health probe + scrape");
    let body: serde_json::Value = serde_json::from_str(&requests[1].body).expect("request JSON");
    assert_eq!(
      body.pointer("/network/urls"),
      Some(&serde_json::json!(["https://example.com/data/*"]))
    );
  }

  #[tokio::test]
  async fn base_sidecar_rejects_unsupported_actions_and_frames_without_posting() {
    let base_health = r#"{"status":"healthy","maxConcurrentPages":10,"activePages":0}"#.to_string();
    let ok_body = r#"{"content":"<html>ok</html>","pageStatusCode":200}"#.to_string();

    // Actions: dedicated ActionsNotSupported error before any scrape request.
    let (url, recorded, server) =
      sidecar_fixture((200, base_health.clone()), (200, ok_body.clone())).await;
    let meta = sidecar_meta(ScrapeOptions {
      actions: Some(vec![Action::Click {
        selector: "#go".into(),
        all: false,
      }]),
      ..ScrapeOptions::default()
    });
    let failure = scrape_url_with_microservice(&meta, &url)
      .await
      .expect_err("base sidecar cannot run actions");
    assert!(matches!(failure, ScrapeFailure::ActionsNotSupported { .. }));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_ACTIONS_NOT_SUPPORTED")
    );
    assert!(
      recorded
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.method == "GET" && request.path == "/health"),
      "no scrape request may be posted to a base sidecar for actions"
    );
    server.abort();

    // Screenshot: engine declines before posting.
    let (url, recorded, server) =
      sidecar_fixture((200, base_health.clone()), (200, ok_body.clone())).await;
    let meta = sidecar_meta(ScrapeOptions {
      formats: vec![screenshot_format()],
      ..ScrapeOptions::default()
    });
    let failure = scrape_url_with_microservice(&meta, &url)
      .await
      .expect_err("base sidecar cannot capture screenshots");
    assert!(matches!(
      failure,
      ScrapeFailure::EngineUnsuccessful { ref engine } if engine == "playwright"
    ));
    assert!(
      recorded
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.method == "GET")
    );
    server.abort();

    // Frames: base sidecar lacks the includeFrames capability.
    let (url, recorded, server) = sidecar_fixture((200, base_health.clone()), (200, ok_body)).await;
    let meta = sidecar_meta(ScrapeOptions {
      include_frames: Some(firecrawl_types::options::IncludeFrames::Flag(true)),
      ..ScrapeOptions::default()
    });
    let failure = scrape_url_with_microservice(&meta, &url)
      .await
      .expect_err("base sidecar cannot include frames");
    assert!(matches!(failure, ScrapeFailure::EngineUnsuccessful { .. }));
    assert!(
      recorded
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.method == "GET")
    );
    server.abort();
  }

  #[tokio::test]
  async fn extended_sidecar_action_failures_and_missing_outputs_are_reported() {
    let health = (
      200,
      format!(r#"{{"status":"healthy","capabilities":{EXTENDED_CAPABILITIES}}}"#),
    );
    let actions = Some(vec![Action::Click {
      selector: "#go".into(),
      all: false,
    }]);

    // Sidecar 500 during an action request -> action error.
    let (url, _recorded, server) = sidecar_fixture(
      health.clone(),
      (
        500,
        r#"{"error":"An error occurred while fetching the page."}"#.into(),
      ),
    )
    .await;
    let failure = scrape_url_with_microservice(
      &sidecar_meta(ScrapeOptions {
        actions: actions.clone(),
        ..ScrapeOptions::default()
      }),
      &url,
    )
    .await
    .expect_err("500 must fail");
    assert!(matches!(
      failure,
      ScrapeFailure::Action { ref error_code } if error_code == "BROWSER_ACTION_FAILED"
    ));
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("SCRAPE_ACTION_ERROR")
    );
    server.abort();

    // Sidecar claims actions but returns no action results -> action error.
    let (url, _recorded, server) = sidecar_fixture(
      health.clone(),
      (
        200,
        format!(
          r#"{{"content":"<html>ok</html>","pageStatusCode":200,"capabilities":{EXTENDED_CAPABILITIES}}}"#
        ),
      ),
    )
    .await;
    let failure = scrape_url_with_microservice(
      &sidecar_meta(ScrapeOptions {
        actions,
        ..ScrapeOptions::default()
      }),
      &url,
    )
    .await
    .expect_err("missing action output must fail");
    assert!(matches!(
      failure,
      ScrapeFailure::Action { ref error_code } if error_code == "BROWSER_ACTION_FAILED"
    ));
    server.abort();

    // Sidecar claims screenshots but returns none -> engine declines.
    let (url, _recorded, server) = sidecar_fixture(
      health,
      (
        200,
        format!(
          r#"{{"content":"<html>ok</html>","pageStatusCode":200,"capabilities":{EXTENDED_CAPABILITIES}}}"#
        ),
      ),
    )
    .await;
    let failure = scrape_url_with_microservice(
      &sidecar_meta(ScrapeOptions {
        formats: vec![screenshot_format()],
        ..ScrapeOptions::default()
      }),
      &url,
    )
    .await
    .expect_err("missing screenshot output must fail");
    assert!(matches!(failure, ScrapeFailure::EngineUnsuccessful { .. }));
    server.abort();
  }

  #[tokio::test]
  async fn scrape_response_capabilities_update_the_cached_negotiation() {
    // Health endpoint missing: the non-default sidecar starts as base, then
    // its scrape response advertises screenshot support for the next request.
    let advertised = r#"{"content":"<html>ok</html>","pageStatusCode":200,"screenshot":"data:image/png;base64,BBBB","capabilities":["screenshot","waitForSelector"]}"#;
    let (url, recorded, server) =
      sidecar_fixture((404, "{}".into()), (200, advertised.into())).await;
    let plain = scrape_url_with_microservice(&sidecar_meta(ScrapeOptions::default()), &url)
      .await
      .expect("plain scrape on base sidecar");
    assert_eq!(plain.status_code, 200);
    let captured = scrape_url_with_microservice(
      &sidecar_meta(ScrapeOptions {
        formats: vec![screenshot_format()],
        ..ScrapeOptions::default()
      }),
      &url,
    )
    .await
    .expect("screenshot after response negotiation");
    assert_eq!(
      captured.screenshot.as_deref(),
      Some("data:image/png;base64,BBBB")
    );
    let requests = recorded.lock().unwrap();
    let posts = requests
      .iter()
      .filter(|request| request.method == "POST")
      .count();
    assert_eq!(posts, 2, "capabilities cached after the first response");
    drop(requests);
    server.abort();
  }

  // ---- live built-in browser checks (require a local Chrome) --------------

  async fn live_browser_meta(
    url: String,
    options: ScrapeOptions,
    config: &Config,
  ) -> Result<EngineScrapeResult, ScrapeFailure> {
    let meta = ScrapeMeta::new(
      "live-browser".to_string(),
      url,
      ScrapeOptions {
        timeout: Some(15_000),
        ..options
      },
      InternalOptions::default(),
    )
    .with_config(config);
    Box::pin(scrape_url_with_local_browser(&meta, config)).await
  }

  async fn html_server(body: String) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind html fixture");
    let addr = listener.local_addr().expect("fixture address");
    let task = tokio::spawn(async move {
      loop {
        let Ok((mut socket, _)) = listener.accept().await else {
          break;
        };
        let mut raw = Vec::new();
        let mut buf = [0u8; 1024];
        while !raw.ends_with(b"\r\n\r\n") {
          let received = match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(received) => received,
          };
          raw.extend_from_slice(&buf[..received]);
        }
        let request_line = String::from_utf8_lossy(&raw)
          .lines()
          .next()
          .unwrap_or_default()
          .to_string();
        let path = request_line.split_whitespace().nth(1).unwrap_or("/");
        let (content_type, body) = if path == "/inner.html" {
          (
            "text/html",
            "<html><body><p>SAME-ORIGIN-FRAME</p></body></html>".to_string(),
          )
        } else if path == "/data/stock" {
          ("application/json", "{\"n\":137}".to_string())
        } else if path == "/frame.html" {
          (
            "text/html",
            "<html><body><p>CROSS-ORIGIN-FRAME</p></body></html>".to_string(),
          )
        } else if path == "/cross-site.html" {
          (
            "text/html",
            "<html><body><p>CROSS-SITE-OOPIF-FRAME</p></body></html>".to_string(),
          )
        } else {
          ("text/html", body.clone())
        };
        let response = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
      }
    });
    (format!("http://{addr}"), task)
  }

  fn live_config() -> Config {
    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config.proxy_server = None;
    config.playwright_microservice_url = None;
    config
  }

  /// Run a live-browser test body on a thread with a large stack: in the
  /// debug test harness the nested CDP async state machines overflow
  /// libtest's default thread stack (STATUS_STACK_OVERFLOW).
  fn run_live<F, Fut>(make: F)
  where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Sized,
  {
    std::thread::Builder::new()
      .name("live-browser-test".to_string())
      .stack_size(64 * 1024 * 1024)
      .spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
          .enable_all()
          .build()
          .expect("live test runtime");
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
          runtime.block_on(make());
        }));
        // Dropping a current-thread runtime in the debug test harness runs
        // the drop glue of chromiumoxide's aborted handler task, which
        // overflows even a large test-thread stack. The test process exits
        // after the live suite, so leaving the runtime allocated is safe.
        std::mem::forget(runtime);
        if let Err(panic) = outcome {
          std::panic::resume_unwind(panic);
        }
      })
      .expect("spawn live test thread")
      .join()
      .expect("live test thread");
  }

  #[test]
  #[ignore = "requires a local Chrome or Chromium"]
  fn built_in_browser_flattens_same_origin_and_cross_origin_frames() {
    run_live(|| async {
      let config = live_config();
      let (cross_origin_base, cross_server) =
        html_server("<html><body><p>CROSS-ORIGIN-FRAME</p></body></html>".to_string()).await;
      let cross_origin_url = format!("{cross_origin_base}/frame.html");
      // `localhost` and `127.0.0.1` are different sites, so Chrome puts this
      // iframe in its own out-of-process iframe target (true cross-site OOPIF).
      let cross_site_url = format!(
        "{}/cross-site.html",
        cross_origin_base.replace("127.0.0.1", "localhost")
      );
      let page = format!(
        "<html><body><main><h1>Frames</h1><iframe src=\"/inner.html\"></iframe><iframe src=\"{cross_origin_url}\"></iframe><iframe src=\"{cross_site_url}\"></iframe></main></body></html>"
      );
      let (base, same_server) = html_server(page).await;
      let url = format!("{base}/page.html");
      let result = live_browser_meta(
        url.clone(),
        ScrapeOptions {
          include_frames: Some(firecrawl_types::options::IncludeFrames::Flag(true)),
          ..ScrapeOptions::default()
        },
        &config,
      )
      .await;
      let frames_off = live_browser_meta(
        url.clone(),
        ScrapeOptions {
          include_frames: Some(firecrawl_types::options::IncludeFrames::Flag(false)),
          ..ScrapeOptions::default()
        },
        &config,
      )
      .await;
      // The Rust sidecar (`BrowserService`) shares the same frame extractor.
      let service =
        crate::browser_service::BrowserService::new(&config, 1, false).expect("browser service");
      let sidecar_page = service
        .scrape(&crate::browser_service::BrowserRequest {
          url: Some(url),
          extras: BrowserExtras {
            include_frames: Some(firecrawl_types::options::IncludeFrames::Flag(true)),
            ..BrowserExtras::default()
          },
          ..Default::default()
        })
        .await;
      service.shutdown().await;
      shutdown_browser().await;
      same_server.abort();
      cross_server.abort();

      let result = result.expect("frame scrape");
      assert!(result.html.contains("SAME-ORIGIN-FRAME"), "{}", result.html);
      assert!(
        result.html.contains("CROSS-ORIGIN-FRAME"),
        "cross-origin frame content missing: {}",
        result.html
      );
      assert!(
        result.html.contains("CROSS-SITE-OOPIF-FRAME"),
        "cross-site OOPIF frame content missing: {}",
        result.html
      );
      assert!(result.html.contains("Frames"));
      assert!(
        !result.html.contains("data-fc-frame"),
        "temporary frame marker leaked: {}",
        result.html
      );
      let frames_off = frames_off.expect("frames-off scrape");
      assert!(
        !frames_off.html.contains("SAME-ORIGIN-FRAME"),
        "{}",
        frames_off.html
      );
      assert!(
        !frames_off.html.contains("CROSS-ORIGIN-FRAME"),
        "{}",
        frames_off.html
      );
      assert!(
        !frames_off.html.contains("CROSS-SITE-OOPIF-FRAME"),
        "{}",
        frames_off.html
      );
      assert!(frames_off.html.contains("Frames"));
      let sidecar_page = sidecar_page.expect("sidecar frame scrape");
      assert!(
        sidecar_page.content.contains("SAME-ORIGIN-FRAME"),
        "{}",
        sidecar_page.content
      );
      assert!(
        sidecar_page.content.contains("CROSS-ORIGIN-FRAME"),
        "sidecar cross-origin frame content missing: {}",
        sidecar_page.content
      );
      assert!(
        sidecar_page.content.contains("CROSS-SITE-OOPIF-FRAME"),
        "sidecar cross-site OOPIF frame content missing: {}",
        sidecar_page.content
      );
      assert!(
        !sidecar_page.content.contains("data-fc-frame"),
        "sidecar temporary frame marker leaked: {}",
        sidecar_page.content
      );
    });
  }

  /// A local HTTP fixture serving one fixed body at every path, with a
  /// request counter so tests can assert whether a second fetch happened.
  async fn pdf_server(
    body: Vec<u8>,
    content_type: &'static str,
  ) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
  ) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind pdf fixture");
    let addr = listener.local_addr().expect("pdf fixture address");
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&requests);
    let task = tokio::spawn(async move {
      loop {
        let Ok((mut socket, _)) = listener.accept().await else {
          break;
        };
        let mut raw = Vec::new();
        let mut buf = [0u8; 1024];
        while !raw.ends_with(b"\r\n\r\n") {
          let received = match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(received) => received,
          };
          raw.extend_from_slice(&buf[..received]);
        }
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let header = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
          body.len()
        );
        let _ = socket.write_all(header.as_bytes()).await;
        let _ = socket.write_all(&body).await;
        let _ = socket.shutdown().await;
      }
    });
    (format!("http://{addr}"), requests, task)
  }

  #[test]
  #[ignore = "requires a local Chrome or Chromium"]
  fn built_in_browser_pdf_handoff_captures_the_original_pdf_live() {
    run_live(|| async {
      let config = live_config();
      let pdf = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../scripts/parity/fx/parse-text.pdf"
      ))
      .expect("read fixture PDF");
      let (base, requests, server) = pdf_server(pdf.clone(), "application/pdf").await;
      // No `.pdf` suffix: the URL alone does not select the PDF engine, so
      // the built-in browser loads it first and hands the captured bytes off.
      let url = format!("{base}/doc");
      let result = crate::scrape(
        "live-browser-pdf".to_string(),
        url.clone(),
        ScrapeOptions {
          timeout: Some(15_000),
          formats: vec![firecrawl_types::options::Format::markdown()],
          ..ScrapeOptions::default()
        },
        InternalOptions {
          force_engine: vec![crate::meta::Engine::Playwright, crate::meta::Engine::Pdf],
          ..InternalOptions::default()
        },
        &config,
      )
      .await;
      let after_pipeline = requests.load(std::sync::atomic::Ordering::SeqCst);

      // The Rust sidecar (`BrowserService`) uses the same PDF capture path.
      let service =
        crate::browser_service::BrowserService::new(&config, 1, false).expect("browser service");
      let sidecar_page = service
        .scrape(&crate::browser_service::BrowserRequest {
          url: Some(url),
          ..Default::default()
        })
        .await;
      let after_sidecar = requests.load(std::sync::atomic::Ordering::SeqCst);
      service.shutdown().await;
      shutdown_browser().await;
      server.abort();

      assert_eq!(
        after_pipeline, 1,
        "the browser handoff must serve the PDF from captured bytes without a direct refetch"
      );
      let document = result.expect("live browser PDF handoff scrape");
      let markdown = document.markdown.expect("PDF markdown");
      assert!(markdown.contains("Quarterly Field Notes"), "{markdown}");
      assert_eq!(
        document.metadata.content_type.as_deref(),
        Some("application/pdf")
      );

      assert_eq!(
        after_sidecar, 2,
        "the sidecar scrape fetches the PDF once through the browser"
      );
      let sidecar_page = sidecar_page.expect("sidecar PDF capture");
      assert_eq!(sidecar_page.page_status_code, 200);
      assert_eq!(
        sidecar_page.content_type.as_deref(),
        Some("application/pdf")
      );
      assert!(sidecar_page.content.is_empty());
      let file = sidecar_page.file.expect("sidecar PDF file handoff");
      let bytes = base64::engine::general_purpose::STANDARD
        .decode(file.content.expect("sidecar file content"))
        .expect("base64 PDF");
      assert_eq!(bytes, pdf, "sidecar captured the original PDF bytes");
      assert!(
        sidecar_page
          .response_headers
          .as_ref()
          .is_some_and(|headers| {
            headers.iter().any(|(key, value)| {
              key.eq_ignore_ascii_case("content-length") && value == &pdf.len().to_string()
            })
          }),
        "sidecar response headers missing Content-Length: {:?}",
        sidecar_page.response_headers
      );
    });
  }

  #[test]
  #[ignore = "requires a local Chrome or Chromium"]
  fn built_in_browser_frame_markers_are_removed_from_the_live_dom() {
    run_live(|| async {
      let config = live_config();
      let (cross_origin_base, cross_server) =
        html_server("<html><body><p>CROSS-ORIGIN-FRAME</p></body></html>".to_string()).await;
      let cross_origin_url = format!("{cross_origin_base}/frame.html");
      let cross_site_url = format!(
        "{}/cross-site.html",
        cross_origin_base.replace("127.0.0.1", "localhost")
      );
      let page_html = format!(
        "<html><body><iframe src=\"/inner.html\"></iframe><iframe src=\"{cross_origin_url}\"></iframe><iframe src=\"{cross_site_url}\"></iframe></body></html>"
      );
      let (base, same_server) = html_server(page_html).await;
      let url = format!("{base}/page.html");
      let rules = ProxyRules::from_config(&config, &[]).expect("proxy rules");
      let pool = BrowserPool::new(1, 2, 5_000);
      let opened = pool
        .open(
          &rules,
          PageSettings {
            blocked_files: vec!["favicon.ico".to_string()],
            ..PageSettings::default()
          },
          Duration::from_secs(15),
        )
        .await
        .expect("open page");
      let page = &opened.page;
      apply_request_headers(page, None, false, &Url::parse(&url).expect("url"))
        .await
        .expect("request headers");
      page.goto(url.as_str()).await.expect("navigate");
      tokio::time::sleep(Duration::from_millis(300)).await;

      let first = extract_content(page, Some(true))
        .await
        .expect("first extraction");
      assert!(first.contains("SAME-ORIGIN-FRAME"), "{first}");
      assert!(first.contains("CROSS-ORIGIN-FRAME"), "{first}");
      assert!(first.contains("CROSS-SITE-OOPIF-FRAME"), "{first}");
      assert!(!first.contains("data-fc-frame"), "{first}");
      let dom = page
        .content()
        .await
        .expect("live DOM after first extraction");
      assert!(
        !dom.contains("data-fc-frame"),
        "temporary frame marker left in the live DOM: {dom}"
      );

      // A second extraction on the same page re-attaches the OOPIF target and
      // leaves the DOM clean again.
      let second = extract_content(page, Some(true))
        .await
        .expect("second extraction");
      assert!(second.contains("CROSS-SITE-OOPIF-FRAME"), "{second}");
      let dom = page
        .content()
        .await
        .expect("live DOM after second extraction");
      assert!(
        !dom.contains("data-fc-frame"),
        "temporary frame marker left in the live DOM: {dom}"
      );

      drop(opened);
      pool.shutdown().await;
      same_server.abort();
      cross_server.abort();
    });
  }

  #[test]
  #[ignore = "requires a local Chrome or Chromium"]
  fn built_in_browser_captures_screenshots_and_reports_action_failures() {
    run_live(|| async {
      let config = live_config();
      let page = "<html><body><button id=\"btn\" onclick=\"document.getElementById('count').textContent='1'\">Go</button><span id=\"count\">0</span></body></html>".to_string();
      let (base, server) = html_server(page).await;
      let url = format!("{base}/page.html");
      let result = live_browser_meta(
        url.clone(),
        ScrapeOptions {
          formats: vec![screenshot_format()],
          actions: Some(vec![
            Action::Click {
              selector: "#btn".into(),
              all: false,
            },
            Action::ExecuteJavascript {
              script: "document.getElementById('count').textContent".into(),
            },
          ]),
          ..ScrapeOptions::default()
        },
        &config,
      )
      .await;
      let failure = live_browser_meta(
        url,
        ScrapeOptions {
          actions: Some(vec![Action::Click {
            selector: "#does-not-exist".into(),
            all: false,
          }]),
          ..ScrapeOptions::default()
        },
        &config,
      )
      .await;
      shutdown_browser().await;
      server.abort();
      let result = result.expect("action scrape");
      assert!(
        result
          .screenshot
          .as_deref()
          .is_some_and(|shot| shot.starts_with("data:image/png;base64,")),
        "screenshot missing"
      );
      let actions = result.actions.expect("actions result");
      assert_eq!(actions.outcomes.len(), 2);
      assert_eq!(
        actions.javascript_returns.first().map(|ret| &ret.value),
        Some(&serde_json::json!("1"))
      );
      let failure = failure.expect_err("missing action target must fail");
      assert!(matches!(
        failure,
        ScrapeFailure::Action { ref error_code } if error_code == "BROWSER_ACTION_FAILED"
      ));
    });
  }

  #[test]
  #[ignore = "requires a local Chrome or Chromium"]
  fn built_in_browser_scrape_selects_and_captures_network_format() {
    use firecrawl_types::options::{Format, IncludeFrames, NetworkOptions, WaitFor};

    run_live(|| async {
      let config = live_config();
      // Mirrors the extensions.py network request: a delayed fetch creates
      // #loaded, a same-origin frame contributes FRAME-TEXT, and consent /
      // newsletter dialog layers are dismissed before content extraction.
      let page = r#"<!doctype html><html><body>
<main><h1>Fixture</h1><p>Measurement of railway signals at the research institute. Test data used to verify output formats.</p>
<div role="dialog" aria-label="Cookies">CONSENT-BANNER</div>
<div role="dialog" aria-label="Newsletter">SUBSCRIBE-BANNER</div>
<iframe srcdoc="<p>FRAME-TEXT</p>"></iframe>
<script>
fetch('/data/stock').then(r=>r.json()).then(v=>{
  const p=document.createElement('p'); p.id='loaded'; p.textContent='Count '+v.n; document.querySelector('main').append(p);
});
</script></main></body></html>"#.to_string();
      let (base, server) = html_server(page).await;
      let url = format!("{base}/page.html");
      let document = crate::scrape(
        "live-network".to_string(),
        url.clone(),
        ScrapeOptions {
          formats: vec![
            Format::markdown(),
            Format::Html,
            Format::Network(NetworkOptions {
              urls: vec![format!("{base}/data/*")],
            }),
          ],
          wait_for: WaitFor::Selector("#loaded".to_string()),
          include_frames: Some(IncludeFrames::Flag(true)),
          dismiss_cookies: Some(true),
          dismiss_popups: Some(true),
          only_main_content: false,
          timeout: Some(15_000),
          ..ScrapeOptions::default()
        },
        InternalOptions::default(),
        &config,
      )
      .await
      .expect("built-in browser must be selected for a network format request");
      let responses = document.network.expect("captured network responses");
      assert_eq!(responses.len(), 1, "captured responses: {responses:?}");
      assert_eq!(responses[0].url, format!("{base}/data/stock"));
      assert_eq!(responses[0].status, 200);
      assert_eq!(responses[0].encoding, "utf8");
      assert_eq!(responses[0].body, "{\"n\":137}");
      let markdown = document.markdown.as_deref().unwrap_or_default();
      assert!(markdown.contains("Count 137"), "markdown: {markdown}");
      assert!(markdown.contains("FRAME-TEXT"), "markdown: {markdown}");
      assert!(markdown.contains("Fixture"), "markdown: {markdown}");
      assert!(!markdown.contains("BANNER"), "markdown: {markdown}");

      // Network-only requests with no matching response succeed with [].
      let document = crate::scrape(
        "live-network-empty".to_string(),
        url,
        ScrapeOptions {
          formats: vec![Format::Network(NetworkOptions {
            urls: vec![format!("{base}/absent")],
          })],
          wait_for: WaitFor::Selector("#loaded".to_string()),
          timeout: Some(15_000),
          ..ScrapeOptions::default()
        },
        InternalOptions::default(),
        &config,
      )
      .await
      .expect("network-only scrape with no matches must succeed");
      assert_eq!(document.network, Some(Vec::new()));
      assert!(document.markdown.is_none());
      shutdown_browser().await;
      server.abort();
    });
  }

  #[test]
  fn unsupported_capability_redacts_sidecar_credentials_and_tokens() {
    let actions = ScrapeOptions {
      actions: Some(vec![Action::Click {
        selector: "#go".into(),
        all: false,
      }]),
      ..ScrapeOptions::default()
    };
    let Some(ScrapeFailure::ActionsNotSupported { message }) = unsupported_capability(
      &actions,
      SidecarCapabilities::base(),
      "http://user:pass@sidecar:3000/scrape?token=topsecret",
    ) else {
      panic!("expected actions-not-supported failure");
    };
    assert!(!message.contains("pass@"), "{message}");
    assert!(!message.contains("topsecret"), "{message}");
    assert!(message.contains("***"), "{message}");
    assert!(message.contains("token=redacted"), "{message}");
  }

  #[tokio::test]
  async fn sidecar_response_bodies_are_capped() {
    let (url, _recorded, server) = sidecar_fixture(
      (200, "x".repeat(200)),
      (200, r#"{"content":"ok","pageStatusCode":200}"#.into()),
    )
    .await;
    let health_url = url.replace("/scrape", "/health");
    let http = reqwest::Client::new();
    let response = http.get(&health_url).send().await.expect("health response");
    let error = read_sidecar_body(response, 16)
      .await
      .expect_err("oversized sidecar body must be rejected");
    assert!(error.contains("exceeded 16 bytes"), "{error}");
    let response = http.get(&health_url).send().await.expect("health response");
    let body = read_sidecar_body(response, 1_000)
      .await
      .expect("bounded body reads");
    assert_eq!(body.len(), 200);
    server.abort();
  }

  #[tokio::test]
  async fn sidecar_failure_body_is_not_echoed_to_callers() {
    let (url, _recorded, server) = sidecar_fixture(
      (200, r#"{"status":"healthy"}"#.into()),
      (500, r#"{"error":"secret-sidecar-detail"}"#.into()),
    )
    .await;
    let failure = scrape_url_with_microservice(&sidecar_meta(ScrapeOptions::default()), &url)
      .await
      .expect_err("500 must fail");
    let ScrapeFailure::Unknown { inner } = failure else {
      panic!("expected Unknown failure");
    };
    assert!(!inner.contains("secret-sidecar-detail"), "{inner}");
    assert!(!inner.contains("user"), "{inner}");
    assert!(inner.contains("failure status 500"), "{inner}");
    server.abort();
  }
}
