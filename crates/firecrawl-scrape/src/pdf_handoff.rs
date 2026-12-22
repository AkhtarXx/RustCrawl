//! Recovery of an incomplete PDF handoff using one bounded, prefix-checked
//! retry, ported from `engines/pdf/truncatedHandoff.ts`.
//!
//! A PDF that arrives through a direct download or a browser prefetch may stop
//! short of its end-of-file marker (or short of the declared Content-Length).
//! When a direct refetch is safe, the file is downloaded again and replaces the
//! handoff only when the copy continues the original bytes exactly.

use std::future::Future;
use std::io;
use std::time::Duration;

use firecrawl_types::{ProxyUsed, ScrapeFailure};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{
  download::{self, DownloadedTempFile},
  meta::{FeatureFlag, ScrapeMeta},
  pdf::{PDF_DOWNLOAD_MAX_FILE_SIZE, TempPdf, is_pdf_buffer, sniff_pdf_header},
};

/// The PDF spec puts the end-of-file marker in the last 1024 bytes; read a
/// slightly wider tail so trailing whitespace or padding does not hide it.
const EOF_SEARCH_BYTES: u64 = 4096;

/// A PDF file handed to the engine (direct download or browser prefetch).
#[derive(Debug, Clone)]
pub(crate) struct PdfHandoff {
  pub file_path: String,
  pub url: String,
  pub status: i32,
  pub proxy_used: ProxyUsed,
  pub content_type: Option<String>,
  /// Whether this file came from a prefetch handoff that may be truncated.
  pub handoff: bool,
  /// Content-Length the source declared for the handoff body, when known.
  pub declared_content_length: Option<u64>,
}

fn has_eof(tail: &[u8]) -> bool {
  tail
    .windows(5)
    .rposition(|s| s == b"%%EOF")
    .is_some_and(|pos| {
      tail
        .iter()
        .skip(pos.saturating_add(5))
        .all(|b| b.is_ascii_whitespace() || *b == 0)
    })
}

/// Whether the file stops short of its end: fewer bytes than declared, or no
/// `%%EOF` marker with only whitespace/NUL padding after it. An incremental
/// update cut off partway leaves the previous revision's marker followed by
/// the new revision's partial objects, which also counts as truncated.
async fn is_truncated(file: &mut File, declared_content_length: Option<u64>) -> io::Result<bool> {
  let total = file.metadata().await?.len();
  if declared_content_length.is_some_and(|declared| total < declared) {
    return Ok(true);
  }
  let offset = total.saturating_sub(EOF_SEARCH_BYTES);
  file.seek(io::SeekFrom::Start(offset)).await?;
  let mut tail = vec![0; total.saturating_sub(offset) as usize];
  file.read_exact(&mut tail).await?;
  file.rewind().await?;
  Ok(!has_eof(&tail))
}

/// Compare the complete original stream against the start of its replacement.
/// The replacement must be at least as long as the original and every byte of
/// the original prefix must match.
async fn same_prefix(
  mut original: impl AsyncReadExt + Unpin,
  mut replacement: impl AsyncReadExt + Unpin,
) -> io::Result<bool> {
  let mut a = vec![0; 65536];
  let mut b = vec![0; 65536];
  loop {
    let n = original.read(&mut a).await?;
    if n == 0 {
      return Ok(true);
    }
    let Some(chunk) = b.get_mut(..n) else {
      return Ok(false);
    };
    if let Err(error) = replacement.read_exact(chunk).await {
      return if error.kind() == io::ErrorKind::UnexpectedEof {
        Ok(false)
      } else {
        Err(error)
      };
    }
    if a.get(..n) != Some(&*chunk) {
      return Ok(false);
    }
  }
}

/// A browser/proxy network setup cannot be safely replayed with a direct
/// basic request; keep the original handoff for the caller's own engine.
fn network_setup_requires_browser(meta: &ScrapeMeta, prefetch: &PdfHandoff) -> bool {
  meta.options.location.is_some()
    || prefetch.proxy_used != ProxyUsed::Basic
    || meta.feature_flags.contains(&FeatureFlag::StealthProxy)
}

fn retry_budget(meta: &ScrapeMeta) -> Duration {
  Duration::from_millis(meta.options.timeout.unwrap_or(300_000))
    .saturating_sub(meta.started.elapsed())
    .min(Duration::from_secs(10))
}

