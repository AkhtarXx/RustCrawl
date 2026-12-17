//! `firecrawl-cli`: a command-line client for the Firecrawl v2 API.
//!
//! Ports the command surface of the `firecrawl-cli` npm package
//! (github.com/firecrawl/cli) — scrape, crawl, map, crawl-status and
//! batch-scrape — onto the HTTP API served by `firecrawl-server`, in the
//! command style of the `apps/local` binary. Errors print to stderr as
//! `error: <message>` and exit with status 1; successful output is
//! pretty-printed JSON (or markdown/URL lines) on stdout.

mod client;
mod commands;
mod error;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
  name = "firecrawl-cli",
  version,
  about = "Scrape, crawl and map websites through the Firecrawl API",
  long_about = None
)]
struct Cli {
  /// Firecrawl API URL
  #[arg(
    long,
    global = true,
    env = "FIRECRAWL_API_URL",
    default_value = "http://127.0.0.1:3002"
  )]
  api_url: String,

  /// API key sent as a Bearer token
  #[arg(long, global = true, env = "FIRECRAWL_API_KEY")]
  api_key: Option<String>,

  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
  /// Scrape a single URL and print the resulting document
  Scrape(ScrapeArgs),
  /// Crawl a website by following its links
  Crawl(CrawlArgs),
  /// List a site's URLs without scraping them
  Map(MapArgs),
  /// Show the status and results of a crawl
  CrawlStatus {
    /// Crawl ID
    id: String,
  },
  /// Scrape a list of URLs as one batch job
  BatchScrape {
    /// URLs to scrape
    #[arg(required = true)]
    urls: Vec<String>,
  },
}

#[derive(Args, Debug)]
struct ScrapeArgs {
  /// URL to scrape
  url: String,

  /// Output formats, comma-separated: markdown, html, rawHtml, rawBase64, links, images, summary
  #[arg(long, value_delimiter = ',')]
  format: Option<Vec<String>>,

  /// Keep only the main content (the default)
  #[arg(long, conflicts_with = "all_content")]
  only_main_content: bool,

  /// Keep the whole page, including navigation and footers
  #[arg(long)]
  all_content: bool,

  /// Print only the markdown instead of the JSON document
  #[arg(long)]
  markdown: bool,

  /// Per-page timeout in milliseconds
  #[arg(long)]
  timeout: Option<u64>,
}

#[derive(Args, Debug)]
struct CrawlArgs {
  /// URL to start crawling from
  url: String,

  /// Maximum number of pages to crawl
  #[arg(long)]
  limit: Option<u32>,

  /// Maximum link depth to follow from the start URL
  #[arg(long)]
  max_depth: Option<u32>,

  /// Wait for the crawl to finish and print its results
  #[arg(long)]
  wait: bool,

  /// Write one markdown file per page to this directory (implies --wait)
  #[arg(long)]
  out: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct MapArgs {
  /// URL to map
  url: String,

  /// Only return URLs containing this text
  #[arg(long)]
  search: Option<String>,

  /// Maximum number of URLs to return
  #[arg(long)]
  limit: Option<u32>,
}

fn main() -> ExitCode {
  let cli = Cli::parse();
  let runtime = match tokio::runtime::Builder::new_multi_thread()
    .enable_all()
    .build()
  {
    Ok(runtime) => runtime,
    Err(error) => {
      eprintln!("error: {error}");
      return ExitCode::FAILURE;
    }
  };

  if let Err(error) = runtime.block_on(commands::run(cli)) {
    eprintln!("error: {error}");
    return ExitCode::FAILURE;
  }
  ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn global_flags_parse_after_the_subcommand() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::try_parse_from([
      "firecrawl-cli",
      "crawl",
      "https://example.com",
      "--api-url",
      "http://localhost:9999",
      "--wait",
      "--limit",
      "5",
      "--max-depth",
      "2",
      "--out",
      "pages",
    ])?;
    assert_eq!(cli.api_url, "http://localhost:9999");
    let Command::Crawl(args) = cli.command else {
      return Err("expected the crawl subcommand".into());
    };
    assert_eq!(args.limit, Some(5));
    assert_eq!(args.max_depth, Some(2));
    assert!(args.wait);
    assert_eq!(args.out, Some(PathBuf::from("pages")));
    Ok(())
  }

  #[test]
  fn conflicting_content_flags_are_rejected() {
    let result = Cli::try_parse_from([
      "firecrawl-cli",
      "scrape",
      "https://example.com",
      "--only-main-content",
      "--all-content",
    ]);
    assert!(result.is_err());
  }
}
