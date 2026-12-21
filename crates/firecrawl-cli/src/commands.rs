//! Command implementations against the v2 API, mirroring the endpoints in
//! `apps/api/src/controllers/v2/{scrape,crawl,crawl-status,map,batch-scrape}.ts`
//! and the request/response shapes of
//! `apps/rust-sdk/src/{scrape,crawl,map,batch_scrape}.rs`.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use firecrawl_types::options::Format;
use firecrawl_types::{Document, ScrapeOptions};
use serde::Serialize;
use serde_json::Value;

use crate::client::FirecrawlClient;
use crate::error::CliError;
use crate::{Cli, Command, CrawlArgs, MapArgs, ScrapeArgs};

/// How often `crawl --wait` polls the status endpoint, like the SDKs' default.
const POLL_INTERVAL: Duration = Duration::from_millis(2000);

/// Runs the parsed command line against one API endpoint.
pub async fn run(cli: Cli) -> Result<(), CliError> {
  let client = FirecrawlClient::new(&cli.api_url, cli.api_key.as_deref())?;
  match cli.command {
    Command::Scrape(args) => scrape(&client, &args).await,
    Command::Crawl(args) => crawl(&client, &args).await,
    Command::Map(args) => map(&client, &args).await,
    Command::CrawlStatus { id } => crawl_status(&client, &id).await,
    Command::BatchScrape { urls } => batch_scrape(&client, &urls).await,
  }
}

// --- request bodies ---------------------------------------------------------

/// `POST /v2/scrape` body: the URL plus the scrape options flattened at the
/// top level, exactly like the original `scrapeRequestSchema`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScrapeRequest<'a> {
  url: &'a str,
  #[serde(flatten)]
  options: &'a ScrapeOptions,
}

/// `POST /v2/crawl` body: crawler fields at the top level with the per-page
/// options nested under `scrapeOptions`, like `crawlRequestSchema`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CrawlRequest<'a> {
  url: &'a str,
  #[serde(skip_serializing_if = "Option::is_none")]
  limit: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  max_discovery_depth: Option<u32>,
  scrape_options: ScrapeOptions,
}

/// `POST /v2/map` body, like `mapRequestSchema`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MapRequest<'a> {
  url: &'a str,
  #[serde(skip_serializing_if = "Option::is_none")]
  search: Option<&'a str>,
  #[serde(skip_serializing_if = "Option::is_none")]
  limit: Option<u32>,
}

/// `POST /v2/batch/scrape` body: the URLs plus flattened scrape options,
/// like `batchScrapeRequestSchema`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchScrapeRequest<'a> {
  urls: &'a [String],
  #[serde(flatten)]
  options: &'a ScrapeOptions,
}

/// Serializes a request into its JSON body, dropping fields that serialized to
/// `null` so the same body works against the Rust server and the original
/// strict zod schemas, where optional means "absent" rather than "null".
fn request_body<T: Serialize + ?Sized>(value: &T) -> Result<Value, CliError> {
  let mut body = serde_json::to_value(value)?;
  remove_null_fields(&mut body);
  Ok(body)
}

fn remove_null_fields(value: &mut Value) {
  match value {
    Value::Object(fields) => {
      fields.retain(|_, field| !field.is_null());
      for field in fields.values_mut() {
        remove_null_fields(field);
      }
    }
    Value::Array(items) => {
      for item in items.iter_mut() {
        remove_null_fields(item);
      }
    }
    _ => {}
  }
}

// --- argument mapping ------------------------------------------------------

/// Parses one `--format` entry into a [`Format`], using the wire names.
fn parse_format(name: &str) -> Result<Format, CliError> {
  match name.trim() {
    "markdown" => Ok(Format::markdown()),
    "html" => Ok(Format::Html),
    "rawHtml" | "raw-html" => Ok(Format::RawHtml),
    "rawBase64" | "raw-base64" => Ok(Format::RawBase64),
    "links" => Ok(Format::Links {
      include_text: false,
    }),
    "images" => Ok(Format::images()),
    "summary" => Ok(Format::Summary),
    other => Err(CliError::UnknownFormat(other.to_string())),
  }
}

