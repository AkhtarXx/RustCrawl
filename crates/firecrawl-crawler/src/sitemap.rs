//! Sitemap fetching and parsing, ported from
//! `apps/api/src/scraper/WebScraper/sitemap.ts` (`getLinksFromSitemap`) and
//! `apps/api/src/scraper/crawler/sitemap.ts` (`scrapeSitemap`), including the
//! bounded gunzip from `apps/api/src/scraper/scrapeURL/engines/utils/gunzip.ts`
//! and the bounded download from
//! `apps/api/src/scraper/scrapeURL/engines/utils/downloadFile.ts`.
//!
//! The original fetches sitemaps through the scrape pipeline
//! (`forceEngine: ["fetch"]`); this port fetches them directly over the
//! shared reqwest client, which is what that engine path does. XML parsing
//! and the recurse/process instruction split live in
//! `firecrawl_core::crawler::process_sitemap`.

use std::collections::HashSet;
use std::io::Read;
use std::time::Duration;

use firecrawl_types::ScrapeFailure;
use firecrawl_types::net::GuardedClient;
use futures::StreamExt;
use serde_json::Value;
use url::Url;

use crate::crawler::{SITEMAP_FETCH_CONCURRENCY, SITEMAP_LIMIT};
use crate::lock;

/// Upper bound on inflated gunzip output (and on the compressed download of
/// a `.gz` sitemap). Ported from `MAX_GUNZIPPED_FILE_SIZE`.
pub const MAX_GUNZIPPED_FILE_SIZE: usize = 50 * 1024 * 1024;

/// The overall sitemap-discovery timeout. Ported from `tryGetSitemap`'s
/// `timeout: 120_000` default.
pub const SITEMAP_TIMEOUT: Duration = Duration::from_secs(120);

/// Result of `scrapeSitemap`: the discovered page URLs and the child
/// sitemaps to recurse into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitemapData {
  pub urls: Vec<String>,
  pub sitemaps: Vec<String>,
}

/// Inflates a gzip payload, rejecting output past `max_output_length`.
/// Ported from `gunzipBounded`; callers may tighten the cap but it never
/// rises above `MAX_GUNZIPPED_FILE_SIZE`.
pub fn gunzip_bounded(buffer: &[u8], max_output_length: usize) -> Result<Vec<u8>, String> {
  let bounded = max_output_length.min(MAX_GUNZIPPED_FILE_SIZE);
  let cap = bounded.saturating_add(1);
  let decoder = flate2::read::GzDecoder::new(buffer);
  let mut out = Vec::new();
  match decoder.take(cap as u64).read_to_end(&mut out) {
    Ok(_) => {
      if out.len() > bounded {
        Err("The gzipped sitemap inflates past the 50 MB limit.".to_string())
      } else {
        Ok(out)
      }
    }
    Err(_) => Err("The gzipped sitemap could not be decompressed.".to_string()),
  }
}

/// Ported from `fileSizeLimitReason`.
fn file_size_limit_reason(max_size: usize) -> String {
  let mib = max_size as f64 / 1_048_576.0;
  let formatted = if mib.fract() == 0.0 {
    format!("{mib:.0}")
  } else {
    format!("{mib:.1}")
  };
  format!("File exceeds size limit of {formatted} MiB")
}

/// Downloads a body with a declared-`Content-Length` pre-check and a
/// streamed cap, like `fetchFileToBuffer`.
async fn fetch_bounded_bytes(
  client: &GuardedClient,
  url: &str,
  timeout: Duration,
  max_size: usize,
) -> Result<Vec<u8>, String> {
  let response = client
    .get(url)
    .await?
    .timeout(timeout)
    .send()
    .await
    .map_err(|error| error.to_string())?;
  if let Some(declared) = response.content_length()
    && declared > max_size as u64
  {
    return Err(file_size_limit_reason(max_size));
  }
  let mut stream = response.bytes_stream();
  let mut buffer = Vec::new();
  let mut total = 0usize;
  while let Some(chunk) = stream.next().await {
    let chunk = chunk.map_err(|error| error.to_string())?;
    total = total.saturating_add(chunk.len());
    if total > max_size {
      return Err(file_size_limit_reason(max_size));
    }
    buffer.extend_from_slice(&chunk);
  }
  Ok(buffer)
}

