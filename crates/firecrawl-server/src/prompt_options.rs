//! Crawl prompt → crawler options, ported from
//! `apps/api/src/controllers/v2/crawl-prompt-options.ts`
//! (`parsePromptCrawlerOptions`, `shouldApplyPromptOption`,
//! `applyPromptCrawlerOptions`), the `buildPromptWithWebsiteStructure`
//! helper of `apps/api/src/lib/map-utils.ts`, the crawl-side
//! `generateCrawlerOptionsFromPrompt` call of
//! `apps/api/src/controllers/v2/crawl.ts` /
//! `apps/api/src/controllers/v2/crawl-params-preview.ts` (through the
//! [`firecrawl_llm`] port), and the deprecation notice of
//! `apps/api/src/lib/crawl-params-preview-deprecation.ts`.
//!
//! The prompt flow: enhance the user prompt with a sample of the site's URL
//! structure (a sitemap map limited to 50 links, exactly the
//! `getMapResults` call both controllers make), ask the LLM for crawler
//! options, then overlay the generated options onto the request's options
//! — only for fields the caller did not explicitly send (`null` counts as
//! unset), and only values that parse as the option's type.

use axum::http::{HeaderName, HeaderValue, header};
use firecrawl_crawler::{Crawler, CrawlerOptions};
use firecrawl_types::Config;
use serde_json::{Map, Value, json};

use crate::controllers::{SitemapMode, apply_map_scope, parse_sitemap_mode};
use crate::middleware::ApiError;
use crate::responses::MapDocument;

// ---------------------------------------------------------------------------
// buildPromptWithWebsiteStructure (lib/map-utils.ts).
// ---------------------------------------------------------------------------

/// How many of the discovered URLs the enhanced prompt lists
/// (`websiteUrls.slice(0, 120)` in map-utils.ts).
const PROMPT_URL_SAMPLE: usize = 120;

/// `buildPromptWithWebsiteStructure`: map the site (sitemap included, the
/// map limit capping discovery), scope the results the way `getMapResults`
/// does for this call (`ignoreQueryParameters` default true,
/// `filterByPath: false`, no external links), and append the URL-structure
/// section to the prompt. The original catches every map failure and
/// falls back to the plain prompt; this port's crawler sitemap path is
/// infallible, so the fallback reduces to the invalid-URL guard.
pub async fn build_prompt_with_website_structure(
  config: &Config,
  base_prompt: &str,
  url: &str,
  limit: usize,
  include_subdomains: bool,
) -> (String, Vec<String>) {
  if url::Url::parse(url).is_err() {
    tracing::warn!("Failed to get website structure for prompt enhancement");
    return (base_prompt.to_string(), Vec::new());
  }

  // `getMapResults({ url, limit, includeSubdomains, crawlerOptions:
  // { sitemap: "include" }, allowExternalLinks: false, filterByPath: false,
  // ... })` — every other crawler option keeps its default.
  let options = CrawlerOptions {
    limit: u32::try_from(limit).unwrap_or(u32::MAX),
    ..CrawlerOptions::default()
  };
  let crawler = Crawler::new(config.clone(), url.to_string(), options);
  let links = crawler.get_links_from_sitemap(false).await;

  let documents: Vec<MapDocument> = links
    .into_iter()
    .map(|link| MapDocument {
      url: link,
      title: None,
      description: None,
    })
    .collect();
  let scoped = apply_map_scope(
    documents,
    url,
    true, // ignoreQueryParameters defaults on in getMapResults
    include_subdomains,
    false, // filterByPath: false
    false, // allowExternalLinks: false
  );
  let mut website_urls: Vec<String> = scoped.into_iter().map(|document| document.url).collect();
  website_urls.truncate(limit);

  let sample = website_urls.len().min(PROMPT_URL_SAMPLE);
  let prompt = format!(
    "{base_prompt}\n\n--- WEBSITE STRUCTURE ---\nThe website has the following URL structure ({} URLs found, here is a sample of the first {sample} URLs):\n{}\n\nBased on this structure and the user's request, generate appropriate crawler options.",
    website_urls.len(),
    website_urls
      .iter()
      .take(PROMPT_URL_SAMPLE)
      .map(String::as_str)
      .collect::<Vec<_>>()
      .join("\n")
  );
  (prompt, website_urls)
}

// ---------------------------------------------------------------------------
// The LLM call (crawl.ts / crawl-params-preview.ts).
// ---------------------------------------------------------------------------