/// Maps `scrape` arguments onto [`ScrapeOptions`] and applies the option
/// refinements from `scrapeOptionFields` client-side.
fn scrape_options(args: &ScrapeArgs) -> Result<ScrapeOptions, CliError> {
  let mut options = ScrapeOptions::default();
  if let Some(formats) = args.format.as_ref() {
    options.formats = formats
      .iter()
      .map(|name| parse_format(name))
      .collect::<Result<Vec<_>, _>>()?;
  }
  if args.only_main_content {
    options.only_main_content = true;
  }
  if args.all_content {
    options.only_main_content = false;
  }
  if let Some(timeout) = args.timeout {
    options.timeout = Some(timeout);
  }
  if args.markdown && !options.has_format("markdown") {
    options.formats.push(Format::markdown());
  }
  options.validate().map_err(CliError::InvalidOptions)?;
  Ok(options)
}

// --- commands ---------------------------------------------------------------

/// `scrape`: scrape one URL and print the resulting document.
async fn scrape(client: &FirecrawlClient, args: &ScrapeArgs) -> Result<(), CliError> {
  let options = scrape_options(args)?;
  let body = request_body(&ScrapeRequest {
    url: args.url.as_str(),
    options: &options,
  })?;
  let response = client.post_json("/scrape", &body).await?;
  print_warning(&response);

  let data = response
    .get("data")
    .ok_or_else(|| CliError::InvalidResponse("scrape response has no data".to_string()))?;
  if args.markdown {
    let document: Document = serde_json::from_value(data.clone())?;
    let markdown = document.markdown.ok_or(CliError::MissingMarkdown)?;
    println!("{markdown}");
  } else {
    print_json(data)?;
  }
  Ok(())
}

/// `crawl`: start a crawl, optionally wait for it like the SDKs do and dump
/// one markdown file per page.
async fn crawl(client: &FirecrawlClient, args: &CrawlArgs) -> Result<(), CliError> {
  let body = request_body(&CrawlRequest {
    url: args.url.as_str(),
    limit: args.limit,
    max_discovery_depth: args.max_depth,
    scrape_options: ScrapeOptions::default(),
  })?;
  let start = client.post_json("/crawl", &body).await?;
  print_warning(&start);
  let id = start
    .get("id")
    .and_then(Value::as_str)
    .ok_or_else(|| CliError::InvalidResponse("crawl response has no id".to_string()))?
    .to_string();

  // Without --wait the caller follows up with crawl-status; --out needs the
  // finished pages, so it implies --wait.
  if !args.wait && args.out.is_none() {
    print_json(&start)?;
    return Ok(());
  }

  let status = wait_for_crawl(client, &id).await?;
  match args.out.as_deref() {
    Some(dir) => {
      let written = write_markdown_files(&status, dir)?;
      eprintln!("wrote {written} pages to {}", dir.display());
    }
    None => print_json(&status)?,
  }
  Ok(())
}

/// Polls `GET /v2/crawl/{id}` every two seconds until the crawl finishes,
/// printing progress along the way like the SDKs' crawl helpers.
async fn wait_for_crawl(client: &FirecrawlClient, id: &str) -> Result<Value, CliError> {
  loop {
    let status = client.get_json(&format!("/crawl/{id}")).await?;
    let state = status
      .get("status")
      .and_then(Value::as_str)
      .ok_or_else(|| CliError::InvalidResponse("crawl status has no status".to_string()))?;
    match state {
      "completed" => return collect_pages(client, status).await,
      "failed" | "cancelled" => {
        let message = status
          .get("error")
          .and_then(Value::as_str)
          .unwrap_or("the crawl ended without a result");
        return Err(CliError::CrawlEnded {
          status: state.to_string(),
          message: message.to_string(),
        });
      }
      _ => {
        let completed = status.get("completed").and_then(Value::as_u64).unwrap_or(0);
        let total = status.get("total").and_then(Value::as_u64).unwrap_or(0);
        eprintln!("crawl {id}: {state} ({completed}/{total} pages)");
        tokio::time::sleep(POLL_INTERVAL).await;
      }
    }
  }
}

