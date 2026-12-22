//! Crawler-option generation from a natural-language prompt, ported from
//! `generateCrawlerOptionsFromPrompt` in
//! `apps/api/src/scraper/scrapeURL/transformers/llmExtract.ts`.
//!
//! The original asks the default extraction model (with the
//! `gpt-4.1-mini` retry model) to turn a prompt — usually the prompt
//! `buildPromptWithWebsiteStructure` already enriched with discovered site
//! URLs — into the subset of crawler options relevant to the request. It
//! iterates three temperatures but never sends them (the `temperature`
//! argument of the original's call is commented out), so the three attempts
//! are identical requests, and any attempt that fails falls through to the
//! next; when every attempt fails the function throws the plain `Error` the
//! controllers translate into the "Failed to process natural language
//! prompt" response.
//!
//! Cost tracking and telemetry (`costTracking.addCall`, `metadata.functionId
//! = "generateCrawlerOptionsFromPrompt"`) ride along in the original with no
//! self-host-visible effect and are not ported.

use crate::extract::{
  CompletionMode, CompletionRequest, DEFAULT_EXTRACT_MODEL, RETRY_MODEL, generate_completions,
};
use firecrawl_types::{Config, ScrapeFailure};
use serde_json::Value;

/// The system prompt of `generateCrawlerOptionsFromPrompt`, verbatim from
/// `llmExtract.ts` (including the `sitemap: "skip" | "include"` line, which
/// does not list `"only"`).
pub const CRAWLER_OPTIONS_SYSTEM_PROMPT: &str = r#"You are a web crawler configuration expert. Generate crawler options based on natural language instructions.

Available crawler options:
- includePaths: string[] - URL pathname regex patterns that include matching URLs in the crawl. Only the paths that match the specified patterns will be included in the response. For example, if you set "includePaths": ["blog/.*"] for the base URL firecrawl.dev, only results matching that pattern will be included, such as https://www.firecrawl.dev/blog/firecrawl-launch-week-1-recap.
- excludePaths: string[] - URL pathname regex patterns that exclude matching URLs from the crawl. For example, if you set "excludePaths": ["blog/.*"] for the base URL firecrawl.dev, any results matching that pattern will be excluded, such as https://www.firecrawl.dev/blog/firecrawl-launch-week-1-recap.
- maxDepth: number - Maximum absolute depth to crawl from the base of the entered URL. Basically, the max number of slashes the pathname of a scraped URL may contain. Default: 10
- maxDiscoveryDepth: number - Maximum depth to crawl based on discovery order. The root site and sitemapped pages has a discovery depth of 0. For example, if you set it to 1, and you set ignoreSitemap, you will only crawl the entered URL and all URLs that are linked on that page.
- crawlEntireDomain: boolean - Allows the crawler to follow internal links to sibling or parent URLs, not just child paths. false: Only crawls deeper (child) URLs. → e.g. /features/feature-1 → /features/feature-1/tips ✅ → Won't follow /pricing or / ❌. true: Crawls any internal links, including siblings and parents. → e.g. /features/feature-1 → /pricing, /, etc. ✅. Use true for broader internal coverage beyond nested paths. Default: false
- allowExternalLinks: boolean - Allows the crawler to follow links to external websites. Default: false
- allowSubdomains: boolean - Allows the crawler to follow links to subdomains of the main domain. Default: false
- sitemap: "skip" | "include" - Whether to ignore sitemap. Default: "include"
- ignoreQueryParameters: boolean - Do not re-scrape the same path with different (or none) query parameters. Default: false
- deduplicateSimilarURLs: boolean - Whether to deduplicate similar URLs
- delay: number - Delay in seconds between scrapes. This helps respect website rate limits.
- limit: number - Maximum number of pages to crawl. Default limit is 10000.

Return a JSON object with only the relevant options for the user's request. Don't include options that aren't relevant to the instruction. Focus on the most important options that directly address the user's intent."#;

