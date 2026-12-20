//! One shared Chrome per process. Starting Chrome costs far more than opening
//! a tab, so pages share one browser and each gets a context of its own
//! (separate cookies, cache and storage), like the `browser.newContext()` per
//! request of `apps/playwright-service-ts/api.ts`. Discovery, launch switches
//! and the network guard come from `apps/local/src/browser.rs`.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chromiumoxide::Page;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::browser::BrowserContextId;
use chromiumoxide::cdp::browser_protocol::emulation::{
  MediaFeature, SetDeviceMetricsOverrideParams, SetEmulatedMediaParams,
  SetTouchEmulationEnabledParams,
};
use chromiumoxide::cdp::browser_protocol::network::{
  BlockPattern, SetBlockedUrLsParams, SetBypassServiceWorkerParams,
};
use chromiumoxide::cdp::browser_protocol::security::SetIgnoreCertificateErrorsParams;
use chromiumoxide::cdp::browser_protocol::target::{
  CreateBrowserContextParams, CreateTargetParams,
};
use firecrawl_types::admission::Admission;
use futures::StreamExt;
use tokio::sync::{Mutex, OwnedSemaphorePermit};

use crate::guard_proxy::{GuardProxy, ProxyRules};

/// Explicit executable override, `FIRECRAWL_CHROME_PATH` in apps/local.
const CHROME_PATH_ENV: &str = "FIRECRAWL_CHROME_PATH";

/// Containers cannot give Chrome the user namespaces its sandbox needs; there
/// the container is the boundary. Off unless the deployment says so.
const NO_SANDBOX_ENV: &str = "CHROME_NO_SANDBOX";

/// Standard install locations, in apps/local's order (macOS, Linux, Windows).
const FIXED_CHROME_LOCATIONS: &[&str] = &[
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/Applications/Chromium.app/Contents/MacOS/Chromium",
  "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
  "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
  "/usr/bin/google-chrome",
  "/usr/bin/google-chrome-stable",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
  "/snap/bin/chromium",
  "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
  "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
  "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
];

/// Executable names searched on `PATH`, in apps/local's order.
const PATH_EXECUTABLE_NAMES: &[&str] = &[
  "google-chrome",
  "google-chrome-stable",
  "chromium",
  "chromium-browser",
  "chrome",
];

/// Launch switches from apps/local, plus the service's
/// `disable-dev-shm-usage`: a container's /dev/shm is too small for Chrome.
const BROWSER_ARGS: &[&str] = &[
  "disable-gpu",
  "mute-audio",
  "hide-scrollbars",
  "no-default-browser-check",
  "disable-notifications",
  "disable-save-password-bubble",
  "disable-dev-shm-usage",
];

/// The service's context viewport (`createContext` in api.ts).
const DESKTOP_WINDOW: (u32, u32) = (1280, 800);

/// A phone-sized window for `mobile` requests.
const MOBILE_WINDOW: (u32, u32) = (390, 844);

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);

/// The ceiling for one DevTools command, a navigation included. The caller's
/// own timeout is normally far below it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Find a Chromium-family browser, ported from apps/local's `find_chrome`.
/// Nothing is downloaded, and `FIRECRAWL_CHROME_PATH` wins.
pub fn find_chrome() -> Option<PathBuf> {
  chrome_from_override(std::env::var_os(CHROME_PATH_ENV))
    .or_else(|| {
      FIXED_CHROME_LOCATIONS
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
    })
    .or_else(|| chrome_on_path(std::env::var_os("PATH")))
}

/// `FIRECRAWL_CHROME_PATH` wins, but only when it exists.
fn chrome_from_override(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
  let path = PathBuf::from(value?);
  path.exists().then_some(path)
}

/// The `PATH` scan of apps/local's `find_chrome`.
fn chrome_on_path(path_var: Option<std::ffi::OsString>) -> Option<PathBuf> {
  for dir in std::env::split_paths(&path_var?) {
    for name in PATH_EXECUTABLE_NAMES {
      let candidate = dir.join(name);
      if candidate.exists() {
        return Some(candidate);
      }
    }
  }
  None
}

/// Whether a local Chrome/Chromium exists. Cached: engine-enable checks run
/// on every scrape, and the scan touches the filesystem.
pub fn chrome_discoverable() -> bool {
  static DISCOVERABLE: OnceLock<bool> = OnceLock::new();
  *DISCOVERABLE.get_or_init(|| find_chrome().is_some())
}

/// The throwaway profile directory, removed with the browser.
struct Profile(PathBuf);

impl Drop for Profile {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.0);
  }
}

/// A running Chrome. Fields drop in order: the browser stops before its
/// profile and its way out to the network go away.
struct Launched {
  browser: Browser,
  handler: tokio::task::JoinHandle<()>,
  rules: ProxyRules,
  _profile: Profile,
  _proxy: GuardProxy,
}

impl Drop for Launched {
  fn drop(&mut self) {
    self.handler.abort();
  }
}