/// Merges every `next` page of results into one status document, pinned to
/// the API origin like the SDK's `get_crawl_status` pagination.
async fn collect_pages(client: &FirecrawlClient, mut status: Value) -> Result<Value, CliError> {
  let mut documents = status
    .get("data")
    .and_then(Value::as_array)
    .cloned()
    .unwrap_or_default();
  let mut next = status
    .get("next")
    .and_then(Value::as_str)
    .map(|next| next.to_string());

  while let Some(next_url) = next {
    let page = client.get_next_page(&next_url).await?;
    if let Some(page_documents) = page.get("data").and_then(Value::as_array) {
      documents.extend(page_documents.iter().cloned());
    }
    next = page.get("next").and_then(Value::as_str).map(str::to_string);
  }

  let Some(object) = status.as_object_mut() else {
    return Err(CliError::InvalidResponse(
      "crawl status is not a JSON object".to_string(),
    ));
  };
  object.insert("data".to_string(), Value::Array(documents));
  object.remove("next");
  Ok(status)
}

/// `map`: discover a site's URLs and print them one per line.
async fn map(client: &FirecrawlClient, args: &MapArgs) -> Result<(), CliError> {
  let body = request_body(&MapRequest {
    url: args.url.as_str(),
    search: args.search.as_deref(),
    limit: args.limit,
  })?;
  let response = client.post_json("/map", &body).await?;
  print_warning(&response);

  // The API returns `links` as `MapDocument` objects; older servers return
  // plain strings, and the envelope contract also allows `data`.
  let links = response
    .get("links")
    .and_then(Value::as_array)
    .or_else(|| response.get("data").and_then(Value::as_array))
    .ok_or_else(|| CliError::InvalidResponse("map response has no links".to_string()))?;

  for link in links {
    let url = link
      .as_str()
      .map(|url| url.to_string())
      .or_else(|| link.get("url").and_then(Value::as_str).map(str::to_string));
    if let Some(url) = url {
      println!("{url}");
    }
  }
  Ok(())
}

/// `crawl-status`: print the raw status document of a crawl.
async fn crawl_status(client: &FirecrawlClient, id: &str) -> Result<(), CliError> {
  let status = client.get_json(&format!("/crawl/{id}")).await?;
  print_warning(&status);
  print_json(&status)
}

/// `batch-scrape`: enqueue a list of URLs as one batch job.
async fn batch_scrape(client: &FirecrawlClient, urls: &[String]) -> Result<(), CliError> {
  let options = ScrapeOptions::default();
  let body = request_body(&BatchScrapeRequest {
    urls,
    options: &options,
  })?;
  let response = client.post_json("/batch/scrape", &body).await?;
  print_warning(&response);
  print_json(&response)
}

// --- output helpers --------------------------------------------------------

/// Prints an envelope-level `warning` to stderr, where it cannot corrupt the
/// JSON or URL lines on stdout.
fn print_warning(response: &Value) {
  if let Some(warning) = response.get("warning").and_then(Value::as_str) {
    eprintln!("warning: {warning}");
  }
}

fn print_json(value: &Value) -> Result<(), CliError> {
  println!("{}", serde_json::to_string_pretty(value)?);
  Ok(())
}

/// Writes one markdown file per document into `dir`, named after the page URL.
fn write_markdown_files(status: &Value, dir: &Path) -> Result<usize, CliError> {
  let data = status
    .get("data")
    .and_then(Value::as_array)
    .ok_or_else(|| CliError::InvalidResponse("crawl status has no data".to_string()))?;
  std::fs::create_dir_all(dir)?;

  let mut used: HashMap<String, u32> = HashMap::new();
  let mut written: usize = 0;
  for entry in data {
    let document: Document = serde_json::from_value(entry.clone())?;
    let markdown = document.markdown.clone().unwrap_or_default();
    let source = document
      .url
      .as_deref()
      .or(document.metadata.source_url.as_deref())
      .unwrap_or("page");
    let name = unique_file_name(&sanitize_file_stem(source), &mut used);
    std::fs::write(dir.join(name), markdown)?;
    written = written.saturating_add(1);
  }
  Ok(written)
}