async fn remove_quietly(file_path: &str) {
  let _ = tokio::fs::remove_file(file_path).await;
}

/// `completeTruncatedHandoff`: check whether a PDF handoff was truncated
/// before the full body arrived and, when a direct refetch is safe, download
/// the file again. The refetched copy replaces the handoff only when it is a
/// PDF, extends the original prefix byte-for-byte, and is either complete or
/// longer than the truncated handoff. Every other outcome keeps the original
/// handoff untouched.
pub(crate) async fn complete_truncated_handoff<F, Fut>(
  meta: &ScrapeMeta,
  prefetch: PdfHandoff,
  max_size: u64,
  download: F,
) -> PdfHandoff
where
  F: FnOnce(ScrapeMeta, String, u64) -> Fut,
  Fut: Future<Output = Result<DownloadedTempFile, ScrapeFailure>>,
{
  if !prefetch.handoff || meta.internal.uploaded_file.is_some() {
    return prefetch;
  }
  let Ok(head) = sniff_pdf_header(&prefetch.file_path) else {
    return prefetch;
  };
  if !is_pdf_buffer(&head) {
    return prefetch;
  }
  let Ok(mut original) = File::open(&prefetch.file_path).await else {
    return prefetch;
  };
  let Ok(truncated) = is_truncated(&mut original, prefetch.declared_content_length).await else {
    return prefetch;
  };
  if !truncated {
    return prefetch;
  }
  let handoff_bytes = original
    .metadata()
    .await
    .map(|meta| meta.len())
    .unwrap_or(0);
  let declared_bytes = prefetch.declared_content_length;
  let report = |outcome: &str, refetched_bytes: Option<u64>| {
    tracing::warn!(
      event = "pdf_handoff_truncated",
      outcome,
      handoff_bytes,
      declared_bytes = ?declared_bytes,
      refetched_bytes,
      scrape_id = %meta.id,
      "PDF handoff looks truncated"
    );
  };

  if network_setup_requires_browser(meta, &prefetch) {
    report("skipped_proxy", None);
    return prefetch;
  }
  let budget = retry_budget(meta);
  if budget.is_zero() {
    report("skipped_timeout", None);
    return prefetch;
  }

  let target = if prefetch.url.is_empty() {
    meta.rewritten_url_or_url().to_string()
  } else {
    prefetch.url.clone()
  };
  let refetched = match tokio::time::timeout(budget, download(meta.clone(), target, max_size)).await
  {
    Ok(Ok(refetched)) => refetched,
    Ok(Err(_)) | Err(_) => {
      report("refetch_failed", None);
      return prefetch;
    }
  };
  // The refetched file is removed unless it is accepted below.
  let mut refetched_guard = TempPdf(refetched.path.clone());
  let refetched_bytes = tokio::fs::metadata(&refetched.path)
    .await
    .map(|meta| meta.len())
    .unwrap_or(0);
  let keep_handoff = |outcome: &str, guard: TempPdf, prefetch: PdfHandoff| {
    report(outcome, Some(refetched_bytes));
    drop(guard);
    prefetch
  };

  if !(200..300).contains(&refetched.status_code) {
    return keep_handoff("refetch_bad_status", refetched_guard, prefetch);
  }
  let Ok(head) = sniff_pdf_header(&refetched.path) else {
    return keep_handoff("refetch_not_pdf", refetched_guard, prefetch);
  };
  if !is_pdf_buffer(&head) {
    return keep_handoff("refetch_not_pdf", refetched_guard, prefetch);
  }
  let Ok(mut candidate) = File::open(&refetched.path).await else {
    return keep_handoff("refetch_failed", refetched_guard, prefetch);
  };
  // The handoff stream itself is the original prefix, even when the refetch
  // reports a different final URL after a redirect.
  let prefix_matches = original.rewind().await.is_ok()
    && same_prefix(&mut original, &mut candidate)
      .await
      .unwrap_or(false);
  if !prefix_matches {
    return keep_handoff("refetch_mismatch", refetched_guard, prefetch);
  }
  let complete = is_truncated(&mut candidate, None)
    .await
    .map(|t| !t)
    .unwrap_or(false);
  if !complete && refetched_bytes <= handoff_bytes {
    return keep_handoff("refetch_incomplete", refetched_guard, prefetch);
  }

  report(
    if complete {
      "recovered"
    } else {
      "recovered_longer"
    },
    Some(refetched_bytes),
  );
  // Accepted: the refetched temp file is now owned by the returned handoff.
  refetched_guard.0.clear();
  remove_quietly(&prefetch.file_path).await;
  PdfHandoff {
    file_path: refetched.path,
    url: if refetched.url.is_empty() {
      prefetch.url
    } else {
      refetched.url
    },
    status: refetched.status_code,
    proxy_used: ProxyUsed::Basic,
    content_type: prefetch.content_type,
    handoff: false,
    declared_content_length: None,
  }
}