impl Launched {
  async fn start(rules: &ProxyRules) -> Result<Self, String> {
    let chrome = find_chrome().ok_or("no local Chrome/Chromium installation was found")?;
    let proxy = GuardProxy::start(rules.clone())
      .await
      .map_err(|error| format!("could not start the browser's network guard: {error}"))?;
    let profile = Profile(std::env::temp_dir().join(format!(
      "firecrawl-chrome-{}-{}",
      std::process::id(),
      uuid::Uuid::new_v4().simple()
    )));
    std::fs::create_dir_all(&profile.0)
      .map_err(|error| format!("could not create a browser profile: {error}"))?;

    let mut builder = BrowserConfig::builder()
      .chrome_executable(&chrome)
      .user_data_dir(&profile.0)
      .new_headless_mode()
      .respect_https_errors()
      .window_size(DESKTOP_WINDOW.0, DESKTOP_WINDOW.1)
      .viewport(None)
      .launch_timeout(LAUNCH_TIMEOUT)
      .request_timeout(REQUEST_TIMEOUT)
      .args(BROWSER_ARGS.iter().copied())
      .args(proxy.chrome_args());
    if std::env::var(NO_SANDBOX_ENV).is_ok_and(|value| value == "true" || value == "1") {
      builder = builder.no_sandbox();
    }
    let config = builder
      .build()
      .map_err(|error| format!("browser configuration failed: {error}"))?;
    let (browser, mut handler) = Browser::launch(config)
      .await
      .map_err(|error| format!("could not start Chrome at {}: {error}", chrome.display()))?;
    // The DevTools connection only lives while this stream is polled. It ends
    // when Chrome exits; messages chromiumoxide cannot decode do not end it.
    let handler = tokio::spawn(async move {
      while let Some(event) = handler.next().await {
        if event.is_err() {
          break;
        }
      }
    });
    tracing::info!(chrome = %chrome.display(), "Browser started");
    Ok(Self {
      browser,
      handler,
      rules: rules.clone(),
      _profile: profile,
      _proxy: proxy,
    })
  }
}

/// What differs between two pages of the same browser.
#[derive(Debug, Default)]
pub(crate) struct PageSettings {
  pub(crate) mobile: bool,
  pub(crate) viewport: Option<firecrawl_types::options::Viewport>,
  pub(crate) color_scheme: Option<firecrawl_types::options::ColorScheme>,
  pub(crate) skip_tls_verification: bool,
  /// File names this page does not load, `*` standing for anything. Nobody
  /// sees the favicon, so leaving it out is usual.
  pub(crate) blocked_files: Vec<String>,
}

/// The shared browser and the limit on its open pages.
pub(crate) struct BrowserPool {
  launched: Mutex<Option<Arc<Launched>>>,
  pages: Admission,
  queue_timeout: Duration,
}

#[derive(Debug)]
pub(crate) enum BrowserOpenError {
  Capacity,
  Failed(String),
}

impl From<String> for BrowserOpenError {
  fn from(error: String) -> Self {
    Self::Failed(error)
  }
}

impl BrowserPool {
  pub(crate) fn new(max_pages: usize, max_waiters: usize, queue_timeout_ms: u64) -> Self {
    Self {
      launched: Mutex::new(None),
      pages: Admission::new(max_pages, max_waiters),
      queue_timeout: Duration::from_millis(queue_timeout_ms),
    }
  }

  pub(crate) fn free_pages(&self) -> usize {
    self.pages.available()
  }

  pub(crate) async fn check_health(&self, rules: &ProxyRules) -> Result<(), String> {
    self.browser(rules).await.map(|_| ())
  }

  /// The running browser; started on first use, after a crash, and when the
  /// network rules changed.
  async fn browser(&self, rules: &ProxyRules) -> Result<Arc<Launched>, String> {
    let mut launched = self.launched.lock().await;
    if let Some(running) = launched.as_ref()
      && !running.handler.is_finished()
      && running.rules == *rules
    {
      return Ok(Arc::clone(running));
    }
    let started = Arc::new(Launched::start(rules).await?);
    *launched = Some(Arc::clone(&started));
    Ok(started)
  }