/// `toJsonObject` from `controllers/v2/crawl.ts` (`jsonRecordSchema`):
/// the value when it is a JSON object, `{}` otherwise.
fn to_json_object(value: Value) -> Value {
  if value.is_object() {
    value
  } else {
    Value::Object(Map::new())
  }
}

/// The server-side helper for the crawl-side prompt call: the LLM generates
/// the crawler options for the (already enhanced) prompt. Errors surface as
/// [`ApiError::Scrape`] so the controllers can apply the original's
/// two-tier rendering — the error-class HTTP response where one is
/// declared, otherwise their plain "Failed to process natural language
/// prompt" 400.
pub async fn crawl_prompt_options(config: &Config, prompt: &str) -> Result<Value, ApiError> {
  let generated = firecrawl_llm::generate_crawler_options_from_prompt(config, prompt)
    .await
    .map_err(ApiError::from)?;
  Ok(to_json_object(generated))
}

// ---------------------------------------------------------------------------
// PromptCrawlerOptions (controllers/v2/crawl-prompt-options.ts).
// ---------------------------------------------------------------------------

/// `PromptCrawlerOptions`: the overlay-carried subset of crawler options a
/// prompt can generate, `None` for every field the LLM did not produce
/// (or produced in the wrong shape — the original's `softOptional`
/// fields drop those).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PromptCrawlerOptions {
  pub include_paths: Option<Vec<String>>,
  pub exclude_paths: Option<Vec<String>>,
  pub max_depth: Option<f64>,
  pub max_discovery_depth: Option<f64>,
  pub crawl_entire_domain: Option<bool>,
  pub allow_external_links: Option<bool>,
  pub allow_subdomains: Option<bool>,
  pub sitemap: Option<SitemapMode>,
  pub ignore_query_parameters: Option<bool>,
  pub deduplicate_similar_urls: Option<bool>,
  pub regex_on_full_url: Option<bool>,
  pub delay: Option<f64>,
  pub limit: Option<f64>,
}

/// `softOptional(z.array(z.string()))`: an array of strings, else dropped.
fn soft_string_list(value: Option<&Value>, field: &str) -> Option<Vec<String>> {
  match value {
    Some(Value::Array(items)) if items.iter().all(Value::is_string) => Some(
      items
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect(),
    ),
    other => {
      if other.is_some() {
        tracing::warn!(
          field,
          "Dropping prompt-generated crawler option with the wrong shape"
        );
      }
      None
    }
  }
}

/// `softOptional(z.number())`.
fn soft_number(value: Option<&Value>, field: &str) -> Option<f64> {
  match value {
    Some(number) if number.is_number() => number.as_f64(),
    other => {
      if other.is_some() {
        tracing::warn!(
          field,
          "Dropping prompt-generated crawler option with the wrong shape"
        );
      }
      None
    }
  }
}

/// `softOptional(z.boolean())`.
fn soft_bool(value: Option<&Value>, field: &str) -> Option<bool> {
  match value {
    Some(Value::Bool(flag)) => Some(*flag),
    other => {
      if other.is_some() {
        tracing::warn!(
          field,
          "Dropping prompt-generated crawler option with the wrong shape"
        );
      }
      None
    }
  }
}

/// `softOptional(z.enum(["skip", "include", "only"]))`.
fn soft_sitemap(value: Option<&Value>) -> Option<SitemapMode> {
  value
    .and_then(Value::as_str)
    .and_then(parse_sitemap_mode)
    .or_else(|| {
      if value.is_some() {
        tracing::warn!(
          field = "sitemap",
          "Dropping prompt-generated crawler option with the wrong shape"
        );
      }
      None
    })
}

/// `parsePromptCrawlerOptions`: parse the LLM's raw output, retaining only
/// the valid defined fields.
pub fn parse_prompt_crawler_options(raw: &Value) -> PromptCrawlerOptions {
  let get = |key: &str| raw.get(key).filter(|value| !value.is_null());
  PromptCrawlerOptions {
    include_paths: soft_string_list(get("includePaths"), "includePaths"),
    exclude_paths: soft_string_list(get("excludePaths"), "excludePaths"),
    max_depth: soft_number(get("maxDepth"), "maxDepth"),
    max_discovery_depth: soft_number(get("maxDiscoveryDepth"), "maxDiscoveryDepth"),
    crawl_entire_domain: soft_bool(get("crawlEntireDomain"), "crawlEntireDomain"),
    allow_external_links: soft_bool(get("allowExternalLinks"), "allowExternalLinks"),
    allow_subdomains: soft_bool(get("allowSubdomains"), "allowSubdomains"),
    sitemap: soft_sitemap(get("sitemap")),
    ignore_query_parameters: soft_bool(get("ignoreQueryParameters"), "ignoreQueryParameters"),
    deduplicate_similar_urls: soft_bool(get("deduplicateSimilarURLs"), "deduplicateSimilarURLs"),
    regex_on_full_url: soft_bool(get("regexOnFullURL"), "regexOnFullURL"),
    // `z.number().positive().max(60)`: out-of-range delays drop.
    delay: soft_number(get("delay"), "delay").filter(|delay| *delay > 0.0 && *delay <= 60.0),
    limit: soft_number(get("limit"), "limit"),
  }
}