/// Fetches one sitemap's XML body: gunzipping `.gz` URLs, and rejecting
/// non-2xx responses or empty bodies. Ported from `getSitemapXML` /
/// `_getSitemapXMLGZ`, with `SitemapError` messages preserved verbatim.
async fn fetch_sitemap_xml(
  client: &GuardedClient,
  sitemap_url: &str,
  timeout: Duration,
) -> Result<String, ScrapeFailure> {
  const FETCH_FAILED: &str = "Failed to fetch the sitemap from the website. The request failed with an error. This usually happens when: (1) The sitemap URL is incorrect, (2) The website is blocking access to the sitemap, (3) The website is down or unreachable, or (4) The sitemap requires authentication. Error details: ";

  if sitemap_url.to_ascii_lowercase().ends_with(".gz") {
    let buffer = fetch_bounded_bytes(client, sitemap_url, timeout, MAX_GUNZIPPED_FILE_SIZE)
      .await
      .map_err(|error| ScrapeFailure::Sitemap {
        cause: Some(Value::String(error.clone())),
        message: error,
      })?;
    let inflated =
      tokio::task::spawn_blocking(move || gunzip_bounded(&buffer, MAX_GUNZIPPED_FILE_SIZE))
        .await
        .map_err(|error| {
          let detail = error.to_string();
          ScrapeFailure::Sitemap {
            message: format!("The gzipped sitemap could not be decompressed: {detail}"),
            cause: Some(Value::String(detail)),
          }
        })?
        .map_err(|message| ScrapeFailure::Sitemap {
          cause: Some(Value::String(message.clone())),
          message,
        })?;
    return Ok(String::from_utf8_lossy(&inflated).into_owned());
  }

  let response = client
    .get(sitemap_url)
    .await
    .map_err(|error| ScrapeFailure::Sitemap {
      cause: Some(Value::String(error.to_string())),
      message: format!("{FETCH_FAILED}{error}"),
    })?
    .timeout(timeout)
    .send()
    .await
    .map_err(|error| ScrapeFailure::Sitemap {
      cause: Some(Value::String(error.to_string())),
      message: format!("{FETCH_FAILED}{error}"),
    })?;
  let status = response.status();
  if !status.is_success() {
    return Err(ScrapeFailure::Sitemap {
      message: format!(
        "Failed to fetch the sitemap from the website. The server returned HTTP status code {}. This usually means: (1) The sitemap doesn't exist at this URL (404), (2) Access is forbidden (403), or (3) The server encountered an error (5xx). Verify the sitemap URL is correct and accessible.",
        status.as_u16()
      ),
      cause: Some(Value::from(status.as_u16())),
    });
  }
  let body = response
    .text()
    .await
    .map_err(|error| ScrapeFailure::Sitemap {
      cause: Some(Value::String(error.to_string())),
      message: format!("{FETCH_FAILED}{error}"),
    })?;
  if body.is_empty() {
    return Err(ScrapeFailure::Sitemap {
      message: "The sitemap fetch succeeded but returned no HTML body.".to_string(),
      cause: None,
    });
  }
  Ok(body)
}

/// The child sitemaps and page URLs of sitemap XML, split into the
/// `recurse`/`process` instructions of `processSitemap`.
///
/// The original wraps this in a JS fallback chain (xml2js) for when the NAPI
/// boundary failed; here `process_sitemap` is called in-process, so the
/// fallback tiers have no boundary left to fall back across and are not
/// ported.
pub(crate) fn parse_sitemap_urls(content: &str) -> Option<(Vec<String>, Vec<String>)> {
  let result = firecrawl_core::crawler::process_sitemap(content).ok()?;
  let mut sitemaps = Vec::new();
  let mut urls = Vec::new();
  for instruction in result.instructions {
    if instruction.action == "recurse" {
      sitemaps.extend(instruction.urls);
    } else if instruction.action == "process" {
      urls.extend(instruction.urls);
    }
  }
  Some((sitemaps, urls))
}