/// Flattens a URL into a filename stem: keeps alphanumerics plus `.`, `-` and
/// `_`, collapses every other character into a single dash and caps the
/// length so paths stay manageable.
fn sanitize_file_stem(source: &str) -> String {
  let mut stem = String::new();
  let mut dash = false;
  for character in source.chars().take(120) {
    if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
      stem.push(character);
      dash = false;
    } else if !dash && !stem.is_empty() {
      stem.push('-');
      dash = true;
    }
  }
  let stem = stem.trim_matches('-').to_string();
  if stem.is_empty() {
    "page".to_string()
  } else {
    stem
  }
}

/// Deduplicates identical stems by appending `-2`, `-3`, ...
fn unique_file_name(stem: &str, used: &mut HashMap<String, u32>) -> String {
  let count = used.entry(stem.to_string()).or_insert(0);
  *count = count.saturating_add(1);
  if *count <= 1 {
    format!("{stem}.md")
  } else {
    format!("{stem}-{count}.md")
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use clap::Parser;

  fn scrape_args(
    format: Option<Vec<String>>,
    only_main_content: bool,
    all_content: bool,
    markdown: bool,
    timeout: Option<u64>,
  ) -> ScrapeArgs {
    ScrapeArgs {
      url: "https://example.com".to_string(),
      format,
      only_main_content,
      all_content,
      markdown,
      timeout,
    }
  }

  #[test]
  fn default_scrape_options_match_the_api_defaults() -> Result<(), CliError> {
    let args = scrape_args(None, false, false, false, None);
    let options = scrape_options(&args)?;
    assert_eq!(options.formats, vec![Format::markdown()]);
    assert!(options.only_main_content);
    assert_eq!(options.timeout, None);
    Ok(())
  }

  #[test]
  fn comma_separated_formats_split_into_formats() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::try_parse_from([
      "firecrawl-cli",
      "scrape",
      "https://example.com",
      "--format",
      "markdown,html,rawHtml",
    ])?;
    let Command::Scrape(args) = cli.command else {
      return Err("expected the scrape subcommand".into());
    };
    let options = scrape_options(&args)?;
    assert_eq!(
      options.formats,
      vec![Format::markdown(), Format::Html, Format::RawHtml]
    );
    Ok(())
  }

  #[test]
  fn all_content_turns_off_main_content() -> Result<(), CliError> {
    let args = scrape_args(None, false, true, false, None);
    let options = scrape_options(&args)?;
    assert!(!options.only_main_content);
    Ok(())
  }

  #[test]
  fn markdown_output_requests_markdown() -> Result<(), CliError> {
    let args = scrape_args(Some(vec!["html".to_string()]), false, false, true, None);
    let options = scrape_options(&args)?;
    assert!(options.has_format("markdown"));
    assert!(options.has_format("html"));
    Ok(())
  }

  #[test]
  fn unknown_formats_are_rejected() {
    let args = scrape_args(Some(vec!["lasers".to_string()]), false, false, false, None);
    assert!(matches!(
      scrape_options(&args),
      Err(CliError::UnknownFormat(name)) if name == "lasers"
    ));
  }

  #[test]
  fn short_timeouts_are_rejected_client_side() {
    let args = scrape_args(None, false, false, false, Some(500));
    assert!(matches!(
      scrape_options(&args),
      Err(CliError::InvalidOptions(_))
    ));
  }

  #[test]
  fn scrape_body_flattens_options_beside_the_url() -> Result<(), CliError> {
    let args = scrape_args(
      Some(vec!["html".to_string()]),
      false,
      true,
      false,
      Some(5000),
    );
    let options = scrape_options(&args)?;
    let body = request_body(&ScrapeRequest {
      url: args.url.as_str(),
      options: &options,
    })?;
    assert_eq!(
      body.get("url"),
      Some(&serde_json::json!("https://example.com"))
    );
    assert_eq!(
      body.get("formats"),
      Some(&serde_json::json!([{"type": "html"}]))
    );
    assert_eq!(body.get("onlyMainContent"), Some(&serde_json::json!(false)));
    assert_eq!(body.get("timeout"), Some(&serde_json::json!(5000)));
    assert_eq!(body.get("parsers"), None);
    Ok(())
  }

  #[test]
  fn crawl_body_carries_limit_and_depth() -> Result<(), CliError> {
    let body = request_body(&CrawlRequest {
      url: "https://example.com",
      limit: Some(50),
      max_discovery_depth: Some(3),
      scrape_options: ScrapeOptions::default(),
    })?;
    assert_eq!(
      body.get("url"),
      Some(&serde_json::json!("https://example.com"))
    );
    assert_eq!(body.get("limit"), Some(&serde_json::json!(50)));
    assert_eq!(body.get("maxDiscoveryDepth"), Some(&serde_json::json!(3)));
    let scrape_options = body
      .get("scrapeOptions")
      .ok_or_else(|| CliError::InvalidResponse("no scrapeOptions".to_string()))?;
    assert_eq!(
      scrape_options.get("formats"),
      Some(&serde_json::json!([{"type": "markdown"}]))
    );
    assert_eq!(scrape_options.get("parsers"), None);
    Ok(())
  }

  #[test]
  fn crawl_body_omits_unset_crawler_fields() -> Result<(), CliError> {
    let body = request_body(&CrawlRequest {
      url: "https://example.com",
      limit: None,
      max_discovery_depth: None,
      scrape_options: ScrapeOptions::default(),
    })?;
    assert!(body.get("limit").is_none());
    assert!(body.get("maxDiscoveryDepth").is_none());
    Ok(())
  }

  #[test]
  fn map_body_omits_unset_fields() -> Result<(), CliError> {
    let body = request_body(&MapRequest {
      url: "https://example.com",
      search: None,
      limit: None,
    })?;
    assert!(body.get("search").is_none());
    assert!(body.get("limit").is_none());

    let body = request_body(&MapRequest {
      url: "https://example.com",
      search: Some("docs"),
      limit: Some(20),
    })?;
    assert_eq!(body.get("search"), Some(&serde_json::json!("docs")));
    assert_eq!(body.get("limit"), Some(&serde_json::json!(20)));
    Ok(())
  }

  #[test]
  fn batch_body_flattens_default_options() -> Result<(), CliError> {
    let urls = vec![
      "https://example.com".to_string(),
      "https://example.org".to_string(),
    ];
    let options = ScrapeOptions::default();
    let body = request_body(&BatchScrapeRequest {
      urls: &urls,
      options: &options,
    })?;
    assert_eq!(
      body.get("urls"),
      Some(&serde_json::json!([
        "https://example.com",
        "https://example.org"
      ]))
    );
    assert_eq!(
      body.get("formats"),
      Some(&serde_json::json!([{"type": "markdown"}]))
    );
    Ok(())
  }

  #[test]
  fn file_stems_are_sanitized() {
    assert_eq!(
      sanitize_file_stem("https://example.com/docs/intro/?q=1"),
      "https-example.com-docs-intro-q-1"
    );
    assert_eq!(sanitize_file_stem("///"), "page");
  }

  #[test]
  fn duplicate_stems_are_numbered() {
    let mut used: HashMap<String, u32> = HashMap::new();
    assert_eq!(unique_file_name("a", &mut used), "a.md");
    assert_eq!(unique_file_name("a", &mut used), "a-2.md");
    assert_eq!(unique_file_name("a", &mut used), "a-3.md");
    assert_eq!(unique_file_name("b", &mut used), "b.md");
  }
}
