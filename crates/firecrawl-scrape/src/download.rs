//! File downloads for the pdf and document engines, ported from
//! `apps/api/src/scraper/scrapeURL/engines/utils/downloadFile.ts`.
//!
//! The undici proxy-tunnel classification
//! (`fetchFileGuardingProxyFailure`/`isProxyFetchFailure`) guards the cloud
//! deployment's proxy infrastructure and has no self-host equivalent, so it
//! is not ported; downloads go through the scrape's shared reqwest client.

use std::time::Duration;

use firecrawl_types::ScrapeFailure;
use firecrawl_types::net::GuardedSendError;

use crate::meta::ScrapeMeta;

/// One mebibyte, as a const so the size-limit reason never needs runtime
/// arithmetic.
const MIB: u64 = 1024 * 1024;

/// `fileSizeLimitReason`: the message carried by `UnsupportedFileError` when
/// a download exceeds its cap.
pub fn file_size_limit_reason(max_size: u64) -> String {
  let whole = max_size / MIB;
  let remainder = max_size % MIB;
  if remainder == 0 {
    format!("File exceeds size limit of {whole} MiB")
  } else {
    // The original renders one decimal via toFixed(1); the fractional case
    // never occurs with the shipped 50 MiB cap.
    format!(
      "File exceeds size limit of {whole}.{} MiB",
      remainder.saturating_mul(10) / MIB
    )
  }
}

/// What a completed download produced, from `fetchFileToBuffer`'s return.
#[derive(Debug, Clone)]
pub struct DownloadedFile {
  /// The URL the response finally landed on, after redirects.
  pub url: String,
  pub status_code: i32,
  pub content_type: Option<String>,
  pub bytes: Vec<u8>,
}

/// A download written to a uniquely named temporary file, from
/// `downloadFile`'s return. The caller owns cleanup after processing, like
/// the original.
#[derive(Debug, Clone)]
pub struct DownloadedTempFile {
  pub url: String,
  pub status_code: i32,
  pub path: String,
}

/// `fetchFileToBuffer`: GET the URL into memory, enforcing `max_size` via
/// the declared content length and the bytes actually read. The response
/// status is deliberately not checked — a 404 HTML body is the caller's to
/// classify, exactly like the original.
pub async fn fetch_file_to_buffer(
  meta: &ScrapeMeta,
  max_size: Option<u64>,
) -> Result<DownloadedFile, ScrapeFailure> {
  let mut response = start_download(meta, meta.rewritten_url_or_url()).await?;
  check_content_length(&response, max_size)?;

  let mut bytes: Vec<u8> = Vec::new();
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|error| classify_download_error(&GuardedSendError::from(error), meta))?
  {
    if let Some(max_size) = max_size
      && (bytes.len() as u64).saturating_add(chunk.len() as u64) > max_size
    {
      return Err(ScrapeFailure::unsupported_file(&file_size_limit_reason(
        max_size,
      )));
    }
    bytes.extend_from_slice(&chunk);
  }

  Ok(DownloadedFile {
    url: response.url().to_string(),
    status_code: response.status().as_u16() as i32,
    content_type: response_content_type(&response),
    bytes,
  })
}

/// `downloadFile`: GET the URL, streaming the body into a uniquely named
/// temporary file. The file is removed when the download fails; on success
/// the caller must delete it after processing (the original's `finally`).
pub async fn download_file_to_temp(
  meta: &ScrapeMeta,
  max_size: Option<u64>,
) -> Result<DownloadedTempFile, ScrapeFailure> {
  let url = meta.rewritten_url_or_url().to_string();
  download_file_to_temp_at(meta, &url, max_size).await
}

/// `downloadFile` for an explicit target URL (the PDF handoff refetch uses
/// the prefetched final URL rather than the requested URL).
pub(crate) async fn download_file_to_temp_at(
  meta: &ScrapeMeta,
  url: &str,
  max_size: Option<u64>,
) -> Result<DownloadedTempFile, ScrapeFailure> {
  // Keep this guard live across the await so cancellation also unlinks a partial file.
  let mut guard = crate::pdf::TempPdf(temp_file_path(meta)?);
  let file = write_download_to_temp(meta, url, &guard.0, max_size).await?;
  guard.0.clear();
  Ok(file)
}