/// `scrapeSitemap`: fetches and parses one sitemap into its page URLs and
/// child sitemaps. Ported from `apps/api/src/scraper/crawler/sitemap.ts`;
/// the `SitemapError` messages are preserved verbatim. Loc entries that are
/// not parseable URLs surface as an error, like the original's `new URL`
/// throwing.
pub async fn scrape_sitemap(
  client: &GuardedClient,
  sitemap_url: &str,
  timeout: Duration,
) -> Result<SitemapData, ScrapeFailure> {
  let xml = fetch_sitemap_xml(client, sitemap_url, timeout).await?;
  let instructions =
    firecrawl_core::crawler::process_sitemap(&xml).map_err(|error| {
      if error.contains("XML parsing error") || error.contains("Parse sitemap error") {
        ScrapeFailure::Sitemap {
          cause: Some(Value::String(error.clone())),
          message: format!(
            "The sitemap XML could not be parsed because it contains invalid or malformed XML. This is a problem with the website's sitemap, not with your request. Details: {error}. The website owner should fix their sitemap to be valid XML. You can try using a different starting URL or the /map endpoint instead."
          ),
        }
      } else {
        ScrapeFailure::Sitemap {
          cause: Some(Value::String(error.clone())),
          message: error,
        }
      }
    })?;

  let mut data = SitemapData {
    urls: Vec::new(),
    sitemaps: Vec::new(),
  };
  for instruction in instructions.instructions {
    if instruction.action == "recurse" {
      for url in instruction.urls {
        data.sitemaps.push(valid_sitemap_url(&url)?);
      }
    } else if instruction.action == "process" {
      for url in instruction.urls {
        data.urls.push(valid_sitemap_url(&url)?);
      }
    }
  }
  Ok(data)
}

/// The original maps loc entries through `new URL(url)`, which throws on
/// invalid entries and fails the whole sitemap.
fn valid_sitemap_url(url: &str) -> Result<String, ScrapeFailure> {
  Url::parse(url)
    .map(|_| url.to_string())
    .map_err(|_| ScrapeFailure::Sitemap {
      message: format!("Invalid URL: {url}"),
      cause: None,
    })
}

/// `getLinksFromSitemap`: fetches one sitemap URL, following nested sitemap
/// indexes, and returns every page URL found in discovery order. Fetches are
/// bounded to [`SITEMAP_FETCH_CONCURRENCY`] in flight and deduped/capped by
/// `sitemaps_hit`, which the caller shares across the whole crawl. Every
/// fetch failure logs and yields nothing, like the original's catch-all.
pub async fn get_links_from_sitemap(
  client: &GuardedClient,
  sitemap_url: &str,
  sitemaps_hit: &std::sync::Mutex<HashSet<String>>,
  timeout: Duration,
) -> Vec<String> {
  let mut queue = std::collections::VecDeque::new();
  queue.push_back(sitemap_url.to_string());
  let mut found: Vec<String> = Vec::new();

  while !queue.is_empty() {
    // Fetched in batches so children of early sitemap indexes claim
    // SITEMAP_LIMIT slots before later sitemaps do.
    let mut batch = Vec::new();
    while !queue.is_empty() && batch.len() < SITEMAP_FETCH_CONCURRENCY {
      if let Some(url) = queue.pop_front() {
        batch.push(url);
      }
    }
    let fetches = batch
      .iter()
      .map(|url| fetch_one_sitemap(client, url, sitemaps_hit, timeout));
    for (children, urls) in futures::future::join_all(fetches).await {
      queue.extend(children);
      found.extend(urls);
    }
  }

  found
}