async fn refetch_download(
  meta: ScrapeMeta,
  _target: String,
  max_size: u64,
) -> Result<DownloadedTempFile, ScrapeFailure> {
  download::download_file_to_temp(&meta, Some(max_size)).await
}

/// Recover an incomplete direct PDF download. Returns the replacement file and
/// its cleanup guard when the refetch extended the original stream; `None`
/// leaves the first download in place.
pub(crate) async fn recover(
  meta: &ScrapeMeta,
  first: &DownloadedTempFile,
) -> Option<(DownloadedTempFile, TempPdf)> {
  if first.status_code != 200 || meta.internal.uploaded_file.is_some() {
    return None;
  }
  let handoff = PdfHandoff {
    file_path: first.path.clone(),
    url: first.url.clone(),
    status: first.status_code,
    proxy_used: ProxyUsed::Basic,
    content_type: None,
    handoff: true,
    declared_content_length: None,
  };
  let restored =
    complete_truncated_handoff(meta, handoff, PDF_DOWNLOAD_MAX_FILE_SIZE, refetch_download).await;
  if restored.file_path == first.path {
    return None;
  }
  let guard = TempPdf(restored.file_path.clone());
  Some((
    DownloadedTempFile {
      url: restored.url,
      status_code: restored.status,
      path: restored.file_path,
    },
    guard,
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::internal::InternalOptions;
  use firecrawl_types::ScrapeOptions;

  fn full_pdf() -> Vec<u8> {
    std::fs::read(concat!(
      env!("CARGO_MANIFEST_DIR"),
      "/../../scripts/parity/fx/parse-text.pdf"
    ))
    .expect("read fixture PDF")
  }

  /// Cut off the end-of-file marker and cross-reference tail.
  fn truncated(pdf: &[u8]) -> Vec<u8> {
    let cut = pdf
      .windows(4)
      .rposition(|window| window == b"xref")
      .expect("fixture has an xref table");
    pdf[..cut.saturating_sub(1)].to_vec()
  }

  fn write_temp(name: &str, bytes: &[u8]) -> TempPdf {
    let path = std::env::temp_dir().join(format!("pdf-handoff-{}-{name}", uuid::Uuid::now_v7()));
    std::fs::write(&path, bytes).expect("write temp file");
    TempPdf(path.to_string_lossy().into_owned())
  }

  fn meta(options: ScrapeOptions) -> ScrapeMeta {
    ScrapeMeta::new(
      "handoff-test".to_string(),
      "https://example.com/doc.pdf".to_string(),
      options,
      InternalOptions::default(),
    )
  }

  fn handoff(path: &TempPdf, declared: Option<u64>) -> PdfHandoff {
    PdfHandoff {
      file_path: path.0.clone(),
      url: "https://example.com/doc.pdf".to_string(),
      status: 200,
      proxy_used: ProxyUsed::Basic,
      content_type: Some("application/pdf".to_string()),
      handoff: true,
      declared_content_length: declared,
    }
  }

  /// A downloader that writes `bytes` to a fresh temp file and returns it.
  fn downloader(
    bytes: Vec<u8>,
    url: &'static str,
    status: i32,
  ) -> impl FnOnce(
    ScrapeMeta,
    String,
    u64,
  ) -> std::future::Ready<Result<DownloadedTempFile, ScrapeFailure>> {
    let path = write_temp("refetch.pdf", &bytes);
    let temp_path = path.0.clone();
    // The caller's handoff guard owns and removes the refetched file.
    std::mem::forget(path);
    move |_, _, _| {
      std::future::ready(Ok(DownloadedTempFile {
        url: url.to_string(),
        status_code: status,
        path: temp_path.clone(),
      }))
    }
  }

  #[tokio::test]
  async fn revision_must_be_complete_and_match_the_original_prefix() -> io::Result<()> {
    assert!(has_eof(b"%PDF\n%%EOF\n\0 \r"));
    assert!(!has_eof(b"%%EOF\n2 0 obj"));
    assert!(!has_eof(b"%%EO"));
    assert!(has_eof(b"%%EOF\n2 0 obj\n%%EOF"));
    let a = vec![2; 150000];
    let mut b = a.clone();
    assert!(same_prefix(&a[..], &b[..]).await?);
    b.push(0);
    assert!(same_prefix(&a[..], &b[..]).await?);
    b[66000] = 1;
    assert!(!same_prefix(&a[..], &b[..]).await?);
    assert!(!same_prefix(&a[..], &b[..70000]).await?);
    Ok(())
  }

  #[tokio::test]
  async fn truncation_detects_missing_eof_and_short_declared_length() -> io::Result<()> {
    let pdf = full_pdf();
    let complete = write_temp("complete.pdf", &pdf);
    let short = write_temp("short.pdf", &truncated(&pdf));

    let mut file = File::open(&complete.0).await?;
    assert!(!is_truncated(&mut file, None).await?);
    assert!(!is_truncated(&mut file, Some(pdf.len() as u64)).await?);
    assert!(is_truncated(&mut file, Some(pdf.len() as u64 + 1)).await?);

    let mut file = File::open(&short.0).await?;
    assert!(is_truncated(&mut file, None).await?);
    Ok(())
  }

  #[tokio::test]
  async fn truncated_handoff_recovers_the_complete_stream() {
    let pdf = full_pdf();
    let first = write_temp("handoff.pdf", &truncated(&pdf));
    let result = complete_truncated_handoff(
      &meta(ScrapeOptions::default()),
      handoff(&first, Some(pdf.len() as u64)),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      downloader(pdf.clone(), "https://example.com/doc.pdf", 200),
    )
    .await;
    assert_ne!(result.file_path, first.0);
    assert_eq!(std::fs::read(&result.file_path).unwrap(), pdf);
    assert_eq!(result.url, "https://example.com/doc.pdf");
    assert_eq!(result.status, 200);
    assert_eq!(result.proxy_used, ProxyUsed::Basic);
    assert!(!std::path::Path::new(&first.0).exists());
    let _ = std::fs::remove_file(&result.file_path);
  }

  #[tokio::test]
  async fn changed_bytes_or_url_or_repeated_failure_keep_or_report_the_handoff() {
    let pdf = full_pdf();
    let first = write_temp("handoff-changed.pdf", &truncated(&pdf));

    // Changed bytes inside the original prefix: keep the original handoff.
    let mut changed = pdf.clone();
    changed[200] ^= 0xff;
    let result = complete_truncated_handoff(
      &meta(ScrapeOptions::default()),
      handoff(&first, None),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      downloader(changed, "https://example.com/doc.pdf", 200),
    )
    .await;
    assert_eq!(result.file_path, first.0);
    assert_eq!(std::fs::read(&result.file_path).unwrap(), truncated(&pdf));

    // Changed final URL with the same stream: the landed URL is carried.
    let result = complete_truncated_handoff(
      &meta(ScrapeOptions::default()),
      handoff(&first, None),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      downloader(pdf.clone(), "https://cdn.example.com/landed.pdf", 200),
    )
    .await;
    assert_ne!(result.file_path, first.0);
    assert_eq!(result.url, "https://cdn.example.com/landed.pdf");
    let _ = std::fs::remove_file(&result.file_path);

    // Repeated failure: the refetch is truncated again at the same length, so
    // the original handoff is kept.
    let second = truncated(&pdf);
    let result = complete_truncated_handoff(
      &meta(ScrapeOptions::default()),
      handoff(&first, None),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      downloader(second, "https://example.com/doc.pdf", 200),
    )
    .await;
    assert_eq!(result.file_path, first.0);
  }

  #[tokio::test]
  async fn skipped_or_invalid_refetches_keep_the_original_handoff() {
    let pdf = full_pdf();
    let first = write_temp("handoff-skip.pdf", &truncated(&pdf));
    let never_called = |_: ScrapeMeta,
                        _: String,
                        _: u64|
     -> std::future::Ready<Result<DownloadedTempFile, ScrapeFailure>> {
      panic!("download must not run");
    };

    // A complete handoff is left alone.
    let complete = write_temp("handoff-complete.pdf", &pdf);
    let result = complete_truncated_handoff(
      &meta(ScrapeOptions::default()),
      handoff(&complete, None),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      never_called,
    )
    .await;
    assert_eq!(result.file_path, complete.0);

    // A non-PDF body is left alone.
    let not_pdf = write_temp("handoff-html.pdf", b"<html>not a pdf</html>");
    let result = complete_truncated_handoff(
      &meta(ScrapeOptions::default()),
      handoff(&not_pdf, None),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      never_called,
    )
    .await;
    assert_eq!(result.file_path, not_pdf.0);

    // Proxy/location/stealth setups are not replayed directly.
    let mut located = meta(ScrapeOptions {
      location: Some(firecrawl_types::options::Location {
        country: Some("US".to_string()),
        languages: None,
      }),
      ..ScrapeOptions::default()
    });
    located.feature_flags.insert(FeatureFlag::StealthProxy);
    let result = complete_truncated_handoff(
      &located,
      handoff(&first, None),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      never_called,
    )
    .await;
    assert_eq!(result.file_path, first.0);

    // Non-2xx and non-PDF refetches keep the handoff.
    for (bytes, status) in [(pdf.clone(), 500), (b"<html>blocked</html>".to_vec(), 200)] {
      let result = complete_truncated_handoff(
        &meta(ScrapeOptions::default()),
        handoff(&first, None),
        PDF_DOWNLOAD_MAX_FILE_SIZE,
        downloader(bytes, "https://example.com/doc.pdf", status),
      )
      .await;
      assert_eq!(result.file_path, first.0);
    }

    // Download failures keep the handoff.
    let result = complete_truncated_handoff(
      &meta(ScrapeOptions::default()),
      handoff(&first, None),
      PDF_DOWNLOAD_MAX_FILE_SIZE,
      |_, _, _| {
        std::future::ready(Err(ScrapeFailure::Unknown {
          inner: "boom".into(),
        }))
      },
    )
    .await;
    assert_eq!(result.file_path, first.0);
  }

  // ---- end-to-end recovery through the real HTTP downloader ---------------

  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  use tokio::net::TcpListener;

  /// One scripted HTTP response: status line/headers and body bytes.
  struct ScriptedResponse {
    status_line: &'static str,
    headers: &'static str,
    body: Vec<u8>,
  }

  async fn scripted_server(
    responses: Vec<ScriptedResponse>,
  ) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let addr = listener.local_addr().expect("fixture address");
    let server = tokio::spawn(async move {
      for response in responses {
        let (mut socket, _) = listener.accept().await.expect("accept request");
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.ends_with(b"\r\n\r\n") {
          let received = socket.read(&mut buf).await.expect("read request");
          if received == 0 {
            break;
          }
          request.extend_from_slice(&buf[..received]);
        }
        let mut head = format!(
          "{}\r\n{}\r\nConnection: close\r\n\r\n",
          response.status_line, response.headers
        )
        .into_bytes();
        head.extend_from_slice(&response.body);
        let _ = socket.write_all(&head).await;
        let _ = socket.shutdown().await;
      }
    });
    (format!("http://{addr}/doc.pdf"), server)
  }

  fn config() -> firecrawl_types::Config {
    let mut config = firecrawl_types::Config::from_env();
    config.allow_local_webhooks = true;
    config.proxy_server = None;
    config
  }

  async fn first_download(
    url: &str,
    config: &firecrawl_types::Config,
  ) -> (ScrapeMeta, DownloadedTempFile, TempPdf) {
    let meta = ScrapeMeta::new(
      "handoff-http".to_string(),
      url.to_string(),
      ScrapeOptions {
        timeout: Some(5_000),
        ..ScrapeOptions::default()
      },
      InternalOptions::default(),
    )
    .with_config(config);
    let file = download::download_file_to_temp(&meta, Some(PDF_DOWNLOAD_MAX_FILE_SIZE))
      .await
      .expect("first download");
    let guard = TempPdf(file.path.clone());
    (meta, file, guard)
  }

  #[tokio::test]
  async fn recover_accepts_a_complete_refetch_and_reports_a_redirected_url() {
    let config = config();
    let pdf = full_pdf();
    let cut = truncated(&pdf);
    // First body is close-delimited (HTTP/1.0, no Content-Length) so the
    // truncated transfer completes as a short file; the refetch redirects to a
    // different final URL that serves the full body.
    let (url, server) = scripted_server(vec![
      ScriptedResponse {
        status_line: "HTTP/1.0 200 OK",
        headers: "Content-Type: application/pdf",
        body: cut.clone(),
      },
      ScriptedResponse {
        status_line: "HTTP/1.1 302 Found",
        headers: "Location: /landed.pdf",
        body: Vec::new(),
      },
      ScriptedResponse {
        status_line: "HTTP/1.1 200 OK",
        headers: "Content-Type: application/pdf",
        body: pdf.clone(),
      },
    ])
    .await;
    let (meta, first, _guard) = first_download(&url, &config).await;
    assert_eq!(first.status_code, 200);
    assert_eq!(std::fs::read(&first.path).unwrap(), cut);
    let restored = recover(&meta, &first).await.expect("refetch recovers");
    server.await.expect("fixture server");
    assert_ne!(restored.0.path, first.path);
    assert!(
      restored.0.url.ends_with("/landed.pdf"),
      "{}",
      restored.0.url
    );
    assert_eq!(std::fs::read(&restored.0.path).unwrap(), pdf);
  }

  #[tokio::test]
  async fn recover_keeps_the_first_download_when_refetch_changes_bytes_or_fails_again() {
    let config = config();
    let pdf = full_pdf();
    let cut = truncated(&pdf);

    // Changed bytes in the refetch: keep the original truncated handoff.
    let mut changed = pdf.clone();
    changed[100] ^= 0xff;
    let (url, server) = scripted_server(vec![
      ScriptedResponse {
        status_line: "HTTP/1.0 200 OK",
        headers: "Content-Type: application/pdf",
        body: cut.clone(),
      },
      ScriptedResponse {
        status_line: "HTTP/1.1 200 OK",
        headers: "Content-Type: application/pdf",
        body: changed,
      },
    ])
    .await;
    let (meta, first, _guard) = first_download(&url, &config).await;
    assert!(recover(&meta, &first).await.is_none());
    server.await.expect("fixture server");

    // Repeated truncated failure: keep the original truncated handoff.
    let (url, server) = scripted_server(vec![
      ScriptedResponse {
        status_line: "HTTP/1.0 200 OK",
        headers: "Content-Type: application/pdf",
        body: cut.clone(),
      },
      ScriptedResponse {
        status_line: "HTTP/1.1 200 OK",
        headers: "Content-Type: application/pdf",
        body: cut,
      },
    ])
    .await;
    let (meta, first, _guard) = first_download(&url, &config).await;
    assert!(recover(&meta, &first).await.is_none());
    server.await.expect("fixture server");
  }

  #[tokio::test]
  async fn scrape_pdf_recovers_a_truncated_download_end_to_end() {
    let config = config();
    let pdf = full_pdf();
    let cut = truncated(&pdf);
    let (url, server) = scripted_server(vec![
      ScriptedResponse {
        status_line: "HTTP/1.0 200 OK",
        headers: "Content-Type: application/pdf",
        body: cut,
      },
      ScriptedResponse {
        status_line: "HTTP/1.1 200 OK",
        headers: "Content-Type: application/pdf",
        body: pdf,
      },
    ])
    .await;
    let meta = ScrapeMeta::new(
      "handoff-scrape".to_string(),
      url,
      ScrapeOptions {
        timeout: Some(5_000),
        ..ScrapeOptions::default()
      },
      InternalOptions::default(),
    )
    .with_config(&config);
    let result = crate::pdf::scrape_pdf(&meta)
      .await
      .expect("recovered PDF scrape");
    server.await.expect("fixture server");
    assert!(
      result
        .markdown
        .as_deref()
        .is_some_and(|markdown| markdown.contains("Quarterly Field Notes")),
      "markdown: {:?}",
      result.markdown
    );
    assert_eq!(
      result.pdf_metadata.and_then(|metadata| metadata.num_pages),
      Some(1)
    );
  }
}