/// `shouldApplyPromptOption`: the generated object carries the key and the
/// pre-schema request body did not set it (or set it nullish).
pub fn should_apply_prompt_option(
  generated: &Value,
  pre_normalized_body: &Value,
  key: &str,
) -> bool {
  let has_own = matches!(generated, Value::Object(map) if map.contains_key(key));
  if !has_own {
    return false;
  }
  match pre_normalized_body.get(key) {
    None | Some(Value::Null) => true,
    Some(_) => false,
  }
}

/// `applyPromptCrawlerOptions`: overlay valid prompt-generated options onto
/// the target when the caller left them unset. Field order follows the
/// original.
pub fn apply_prompt_crawler_options(
  target: &mut PromptCrawlerOptions,
  prompt_generated_options: &Value,
  pre_normalized_body: &Value,
) {
  let parsed = parse_prompt_crawler_options(prompt_generated_options);
  let should =
    |key: &str| should_apply_prompt_option(prompt_generated_options, pre_normalized_body, key);

  if should("includePaths") && parsed.include_paths.is_some() {
    target.include_paths = parsed.include_paths.clone();
  }
  if should("excludePaths") && parsed.exclude_paths.is_some() {
    target.exclude_paths = parsed.exclude_paths.clone();
  }
  if should("maxDiscoveryDepth") && parsed.max_discovery_depth.is_some() {
    target.max_discovery_depth = parsed.max_discovery_depth;
  }
  if should("maxDepth") && parsed.max_depth.is_some() {
    target.max_depth = parsed.max_depth;
  }
  if should("limit") && parsed.limit.is_some() {
    target.limit = parsed.limit;
  }
  if should("crawlEntireDomain") && parsed.crawl_entire_domain.is_some() {
    target.crawl_entire_domain = parsed.crawl_entire_domain;
  }
  if should("allowExternalLinks") && parsed.allow_external_links.is_some() {
    target.allow_external_links = parsed.allow_external_links;
  }
  if should("allowSubdomains") && parsed.allow_subdomains.is_some() {
    target.allow_subdomains = parsed.allow_subdomains;
  }
  if should("sitemap") && parsed.sitemap.is_some() {
    target.sitemap = parsed.sitemap;
  }
  if should("deduplicateSimilarURLs") && parsed.deduplicate_similar_urls.is_some() {
    target.deduplicate_similar_urls = parsed.deduplicate_similar_urls;
  }
  if should("ignoreQueryParameters") && parsed.ignore_query_parameters.is_some() {
    target.ignore_query_parameters = parsed.ignore_query_parameters;
  }
  if should("regexOnFullURL") && parsed.regex_on_full_url.is_some() {
    target.regex_on_full_url = parsed.regex_on_full_url;
  }
  if should("delay") && parsed.delay.is_some() {
    target.delay = parsed.delay;
  }
}