/// `tempFile-${id}--${uuid()}` under the system temp dir, like the original.
fn temp_file_path(meta: &ScrapeMeta) -> Result<String, ScrapeFailure> {
  let name = format!("tempFile-{}--{}", meta.id, uuid::Uuid::now_v7());
  std::env::temp_dir()
    .join(name)
    .into_os_string()
    .into_string()
    .map_err(|_| ScrapeFailure::Unknown {
      inner: "the temporary directory path is not valid UTF-8".to_string(),
    })
}

async fn start_download(meta: &ScrapeMeta, url: &str) -> Result<reqwest::Response, ScrapeFailure> {
  let mut request = meta
    .http_client()
    .get(url)
    .await
    .map_err(|inner| ScrapeFailure::Unknown { inner })?;
  for (name, value) in meta.options.headers.iter().flatten() {
    request = request.header(name, value);
  }
  if let Some(timeout) = meta.options.timeout {
    request = request.timeout(Duration::from_millis(timeout));
  }
  request
    .send()
    .await
    .map_err(|error| classify_download_error(&error, meta))
}

async fn write_download_to_temp(
  meta: &ScrapeMeta,
  url: &str,
  path: &str,
  max_size: Option<u64>,
) -> Result<DownloadedTempFile, ScrapeFailure> {
  use tokio::io::AsyncWriteExt;

  let mut response = start_download(meta, url).await?;
  check_content_length(&response, max_size)?;

  let mut file = tokio::fs::File::create(path)
    .await
    .map_err(|error| ScrapeFailure::Unknown {
      inner: format!("Failed to create the temporary file: {error}"),
    })?;

  let mut written: u64 = 0;
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|error| classify_download_error(&GuardedSendError::from(error), meta))?
  {
    if let Some(max_size) = max_size {
      written = written.saturating_add(chunk.len() as u64);
      if written > max_size {
        return Err(ScrapeFailure::unsupported_file(&file_size_limit_reason(
          max_size,
        )));
      }
    }
    file
      .write_all(&chunk)
      .await
      .map_err(|error| ScrapeFailure::Unknown {
        inner: format!("Failed to write to the temporary file: {error}"),
      })?;
  }

  // Tokio's `write_all` can return before the data reaches the filesystem.
  // The PDF engine reads the file through a separate synchronous handle
  // immediately after this function returns, so without an explicit flush
  // the header sniff can see a partial file on fast single-chunk responses.
  file.flush().await.map_err(|error| ScrapeFailure::Unknown {
    inner: format!("Failed to flush the temporary file: {error}"),
  })?;

  Ok(DownloadedTempFile {
    url: response.url().to_string(),
    status_code: response.status().as_u16() as i32,
    path: path.to_string(),
  })
}

/// `checkContentLength`: reject a response that already declares more than
/// the cap before reading its body.
fn check_content_length(
  response: &reqwest::Response,
  max_size: Option<u64>,
) -> Result<(), ScrapeFailure> {
  let Some(max_size) = max_size else {
    return Ok(());
  };
  let declared = response
    .headers()
    .get(reqwest::header::CONTENT_LENGTH)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.trim().parse::<u64>().ok());
  if declared.is_some_and(|declared| declared > max_size) {
    return Err(ScrapeFailure::unsupported_file(&file_size_limit_reason(
      max_size,
    )));
  }
  Ok(())
}

fn response_content_type(response: &reqwest::Response) -> Option<String> {
  response
    .headers()
    .get(reqwest::header::CONTENT_TYPE)
    .and_then(|value| value.to_str().ok())
    .map(str::to_string)
}

