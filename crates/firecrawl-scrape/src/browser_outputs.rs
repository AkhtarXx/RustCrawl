//! Browser-only controls shared between the local CDP engine and Rust sidecar.
use chromiumoxide::{
  Page,
  cdp::browser_protocol::network::{EventResponseReceived, GetResponseBodyParams, RequestId},
};
use firecrawl_types::{
  ScrapeOptions,
  document::NetworkResponse,
  options::{Format, IncludeFrames, NetworkOptions},
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

/// A file captured by a browser sidecar, the `file` field of the fire-engine
/// browser handoff response (`SpecialtyHandoffResponse` in
/// `specialtyHandler.ts`). Self-host consumes the inline base64 `content`;
/// `gcs_uri` is accepted on the wire for schema compatibility but ignored.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct BrowserFile {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub content: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub gcs_uri: Option<String>,
}

/// Whether a response `Content-Type` names a PDF (`application/pdf`,
/// optionally with parameters), like `isPdf` in `specialtyHandler.ts`.
pub(crate) fn is_pdf_content_type(content_type: Option<&str>) -> bool {
  content_type.is_some_and(|value| {
    value
      .split(';')
      .next()
      .unwrap_or_default()
      .trim()
      .eq_ignore_ascii_case("application/pdf")
  })
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct BrowserExtras {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub network: Option<NetworkOptions>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub include_frames: Option<IncludeFrames>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub dismiss_cookies: Option<bool>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub dismiss_popups: Option<bool>,
}

impl From<&ScrapeOptions> for BrowserExtras {
  fn from(options: &ScrapeOptions) -> Self {
    Self {
      network: match options.format_of_type("network") {
        Some(Format::Network(opts)) => Some(opts.clone()),
        _ => None,
      },
      include_frames: options.include_frames,
      dismiss_cookies: options.dismiss_cookies,
      dismiss_popups: options.dismiss_popups,
    }
  }
}

impl BrowserExtras {
  /// Only remove visible modal layers in the transient render. Never click
  /// consent, purchase or subscription buttons on behalf of a caller.
  pub(crate) async fn prepare(&self, page: &Page) -> Result<(), String> {
    let cookies = self.dismiss_cookies.unwrap_or(false);
    let popups = self.dismiss_popups.unwrap_or(false);
    if !cookies && !popups {
      return Ok(());
    }
    let js=r#"(() => {
      const cookies=COOKIES, popups=POPUPS;
      const nodes=document.querySelectorAll('dialog[open],[aria-modal=true],[role=dialog],[id*="cookie" i],[class*="cookie" i],[class*="popup" i],[class*="modal" i],[class*="overlay" i]');
      for (const el of nodes) {
        if (el.matches('html,body,main,article')) continue;
        const modal=el.matches('dialog[open],[aria-modal=true],[role=dialog]');
        if (!modal && !['fixed','sticky','absolute'].includes(getComputedStyle(el).position)) continue;
        const consent=/cookie|consent|gdpr/i.test([el.id,el.className,el.getAttribute('aria-label'),el.textContent.slice(0,300)].join(' '));
        if (consent ? cookies : popups) el.remove();
      }
    })()"#.replace("COOKIES",&cookies.to_string()).replace("POPUPS",&popups.to_string());
    page
      .evaluate_expression(js)
      .await
      .map_err(|e| e.to_string())?;
    Ok(())
  }

  pub(crate) async fn content(&self, page: &Page) -> Result<String, String> {
    let frames = match self.include_frames {
      Some(IncludeFrames::Flag(enabled)) => Some(enabled),
      _ => None,
    };
    Box::pin(crate::playwright::extract_content(page, frames)).await
  }
}

const MAX_RESPONSES: usize = 32;
const MAX_BODY: usize = 1024 * 1024;
const TOTAL_BYTES: usize = 4 * MAX_BODY;

struct Candidate {
  id: RequestId,
  url: String,
  status: i32,
  mime: String,
}
pub(crate) struct Capture {
  task: tokio::task::JoinHandle<()>,
  events: tokio::sync::mpsc::Receiver<Candidate>,
}