/// The prompt-generated fields that actually apply, as wire-shaped JSON
/// entries in the overlay order — used to annotate the crawl response's
/// `finalCrawlerOptions`.
pub fn applied_prompt_options(
  prompt_generated_options: &Value,
  pre_normalized_body: &Value,
) -> Map<String, Value> {
  let parsed = parse_prompt_crawler_options(prompt_generated_options);
  let should =
    |key: &str| should_apply_prompt_option(prompt_generated_options, pre_normalized_body, key);
  // The original echoes the generated values as plain JS numbers: integral
  // values serialize without a decimal point (JSON.stringify(3) is "3", not
  // "3.0").
  let number = |value: Option<f64>| -> Option<Value> {
    value.map(|value| {
      if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        json!(value as i64)
      } else {
        json!(value)
      }
    })
  };
  let mut applied = Map::new();
  let mut set = |key: &'static str, value: Option<Value>| {
    if should(key)
      && let Some(value) = value
    {
      applied.insert(key.to_string(), value);
    }
  };
  set(
    "includePaths",
    parsed.include_paths.clone().map(|value| json!(value)),
  );
  set(
    "excludePaths",
    parsed.exclude_paths.clone().map(|value| json!(value)),
  );
  set("maxDiscoveryDepth", number(parsed.max_discovery_depth));
  set("maxDepth", number(parsed.max_depth));
  set("limit", number(parsed.limit));
  set(
    "crawlEntireDomain",
    parsed.crawl_entire_domain.map(|value| json!(value)),
  );
  set(
    "allowExternalLinks",
    parsed.allow_external_links.map(|value| json!(value)),
  );
  set(
    "allowSubdomains",
    parsed.allow_subdomains.map(|value| json!(value)),
  );
  set("sitemap", parsed.sitemap.map(|mode| json!(mode.as_str())));
  set(
    "deduplicateSimilarURLs",
    parsed.deduplicate_similar_urls.map(|value| json!(value)),
  );
  set(
    "ignoreQueryParameters",
    parsed.ignore_query_parameters.map(|value| json!(value)),
  );
  set(
    "regexOnFullURL",
    parsed.regex_on_full_url.map(|value| json!(value)),
  );
  set("delay", number(parsed.delay));
  applied
}

// ---------------------------------------------------------------------------
// The path-pattern check on the merged options (crawl.ts → lib/crawl-regex.ts).
// ---------------------------------------------------------------------------

/// The merged include/exclude choice for the path-pattern check: the
/// prompt-generated value when it applies, the request's otherwise.
fn effective_pattern_field(
  prompt_generated_options: &Value,
  pre_normalized_body: &Value,
  request_value: &Value,
  key: &str,
) -> Option<Value> {
  if should_apply_prompt_option(prompt_generated_options, pre_normalized_body, key) {
    prompt_generated_options.get(key).cloned()
  } else {
    Some(request_value.clone())
  }
}

/// `collectPathPatternIssues` on the merged fields: the shape check first
/// (prompt-generated values arrive as raw JSON), then the caps, budget and
/// regex-syntax checks the crawler crate ports from `lib/crawl-regex.ts`.
pub fn merged_path_pattern_issues(
  prompt_generated_options: Option<&Value>,
  pre_normalized_body: &Value,
  request_include: &Value,
  request_exclude: &Value,
) -> Vec<String> {
  let Some(generated) = prompt_generated_options else {
    let as_strings = |value: &Value| -> Vec<String> {
      value
        .as_array()
        .map(|items| {
          items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<String>>()
        })
        .unwrap_or_default()
    };
    return firecrawl_crawler::options::validate_path_patterns(
      &as_strings(request_include),
      &as_strings(request_exclude),
    );
  };

  let mut shape_issues: Vec<String> = Vec::new();
  let mut as_patterns = |value: Option<Value>, field: &str| -> Vec<String> {
    match value {
      None | Some(Value::Null) => Vec::new(),
      Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect(),
      Some(_) => {
        shape_issues.push(format!("{field} must be an array of strings."));
        Vec::new()
      }
    }
  };
  let include = as_patterns(
    effective_pattern_field(
      generated,
      pre_normalized_body,
      request_include,
      "includePaths",
    ),
    "includePaths",
  );
  let exclude = as_patterns(
    effective_pattern_field(
      generated,
      pre_normalized_body,
      request_exclude,
      "excludePaths",
    ),
    "excludePaths",
  );
  if !shape_issues.is_empty() {
    return shape_issues;
  }
  if include.is_empty() && exclude.is_empty() {
    return Vec::new();
  }
  firecrawl_crawler::options::validate_path_patterns(&include, &exclude)
}

// ---------------------------------------------------------------------------
// The params-preview deprecation notice (lib/crawl-params-preview-deprecation.ts).
// ---------------------------------------------------------------------------

/// `CRAWL_PARAMS_PREVIEW_DEPRECATION.message`.
pub const CRAWL_PARAMS_PREVIEW_DEPRECATION_MESSAGE: &str = "POST /v2/crawl/params-preview is deprecated. Send the same prompt to POST /v2/crawl instead: its response includes the crawl options generated from the prompt. That starts a billed crawl, so set a low limit to check the options first.";
/// `CRAWL_PARAMS_PREVIEW_DEPRECATION.replacement`.
pub const CRAWL_PARAMS_PREVIEW_REPLACEMENT: &str = "/v2/crawl";
/// `CRAWL_PARAMS_PREVIEW_DEPRECATION.deprecatedAt` (an RFC 9745
/// structured date).
pub const CRAWL_PARAMS_PREVIEW_DEPRECATED_AT: &str = "@1796947200";