/// Port of `generateCrawlerOptionsFromPrompt` from `llmExtract.ts`: up to
/// three identical structured-output attempts (the original's temperature
/// list is never sent), returning the generated options object. The final
/// failure maps to [`ScrapeFailure::Unknown`] — a plain error with no
/// declared HTTP status, so the controllers answer with their
/// "Failed to process natural language prompt" bodies exactly like the
/// original's uncaught `Error`.
pub async fn generate_crawler_options_from_prompt(
  config: &Config,
  prompt: &str,
) -> Result<Value, ScrapeFailure> {
  // Different temperatures to try — never sent (see the module docs).
  let temperatures = [0.0, 0.1, 0.3];
  let mut last_error: Option<String> = None;

  for temperature in temperatures {
    let request = CompletionRequest {
      model: DEFAULT_EXTRACT_MODEL.to_string(),
      retry_model: RETRY_MODEL.to_string(),
      prompt: Some(format!("Generate crawler options for: {prompt}")),
      system_prompt: Some(CRAWLER_OPTIONS_SYSTEM_PROMPT.to_string()),
      schema: None,
      markdown: String::new(),
      mode: CompletionMode::Object,
      reasoning_effort: None,
      metadata: [
        ("module".to_string(), serde_json::json!("crawl")),
        (
          "method".to_string(),
          serde_json::json!("generateCrawlerOptionsFromPrompt"),
        ),
      ]
      .into_iter()
      .collect(),
      timeout: None,
      abort_signal: None,
      retry_delays: None,
    };
    match generate_completions(config, request).await {
      Ok(output) => match output.extract {
        // The original throws "generateObject returned undefined result"
        // inside generateCompletions when the object call yields nothing;
        // surface the same failure text on this attempt.
        Some(extract) => return Ok(extract),
        None => {
          last_error = Some("generateObject returned undefined result".to_string());
          tracing::warn!(
            temperature,
            "Crawler options generation attempt produced no result"
          );
        }
      },
      Err(error) => {
        last_error = Some(error.message());
        tracing::warn!(
          temperature,
          error = %error,
          "Crawler options generation attempt failed"
        );
      }
    }
  }

  Err(failure_after_attempts(last_error.as_deref()))
}

/// The thrown message of the original's final `Error`, which the controllers
/// log and swallow into their own user-facing bodies.
fn failure_after_attempts(last_error: Option<&str>) -> ScrapeFailure {
  ScrapeFailure::Unknown {
    inner: format!(
      "Failed to generate crawler options after all attempts. Last error: {}",
      last_error.unwrap_or_default()
    ),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn system_prompt_is_verbatim() {
    // Spot-checks against the original prompt text.
    assert!(CRAWLER_OPTIONS_SYSTEM_PROMPT.starts_with(
      "You are a web crawler configuration expert. Generate crawler options based on natural language instructions."
    ));
    assert!(CRAWLER_OPTIONS_SYSTEM_PROMPT.contains(
      "- includePaths: string[] - URL pathname regex patterns that include matching URLs in the crawl."
    ));
    assert!(CRAWLER_OPTIONS_SYSTEM_PROMPT.contains(
      "- sitemap: \"skip\" | \"include\" - Whether to ignore sitemap. Default: \"include\""
    ));
    assert!(CRAWLER_OPTIONS_SYSTEM_PROMPT.ends_with(
      "Return a JSON object with only the relevant options for the user's request. Don't include options that aren't relevant to the instruction. Focus on the most important options that directly address the user's intent."
    ));
  }

  #[test]
  fn failure_message_matches_the_original_error() {
    let failure = failure_after_attempts(Some("boom"));
    match &failure {
      ScrapeFailure::Unknown { inner } => assert_eq!(
        inner,
        "Failed to generate crawler options after all attempts. Last error: boom"
      ),
      other => panic!("unexpected failure: {other}"),
    }
    // No declared HTTP status: the controllers' plain 400 path handles it,
    // like the original's unclassed Error.
    assert!(failure.http_status().is_none());
    assert_eq!(
      failure.code().map(|code| code.as_str()),
      Some("UNKNOWN_ERROR")
    );
  }
}