/// Fetches and parses one sitemap, after the shared `sitemaps_hit`
/// bookkeeping: over the limit and already-visited sitemaps yield nothing.
async fn fetch_one_sitemap(
  client: &GuardedClient,
  sitemap_url: &str,
  sitemaps_hit: &std::sync::Mutex<HashSet<String>>,
  timeout: Duration,
) -> (Vec<String>, Vec<String>) {
  {
    let mut hit = lock(sitemaps_hit);
    if hit.len() >= SITEMAP_LIMIT {
      tracing::debug!(
        method = "getLinksFromSitemap",
        sitemap_url,
        "Sitemap limit hit"
      );
      return (Vec::new(), Vec::new());
    }
    if !hit.insert(sitemap_url.to_string()) {
      tracing::warn!(
        method = "getLinksFromSitemap",
        sitemap_url,
        "This sitemap has already been hit."
      );
      return (Vec::new(), Vec::new());
    }
  }

  let content = match fetch_sitemap_xml(client, sitemap_url, timeout).await {
    Ok(content) => content,
    Err(failure) => {
      tracing::debug!(
        method = "getLinksFromSitemap",
        sitemap_url,
        error = %failure,
        "Failed to fetch sitemap"
      );
      return (Vec::new(), Vec::new());
    }
  };

  parse_sitemap_urls(&content).unwrap_or_default()
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Write;

  #[test]
  fn gunzip_round_trips() {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    assert!(encoder.write_all(b"<urlset></urlset>").is_ok());
    let compressed = encoder.finish().unwrap_or_default();
    assert!(!compressed.is_empty());

    let inflated = gunzip_bounded(&compressed, MAX_GUNZIPPED_FILE_SIZE);
    assert!(inflated.is_ok());
    assert_eq!(inflated.unwrap_or_default(), b"<urlset></urlset>".to_vec());
  }

  #[test]
  fn gunzip_honors_a_tightened_cap() {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    assert!(encoder.write_all(b"0123456789abcdefg").is_ok());
    let compressed = encoder.finish().unwrap_or_default();

    let message = match gunzip_bounded(&compressed, 4) {
      Err(message) => message,
      Ok(_) => String::new(),
    };
    assert!(message.contains("inflates past the 50 MB limit"));
  }

  #[test]
  fn gunzip_rejects_garbage() {
    let message = match gunzip_bounded(b"not gzip at all", MAX_GUNZIPPED_FILE_SIZE) {
      Err(message) => message,
      Ok(_) => String::new(),
    };
    assert!(message.contains("could not be decompressed"));
  }

  #[test]
  fn file_size_limit_reason_formats_mib() {
    assert_eq!(
      file_size_limit_reason(52_428_800),
      "File exceeds size limit of 50 MiB"
    );
    assert_eq!(
      file_size_limit_reason(1_572_864),
      "File exceeds size limit of 1.5 MiB"
    );
  }

  #[test]
  fn parses_urlsets_into_recurse_and_process_instructions() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://example.com/page1</loc></url>
  <url><loc>https://example.com/sitemap2.xml</loc></url>
  <url><loc>https://example.com/image.png</loc></url>
</urlset>"#;
    let (sitemaps, urls) = parse_sitemap_urls(xml).unwrap_or_default();
    assert_eq!(sitemaps, vec!["https://example.com/sitemap2.xml"]);
    assert_eq!(urls, vec!["https://example.com/page1"]);
  }

  #[test]
  fn parses_sitemap_indexes_into_recurse_instructions() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>https://example.com/sitemap1.xml</loc></sitemap>
  <sitemap><loc>https://example.com/sitemap2.xml</loc></sitemap>
</sitemapindex>"#;
    let (sitemaps, urls) = parse_sitemap_urls(xml).unwrap_or_default();
    assert_eq!(
      sitemaps,
      vec![
        "https://example.com/sitemap1.xml",
        "https://example.com/sitemap2.xml",
      ]
    );
    assert!(urls.is_empty());
  }

  #[test]
  fn unparseable_content_yields_nothing() {
    assert!(parse_sitemap_urls("not xml").is_none());
    assert!(parse_sitemap_urls("<invalid></invalid>").is_none());
  }

  #[tokio::test]
  async fn sitemap_failures_carry_typed_cause() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind fixture");
    let address = listener.local_addr().expect("fixture address");
    let server = tokio::spawn(async move {
      let (mut stream, _) = listener.accept().await?;
      let mut request = [0_u8; 1024];
      let _ = stream.read(&mut request).await?;
      stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await?;
      Ok::<_, std::io::Error>(())
    });
    let mut config = firecrawl_types::Config::from_env();
    config.allow_local_webhooks = true;
    let client = GuardedClient::new(&config, 5, false, |builder| builder);
    let failure = scrape_sitemap(
      &client,
      &format!("http://{address}/sitemap.xml"),
      Duration::from_secs(5),
    )
    .await
    .expect_err("404 is a sitemap failure");
    match failure {
      ScrapeFailure::Sitemap { message, cause } => {
        assert!(message.contains("HTTP status code 404"), "{message}");
        assert_eq!(cause, Some(Value::from(404)));
      }
      other => panic!("unexpected failure: {other:?}"),
    }
    server.await.expect("fixture task").expect("fixture server");

    let failure = valid_sitemap_url("not a url").expect_err("invalid URL");
    assert!(matches!(
      failure,
      ScrapeFailure::Sitemap { cause: None, .. }
    ));
  }
}