impl Drop for Capture {
  fn drop(&mut self) {
    self.task.abort();
  }
}

fn matcher(options: &NetworkOptions) -> Result<regex::RegexSet, String> {
  options.validate()?;
  let patterns = options.urls.iter().map(|glob| {
    let mut pattern = String::from("^");
    let mut wildcard = false;
    for ch in glob.chars() {
      if ch == '*' {
        if !wildcard {
          pattern.push_str(".*");
        }
        wildcard = true;
      } else {
        pattern.push_str(&regex::escape(&ch.to_string()));
        wildcard = false;
      }
    }
    pattern.push('$');
    pattern
  });
  regex::RegexSetBuilder::new(patterns)
    .size_limit(2 * 1024 * 1024)
    .build()
    .map_err(|e| e.to_string())
}

impl Capture {
  pub(crate) async fn start(
    page: &Page,
    options: &BrowserExtras,
    allow_local: bool,
  ) -> Result<Option<Self>, String> {
    let Some(options) = &options.network else {
      return Ok(None);
    };
    let patterns = matcher(options)?;
    let mut responses = page
      .event_listener::<EventResponseReceived>()
      .await
      .map_err(|e| e.to_string())?;
    let (tx, events) = tokio::sync::mpsc::channel(MAX_RESPONSES);
    let task = tokio::spawn(async move {
      while let Some(event) = responses.next().await {
        let response = &event.response;
        if !patterns.is_match(&response.url) || response.encoded_data_length > MAX_BODY as f64 {
          continue;
        }
        let Ok(url) = Url::parse(&response.url) else {
          continue;
        };
        if firecrawl_types::net::check_url_target(&url, allow_local).is_err() {
          continue;
        }
        let headers = response.headers.inner();
        if crate::playwright::header_value(headers, "content-length")
          .and_then(|s| s.parse::<usize>().ok())
          .is_some_and(|size| size > MAX_BODY)
        {
          continue;
        }
        let candidate = Candidate {
          id: event.request_id.clone(),
          url: response.url.clone(),
          status: response.status as i32,
          mime: crate::playwright::header_value(headers, "content-type")
            .unwrap_or_else(|| response.mime_type.clone()),
        };
        if tx.try_send(candidate).is_err() {
          break;
        }
      }
    });
    Ok(Some(Self { task, events }))
  }

  pub(crate) async fn finish(capture: Option<Self>, page: &Page) -> Option<Vec<NetworkResponse>> {
    let mut capture = capture?;
    let mut results = Vec::new();
    let mut size = 0_usize;
    // Limit the whole collection window, including CDP calls for unfinished requests.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
      for _ in 0..MAX_RESPONSES {
        let Ok(Some(event)) =
          tokio::time::timeout(Duration::from_millis(60), capture.events.recv()).await
        else {
          break;
        };
        let Ok(response) = page.execute(GetResponseBodyParams::new(event.id)).await else {
          continue;
        };
        let body = response.result;
        if body.body.len() > MAX_BODY {
          continue;
        }
        size = size.saturating_add(body.body.len());
        if size > TOTAL_BYTES {
          break;
        }
        results.push(NetworkResponse {
          url: event.url,
          status: event.status,
          content_type: Some(event.mime),
          body: body.body,
          encoding: if body.base64_encoded {
            "base64"
          } else {
            "utf8"
          }
          .into(),
        });
      }
    })
    .await;
    Some(results)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn network_globs_are_anchored_and_escape_regex_characters() -> Result<(), String> {
    let urls = vec!["*://example.org/v1/*?key=1".into()];
    let rx = matcher(&NetworkOptions { urls })?;
    assert!(rx.is_match("https://example.org/v1/list?key=1"));
    assert!(!rx.is_match("https://exampleXorg/v1/list?key=1"));
    assert!(!rx.is_match("https://example.org/v1/list?key=10"));
    for pattern in [
      "*",
      "data:text/foo",
      "https://",
      "https://a b",
      "http://a\nb",
    ] {
      assert!(
        matcher(&NetworkOptions {
          urls: vec![pattern.into()]
        })
        .is_err()
      );
    }
    Ok(())
  }
}