  /// Opens a blank page in a fresh context, waiting for a free slot.
  pub(crate) async fn open(
    &self,
    rules: &ProxyRules,
    settings: PageSettings,
    request_budget: Duration,
  ) -> Result<PooledPage, BrowserOpenError> {
    let queued = std::time::Instant::now();
    let permit = self
      .pages
      .acquire(self.queue_timeout.min(request_budget))
      .await
      .ok_or(BrowserOpenError::Capacity)?;
    tracing::debug!(
      queue_wait_ms = queued.elapsed().as_millis(),
      "Browser slot acquired"
    );
    let launched = self.browser(rules).await?;
    let failed = |error: chromiumoxide::error::CdpError| format!("could not open a tab: {error}");
    let context = launched
      .browser
      .create_browser_context(CreateBrowserContextParams::default())
      .await
      .map_err(failed)?;
    // From here on dropping `cleanup` gives the context and the slot back.
    let cleanup = Cleanup {
      held: Some((launched, context.clone(), permit)),
    };
    let mut target = CreateTargetParams::new("about:blank");
    target.browser_context_id = Some(context);
    let browser = cleanup
      .browser()
      .ok_or_else(|| BrowserOpenError::Failed("the browser is gone".to_string()))?;
    let page = browser.new_page(target).await.map_err(failed)?;

    if let Some(scheme) = settings.color_scheme {
      use firecrawl_types::options::ColorScheme;
      let value = match scheme {
        ColorScheme::Dark => "dark",
        ColorScheme::Light => "light",
      };
      page
        .execute(SetEmulatedMediaParams {
          media: None,
          features: Some(vec![MediaFeature::new("prefers-color-scheme", value)]),
        })
        .await
        .map_err(failed)?;
    }
    let (width, height) = if let Some(viewport) = settings.viewport {
      (viewport.width, viewport.height)
    } else if settings.mobile {
      MOBILE_WINDOW
    } else {
      DESKTOP_WINDOW
    };
    page
      .execute(SetDeviceMetricsOverrideParams::new(
        i64::from(width),
        i64::from(height),
        0.0,
        settings.mobile,
      ))
      .await
      .map_err(failed)?;
    if settings.mobile {
      page
        .execute(SetTouchEmulationEnabledParams::new(true))
        .await
        .map_err(failed)?;
    }
    if settings.skip_tls_verification {
      page
        .execute(SetIgnoreCertificateErrorsParams::new(true))
        .await
        .map_err(failed)?;
    }
    if !settings.blocked_files.is_empty() {
      let patterns = settings
        .blocked_files
        .iter()
        .map(|file| BlockPattern::new(format!("*://*:*/{file}"), true));
      page
        .execute(
          SetBlockedUrLsParams::builder()
            .url_patterns(patterns)
            .build(),
        )
        .await
        .map_err(failed)?;
    }
    page
      .execute(SetBypassServiceWorkerParams::new(true))
      .await
      .map_err(failed)?;
    Ok(PooledPage {
      page,
      _cleanup: cleanup,
    })
  }

  /// Stops the browser once its last page is done with it.
  pub(crate) async fn shutdown(&self) {
    self.launched.lock().await.take();
  }
}

/// A page and its context, both closed when this is dropped. That also covers
/// a caller that timed out or went away in the middle of a load.
pub(crate) struct PooledPage {
  pub(crate) page: Page,
  _cleanup: Cleanup,
}

struct Cleanup {
  held: Option<(Arc<Launched>, BrowserContextId, OwnedSemaphorePermit)>,
}

impl Cleanup {
  fn browser(&self) -> Option<&Browser> {
    self.held.as_ref().map(|(launched, ..)| &launched.browser)
  }
}

impl Cleanup {
  async fn run(mut self) {
    if let Some((launched, context, permit)) = self.held.take() {
      // Disposing a context closes its pages. The slot frees afterwards.
      if let Err(error) = launched.browser.dispose_browser_context(context).await {
        tracing::debug!(%error, "Could not dispose a browser context");
      }
      drop(permit);
    }
  }
}

impl Drop for Cleanup {
  fn drop(&mut self) {
    if let Some(held) = self.held.take()
      && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
      runtime.spawn(Self { held: Some(held) }.run());
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn chrome_override_only_counts_when_it_exists() {
    assert_eq!(chrome_from_override(None), None);
    assert_eq!(
      chrome_from_override(Some("Z:\\definitely\\not\\a\\browser.exe".into())),
      None
    );
    // An existing file is accepted as the override, like apps/local.
    let own_exe = std::env::current_exe().expect("the test binary exists");
    assert_eq!(
      chrome_from_override(Some(own_exe.clone().into_os_string())),
      Some(own_exe)
    );
  }

  #[test]
  fn chrome_is_found_on_the_path_like_apps_local() {
    let dir =
      std::env::temp_dir().join(format!("fc-chrome-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).expect("create a temp dir");
    let chromium = dir.join("chromium");
    std::fs::write(&chromium, b"").expect("create a marker file");
    let path_var = std::env::join_paths([dir.clone()]).expect("join a single dir");
    let found = chrome_on_path(Some(path_var));
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(found, Some(chromium));
    assert_eq!(chrome_on_path(None), None);
  }

  #[test]
  fn fixed_chrome_locations_cover_the_standard_installs() {
    assert!(
      FIXED_CHROME_LOCATIONS
        .contains(&"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe")
    );
    assert!(
      FIXED_CHROME_LOCATIONS
        .contains(&"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    );
    assert!(FIXED_CHROME_LOCATIONS.contains(&"/usr/bin/chromium"));
    assert!(PATH_EXECUTABLE_NAMES.contains(&"chromium-browser"));
  }
}