/// `mapUndiciError`: transport failures map onto the original's error
/// taxonomy — timeouts and refused/unreachable connections become `SiteError`
/// codes, DNS failures `DNSResolutionError`, TLS certificate failures
/// `SSLError`, and connection resets `ERR_CONNECTION_RESET`. Anything else
/// stays an unexpected engine error.
fn classify_download_error(error: &GuardedSendError, meta: &ScrapeMeta) -> ScrapeFailure {
  if error.is_timeout() {
    return ScrapeFailure::site("ERR_TIMED_OUT");
  }
  let causes = error.causes();
  let lowered = causes.to_ascii_lowercase();
  // The guard refuses inside DNS resolution or while following a redirect,
  // which is not a DNS failure.
  if error.is_refused() || causes.contains(firecrawl_types::net::INSECURE_CONNECTION) {
    let inner = if causes.is_empty() {
      error.to_string()
    } else {
      causes
    };
    return ScrapeFailure::Unknown { inner };
  }
  if lowered.contains("refused") || lowered.contains("unreachable") {
    return ScrapeFailure::site("ERR_CONNECT_REFUSED");
  }
  if lowered.contains("dns") || lowered.contains("resolve") || lowered.contains("lookup") {
    let hostname = url::Url::parse(meta.rewritten_url_or_url())
      .ok()
      .and_then(|parsed| parsed.host_str().map(str::to_string))
      .unwrap_or_default();
    return ScrapeFailure::DnsResolution { hostname };
  }
  if lowered.contains("tls") || lowered.contains("certificate") || lowered.contains("rustls") {
    return ScrapeFailure::ssl(
      meta.options.skip_tls_verification,
      meta.internal.zero_data_retention_active(),
    );
  }
  if lowered.contains("reset")
    || lowered.contains("broken pipe")
    || lowered.contains("connection closed")
    || lowered.contains("aborted")
  {
    return ScrapeFailure::site("ERR_CONNECTION_RESET");
  }
  ScrapeFailure::Unknown {
    inner: if causes.is_empty() {
      error.to_string()
    } else {
      format!("{error}: {causes}")
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn parses_a_pdf_when_the_server_writes_the_body_once() {
    use crate::internal::InternalOptions;
    use firecrawl_types::{Config, ScrapeOptions};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let pdf = include_bytes!("../../../scripts/parity/fx/parse-text.pdf");
    let listener = TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let addr = listener.local_addr().expect("fixture address");
    let server = tokio::spawn(async move {
      let (mut socket, _) = listener.accept().await.expect("accept request");
      let mut request = Vec::new();
      let mut buf = [0; 1024];
      while !request.ends_with(b"\r\n\r\n") {
        let received = socket.read(&mut buf).await.expect("read request");
        assert!(received > 0, "client closed before sending the request");
        request.extend(buf.iter().take(received));
      }
      let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        pdf.len()
      )
      .into_bytes();
      response.extend_from_slice(pdf);
      socket.write_all(&response).await.expect("write fixture");
    });
    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config.proxy_server = None;
    let meta = ScrapeMeta::new(
      "flush-test".to_string(),
      format!("http://{addr}/fixture.pdf"),
      ScrapeOptions {
        timeout: Some(5_000),
        ..ScrapeOptions::default()
      },
      InternalOptions::default(),
    )
    .with_config(&config);

    let result = crate::pdf::scrape_pdf(&meta)
      .await
      .expect("parse fixture PDF");
    server.await.expect("fixture response");
    assert_eq!(result.status_code, 200);
    assert_eq!(result.pdf_metadata.and_then(|pdf| pdf.num_pages), Some(1));
    assert!(
      result
        .markdown
        .expect("extracted text")
        .contains("Quarterly Field Notes"),
      "expected PDF text was not extracted"
    );
  }

  #[test]
  fn file_size_reason_renders_like_the_original() {
    const FIFTY_MIB: u64 = 50 * MIB;
    const ONE_MIB: u64 = MIB;
    const THREE_AND_HALF_MIB: u64 = 3 * MIB + MIB / 2;

    assert_eq!(
      file_size_limit_reason(FIFTY_MIB),
      "File exceeds size limit of 50 MiB"
    );
    assert_eq!(
      file_size_limit_reason(ONE_MIB),
      "File exceeds size limit of 1 MiB"
    );
    assert_eq!(
      file_size_limit_reason(0),
      "File exceeds size limit of 0 MiB"
    );
    assert_eq!(
      file_size_limit_reason(THREE_AND_HALF_MIB),
      "File exceeds size limit of 3.5 MiB"
    );
  }

  #[test]
  fn temp_file_path_lives_in_the_temp_dir_with_the_job_id() {
    use crate::internal::InternalOptions;
    use firecrawl_types::ScrapeOptions;

    let meta = ScrapeMeta::new(
      "job-42".to_string(),
      "https://example.com/doc.pdf".to_string(),
      ScrapeOptions::default(),
      InternalOptions::default(),
    );
    let path = temp_file_path(&meta).expect("temp path");
    let file_name = std::path::Path::new(&path)
      .file_name()
      .and_then(|name| name.to_str())
      .expect("file name");
    assert!(file_name.starts_with("tempFile-job-42--"));
    assert_eq!(
      std::path::Path::new(&path).parent(),
      Some(std::env::temp_dir().as_path())
    );
  }
}