/// `quoteWarningText`: escape the message the way the original's
/// `replaceAll` chain does — backslashes doubled, then quotes escaped —
/// and wrap it in double quotes.
pub fn quote_warning_text(text: &str) -> String {
  format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The precomputed `Warning` header value (`299 - "<message>"`), valid as a
/// static because the deprecation message contains no backslash or quote.
pub const CRAWL_PARAMS_PREVIEW_WARNING_HEADER: &str = concat!(
  "299 - \"",
  "POST /v2/crawl/params-preview is deprecated. Send the same prompt to POST /v2/crawl instead: its response includes the crawl options generated from the prompt. That starts a billed crawl, so set a low limit to check the options first.",
  "\""
);

/// The three deprecation headers the middleware sets on every
/// `/v2/crawl/params-preview` response. The `Deprecation` header is too new
/// for the vendored `http` crate's `header` constants, so the name is built
/// from its lowercase wire spelling.
pub fn deprecation_headers() -> [(HeaderName, HeaderValue); 3] {
  [
    (
      HeaderName::from_static("deprecation"),
      HeaderValue::from_static(CRAWL_PARAMS_PREVIEW_DEPRECATED_AT),
    ),
    (
      header::LINK,
      HeaderValue::from_static("</v2/crawl>; rel=\"successor-version\""),
    ),
    (
      header::WARNING,
      HeaderValue::from_static(CRAWL_PARAMS_PREVIEW_WARNING_HEADER),
    ),
  ]
}

#[cfg(test)]
mod tests {
  use super::*;

  // ---- parsePromptCrawlerOptions -------------------------------------------

  #[test]
  fn prompt_options_parse_keeps_valid_fields_and_drops_the_rest() {
    let raw = json!({
      "includePaths": ["/blog"],
      "excludePaths": "oops",
      "maxDepth": 3,
      "crawlEntireDomain": true,
      "sitemap": "only",
      "delay": 5,
      "limit": 100,
      "nonsense": {"x": 1},
    });
    let parsed = parse_prompt_crawler_options(&raw);
    assert_eq!(parsed.include_paths, Some(vec!["/blog".to_string()]));
    assert_eq!(parsed.exclude_paths, None);
    assert_eq!(parsed.max_depth, Some(3.0));
    assert_eq!(parsed.crawl_entire_domain, Some(true));
    assert_eq!(parsed.sitemap, Some(SitemapMode::Only));
    assert_eq!(parsed.delay, Some(5.0));
    assert_eq!(parsed.limit, Some(100.0));
    assert_eq!(parsed.allow_external_links, None);
  }

  #[test]
  fn prompt_options_drop_out_of_range_delays_and_bad_sitemaps() {
    let raw = json!({ "delay": 90, "sitemap": "sometimes" });
    let parsed = parse_prompt_crawler_options(&raw);
    assert_eq!(parsed.delay, None);
    assert_eq!(parsed.sitemap, None);

    let raw = json!({ "delay": -1 });
    assert_eq!(parse_prompt_crawler_options(&raw).delay, None);
  }

  #[test]
  fn should_apply_respects_the_raw_request_body() {
    let generated = json!({ "limit": 5, "includePaths": ["/a"] });
    let empty = json!({});
    assert!(should_apply_prompt_option(&generated, &empty, "limit"));
    assert!(should_apply_prompt_option(
      &generated,
      &empty,
      "includePaths"
    ));

    // The caller set the field: never overwritten.
    let raw = json!({ "limit": 500 });
    assert!(!should_apply_prompt_option(&generated, &raw, "limit"));
    // An explicit null counts as unset: the prompt value applies.
    let raw_null = json!({ "limit": Value::Null });
    assert!(should_apply_prompt_option(&generated, &raw_null, "limit"));

    // The generated object missing the key: nothing to apply.
    assert!(!should_apply_prompt_option(&generated, &empty, "delay"));
  }

  #[test]
  fn apply_overlay_only_touches_unset_fields() {
    let generated = json!({
      "includePaths": ["/gen"],
      "limit": 3,
      "allowSubdomains": true,
    });
    let raw = json!({ "limit": 500 });
    let mut target = PromptCrawlerOptions::default();
    apply_prompt_crawler_options(&mut target, &generated, &raw);
    assert_eq!(target.include_paths, Some(vec!["/gen".to_string()]));
    // The caller's 500 survives: the prompt value must not apply.
    assert_eq!(target.limit, None);
    assert_eq!(target.allow_subdomains, Some(true));

    // Without the raw field, the prompt value applies.
    let mut target = PromptCrawlerOptions::default();
    apply_prompt_crawler_options(&mut target, &generated, &json!({}));
    assert_eq!(target.limit, Some(3.0));

    // The applied JSON overlay carries exactly the applied keys.
    let applied = applied_prompt_options(&generated, &json!({}));
    assert_eq!(
      applied.get("includePaths"),
      Some(&json!(["/gen"])),
      "applied: {applied:?}"
    );
    assert_eq!(applied.get("limit"), Some(&json!(3)));
    assert_eq!(applied.get("allowSubdomains"), Some(&json!(true)));
    assert!(applied.get("delay").is_none());
    let applied_against_raw = applied_prompt_options(&generated, &raw);
    assert!(applied_against_raw.get("limit").is_none());
  }

  // ---- merged path-pattern issues ------------------------------------------

  #[test]
  fn merged_path_pattern_issues_check_shape_then_delegate() {
    let generated = json!({ "includePaths": "not an array" });
    let issues = merged_path_pattern_issues(Some(&generated), &json!({}), &json!([]), &json!([]));
    assert_eq!(
      issues,
      vec!["includePaths must be an array of strings.".to_string()]
    );

    // A prompt-generated pattern with bad regex syntax is reported.
    let generated = json!({ "includePaths": [r"(?=lookahead)"] });
    let issues = merged_path_pattern_issues(Some(&generated), &json!({}), &json!([]), &json!([]));
    assert_eq!(issues.len(), 1);
    assert!(
      issues[0].starts_with("Invalid includePaths pattern"),
      "{issues:?}"
    );

    // When the caller sent the field, the request's value is what is checked.
    let generated = json!({ "includePaths": [r"(?=x)"] });
    let raw = json!({ "includePaths": ["/fine"] });
    let issues = merged_path_pattern_issues(Some(&generated), &raw, &json!(["/fine"]), &json!([]));
    assert!(issues.is_empty(), "{issues:?}");

    // No prompt: the request's lists are validated as-is.
    let issues = merged_path_pattern_issues(None, &json!({}), &json!([r"(?=x)"]), &json!([]));
    assert_eq!(issues.len(), 1);
  }

  // ---- the deprecation notice ----------------------------------------------

  #[test]
  fn warning_header_matches_quote_warning_text() {
    assert_eq!(
      CRAWL_PARAMS_PREVIEW_WARNING_HEADER,
      format!(
        "299 - {}",
        quote_warning_text(CRAWL_PARAMS_PREVIEW_DEPRECATION_MESSAGE)
      )
    );
  }

  #[test]
  fn quote_warning_text_escapes_like_the_original() {
    assert_eq!(quote_warning_text("plain"), "\"plain\"");
    assert_eq!(quote_warning_text("back\\slash"), "\"back\\\\slash\"");
    assert_eq!(quote_warning_text("say \"hi\""), "\"say \\\"hi\\\"\"");
  }

  #[test]
  fn deprecation_headers_carry_the_original_values() {
    let headers = deprecation_headers();
    assert_eq!(headers[0].0.as_str(), "deprecation");
    assert_eq!(
      headers[0].1.to_str().ok().unwrap_or_default(),
      "@1796947200"
    );
    assert_eq!(headers[1].0, header::LINK);
    assert_eq!(
      headers[1].1.to_str().ok().unwrap_or_default(),
      "</v2/crawl>; rel=\"successor-version\""
    );
    assert_eq!(headers[2].0, header::WARNING);
    assert!(
      headers[2]
        .1
        .to_str()
        .ok()
        .unwrap_or_default()
        .starts_with("299 - \"")
    );
  }

  // ---- buildPromptWithWebsiteStructure -------------------------------------

  #[tokio::test]
  async fn invalid_urls_fall_back_to_the_plain_prompt() {
    let config = Config::from_env();
    let (prompt, urls) =
      build_prompt_with_website_structure(&config, "find the docs", "not a url at all", 50, true)
        .await;
    assert_eq!(prompt, "find the docs");
    assert!(urls.is_empty());
  }
}
