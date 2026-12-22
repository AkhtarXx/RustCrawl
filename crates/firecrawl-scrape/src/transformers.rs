//! The document transformer stack, ported from
//! `apps/api/src/scraper/scrapeURL/transformers/index.ts`.
//!
//! This module wires the original stack's LLM-backed steps —
//! `performCleanContent` (`transformers/llmExtract.ts`),
//! `performPromptInjectionGuard` (`transformers/promptInjectionGuard.ts` +
//! `lib/promptInjectionGuard.ts`), `performLLMExtract`
//! (`transformers/llmExtract.ts` + `lib/jsonExtract.ts`), `performSummary`
//! (`transformers/llmExtract.ts`), `performQuery` (`transformers/query.ts`)
//! and `performAttributes` (`transformers/performAttributes.ts` +
//! `lib/extractAttributes.ts`) — into the transformer order the original
//! runs them in, on top of the `firecrawl-llm` crate.
//!
//! Warning-merge convention (the firecrawl-llm report contract): the LLM
//! helpers do not own a `Document`, so every outcome the original recorded
//! as a warning on an otherwise successful document comes back as
//! [`ScrapeFailure::Unknown`] with `inner` set to the exact original warning
//! text. The transformers here catch those and merge `inner` into
//! `document.warning` instead of propagating. Hard failures still propagate
//! and abort the scrape: a prompt-injection detection
//! (`PromptInjectionDetectedError` in the original) and content over the
//! JSON extraction cap (`JsonExtractionContentTooLargeError`, thrown before
//! `extractData`'s warning catch in `lib/jsonExtract.ts`).
//!
//! Not ported: the `scrape.document.markdown` / `derived` / `extracted` /
//! `final` hooks (a cloud-only plugin surface with no self-host
//! registrants) and the cost-tracking/telemetry plumbing
//! (`costTracking.addCall`, `aiTelemetry`) that rode along with each LLM
//! call.

use firecrawl_core::html::{extract_base_href, extract_links};
use firecrawl_types::document::strip_nul_characters;
use firecrawl_types::options::{Format, QueryMode};
use firecrawl_types::{Config, Document, ScrapeFailure};

use crate::internal::V1OriginalFormat;
use crate::markdown::parse_markdown;
use crate::meta::ScrapeMeta;
use crate::transform::MisfireFallbackMode;

/// Media types treated as already-markdown, from `MARKDOWN_CONTENT_TYPES`.
pub fn is_markdown_content_type(content_type: Option<&str>) -> bool {
  let Some(content_type) = content_type else {
    return false;
  };
  let media_type = content_type
    .split(';')
    .next()
    .unwrap_or_default()
    .trim()
    .to_ascii_lowercase();
  matches!(
    media_type.as_str(),
    "text/plain" | "text/markdown" | "text/x-markdown"
  )
}

/// `resolveUrlWithBaseHref`: absolute and mailto hrefs pass, fragments drop,
/// everything else resolves against the page base.
pub(crate) fn resolve_url_with_base_href(
  href: &str,
  base_url: &str,
  base_href: &str,
) -> Option<String> {
  let _ = base_href;
  let repaired;
  let href = if let Some((scheme, tail)) = href.split_once(":/")
    && matches!(scheme, "http" | "https")
    && !tail.starts_with('/')
  {
    repaired = format!("{scheme}://{tail}");
    &repaired
  } else {
    href
  };
  if href.starts_with("http://") || href.starts_with("https://") || href.starts_with("mailto:") {
    return Some(href.to_string());
  }
  if href.starts_with('#') {
    return None;
  }
  url::Url::parse(base_url)
    .ok()?
    .join(href)
    .ok()
    .map(|resolved| resolved.to_string())
}

/// `extractLinks`: collect and resolve every link in `html`.
pub fn extract_links_from_html(html: &str, base_url: &str) -> Vec<String> {
  let Ok(hrefs) = extract_links(html) else {
    return Vec::new();
  };
  let base_href = extract_base_href(html, base_url).unwrap_or_default();

  // The resolution base is the <base href> when it parses, else the page URL.
  let resolution_base = if !base_href.is_empty() {
    url::Url::parse(&base_href)
      .ok()
      .or_else(|| {
        url::Url::parse(base_url)
          .ok()
          .and_then(|base| base.join(&base_href).ok())
      })
      .map(|parsed| parsed.to_string())
      .unwrap_or_else(|| base_url.to_string())
  } else {
    base_url.to_string()
  };

  let mut links = Vec::new();
  for href in hrefs {
    let href = href.trim();
    if let Some(resolved) = resolve_url_with_base_href(href, &resolution_base, &base_href)
      && !links.contains(&resolved)
    {
      links.push(resolved);
    }
  }
  links
}

/// `/(`+)(?:(?!\1)[^\n])*\1/g`, the code-span blanker of the original's
/// `stripCode`: a run of `n` backticks, content that never starts a fresh
/// `n`-backtick run, closed by the next `n` backticks (a longer closing run
/// still closes at its first `n`). The JS original leans on a backreference
/// and a lookahead, which the `regex` crate cannot express, so this is the
/// same match by hand; like the regex engine, a run without a closer is
/// emitted literally one character at a time and the scan retries inside it.
fn blank_code_spans(line: &str) -> String {
  fn backtick_run(chars: &[char], start: usize) -> usize {
    chars.iter().skip(start).take_while(|&&c| c == '`').count()
  }

  let chars: Vec<char> = line.chars().collect();
  let mut out = String::with_capacity(line.len());
  let mut i = 0;
  while let Some(&c) = chars.get(i) {
    if c != '`' {
      out.push(c);
      i = i.saturating_add(1);
      continue;
    }
    let open = backtick_run(&chars, i);
    let mut j = i.saturating_add(open);
    let mut close = None;
    while let Some(&inner) = chars.get(j) {
      if inner == '`' && backtick_run(&chars, j) >= open {
        close = Some(j);
        break;
      }
      j = j.saturating_add(1);
    }
    match close {
      Some(close) => {
        out.push(' ');
        i = close.saturating_add(open);
      }
      None => {
        out.push(c);
        i = i.saturating_add(1);
      }
    }
  }
  out
}

/// The compiled link patterns of `extractLinksFromMarkdown`. Compiled per
/// call, like the crawler crate's twin: the patterns are small, and this
/// keeps a pattern bug from becoming a runtime panic under the workspace's
/// `expect_used` deny.
struct Patterns {
  fence: regex::Regex,
  image: regex::Regex,
  inline_link: regex::Regex,
  reference_definition: regex::Regex,
  autolink: regex::Regex,
  bare_url: regex::Regex,
  trailing_punctuation: regex::Regex,
}

impl Patterns {
  fn compile() -> Option<Self> {
    Some(Self {
      fence: regex::Regex::new(r"^[ \t]{0,3}(`{3,}|~{3,})").ok()?,
      image: regex::Regex::new(r"!\[[^\]]*\]\([^)]*\)").ok()?,
      inline_link: regex::Regex::new(
        r#"\[[^\]]*\]\(\s*(<[^>\n]*>|[^)\s]+)(?:\s+["'][^"']*["'])?\s*\)"#,
      )
      .ok()?,
      reference_definition: regex::Regex::new(r"^[ \t]{0,3}\[[^\]]+\]:[ \t]*(<[^>]+>|\S+)").ok()?,
      autolink: regex::Regex::new(r"<((?:https?://|mailto:)[^>\s]+)>").ok()?,
      bare_url: regex::Regex::new(r#"(?:^|[\s(<])(https?://[^\s<>"'`)\]]+)"#).ok()?,
      trailing_punctuation: regex::Regex::new(r"[.,;:!?]+$").ok()?,
    })
  }
}

/// Links from a markdown or plaintext body, ported from
/// `extractLinksFromMarkdown`: code is blanked, images are skipped, and
/// inline links, reference definitions, autolinks and bare URLs are resolved
/// against the page URL.
pub fn extract_links_from_markdown(markdown: &str, base_url: &str) -> Vec<String> {
  let Some(patterns) = Patterns::compile() else {
    return Vec::new();
  };
  // Blank out fenced blocks and inline code spans. A closing fence carries no
  // info string, so anything trailing it means the line is code, not the end
  // of the block.
  let mut fence: Option<(char, usize)> = None;
  let body = markdown
    .split('\n')
    .map(|line| {
      let Some(matched) = patterns.fence.captures(line) else {
        return blank_code_spans(line);
      };
      let run = matched.get(1).map(|m| m.as_str()).unwrap_or_default();
      let is_opening = fence.is_none();
      if !is_opening {
        let closes = run
          .chars()
          .next()
          .is_some_and(|c| Some(c) == fence.map(|(fence_char, _)| fence_char))
          && run.len() >= fence.map(|(_, fence_len)| fence_len).unwrap_or_default()
          && line[matched.get(0).map_or(0, |m| m.end())..]
            .trim()
            .is_empty();
        if closes {
          fence = None;
        }
        return String::new();
      }
      fence = Some((run.chars().next().unwrap_or('`'), run.len()));
      String::new()
    })
    .collect::<Vec<_>>()
    .join("\n");

  // Images are not links.
  let body = patterns.image.replace_all(&body, " ");

  fn resolve(
    patterns: &Patterns,
    href: &str,
    base_url: &str,
    trim_punctuation: bool,
  ) -> Option<String> {
    let mut candidate = href.trim();
    if candidate.starts_with('<') && candidate.ends_with('>') {
      let inner_end = candidate.len().saturating_sub(1);
      candidate = candidate.get(1..inner_end).unwrap_or_default().trim();
    }
    let owned;
    if trim_punctuation {
      owned = patterns
        .trailing_punctuation
        .replace(candidate, "")
        .into_owned();
      candidate = &owned;
    }
    if candidate.is_empty() || candidate.starts_with('#') {
      return None;
    }
    url::Url::parse(base_url)
      .ok()?
      .join(candidate)
      .ok()
      .map(|url| url.to_string())
  }

  let mut links: Vec<String> = Vec::new();
  let mut push = |href: &str, trim_punctuation: bool| {
    if let Some(resolved) = resolve(&patterns, href, base_url, trim_punctuation)
      && !links.contains(&resolved)
    {
      links.push(resolved);
    }
  };

  for captures in patterns.inline_link.captures_iter(&body) {
    if let Some(href) = captures.get(1) {
      push(href.as_str(), false);
    }
  }
  for captures in patterns.reference_definition.captures_iter(&body) {
    if let Some(href) = captures.get(1) {
      push(href.as_str(), false);
    }
  }
  for captures in patterns.autolink.captures_iter(&body) {
    if let Some(href) = captures.get(1) {
      push(href.as_str(), false);
    }
  }
  for captures in patterns.bare_url.captures_iter(&body) {
    if let Some(href) = captures.get(1) {
      push(href.as_str(), true);
    }
  }

  links
}

/// The transformer order of the original `transformerStack`, minus the
/// cloud-only hook points. Runs after the engine waterfall has produced a
/// base document; `config` feeds the LLM-backed steps.
pub async fn execute_transformers(
  meta: &ScrapeMeta,
  config: &Config,
  mut document: Document,
) -> Result<Document, ScrapeFailure> {
  let hooks = crate::hooks::get();

  // Sitemap scrapes only run the derived hook and format coercion; markdown
  // conversion is skipped.
  if meta.internal.team_id == "sitemap" {
    if document.metadata.scrape_id.is_none() {
      document.metadata.scrape_id = Some(meta.id.clone());
    }
    if let Some(hooks) = &hooks {
      document = crate::hooks::call_document_derived(hooks.as_ref(), document, meta).await?;
    }
    return Ok(coerce_fields_to_formats(meta, document));
  }

  // Sole rawBase64 requests skip all derivation; the engine either captured
  // the bytes or nothing more can be done. The final hook still runs.
  if meta.options.only_raw_base64() {
    if let Some(hooks) = &hooks {
      document = crate::hooks::call_document_final(hooks.as_ref(), document, meta).await?;
    }
    return Ok(coerce_fields_to_formats(meta, document));
  }

  derive_html_from_raw_html(meta, &mut document).await?;
  derive_markdown_from_html(meta, &mut document).await?;
  strip_nul_characters(&mut document);
  perform_clean_content(meta, config, &mut document).await?;
  if let Some(hooks) = &hooks {
    document = crate::hooks::call_document_markdown(hooks.as_ref(), document, meta).await?;
  }
  perform_prompt_injection_guard(meta, config, &mut document).await?;
  derive_links_from_html(meta, &mut document);
  crate::structured::derive_links(&meta.options, &mut document)?;
  derive_images_from_html(meta, &mut document)?;
  crate::image_details::enrich(meta, config, &mut document).await;
  derive_metadata_from_raw_html(meta, &mut document)?;
  if let Some(hooks) = &hooks {
    document = crate::hooks::call_document_derived(hooks.as_ref(), document, meta).await?;
  }
  secondary_steps(meta, config, &mut document).await?;
  crate::structured::derive_parse(&meta.options, &mut document)?;
  crate::structured::derive_contacts(&meta.options, &mut document)?;
  if let Some(hooks) = &hooks {
    document = crate::hooks::call_document_extracted(hooks.as_ref(), document, meta).await?;
  }
  if let Some(Format::Markdown(opts)) = meta.options.format_of_type("markdown")
    && let Some(text) = &mut document.markdown
  {
    crate::markdown_options::filter(text, opts);
  }
  remove_base64_images(meta, &mut document);
  if let Some(hooks) = &hooks {
    document = crate::hooks::call_document_final(hooks.as_ref(), document, meta).await?;
  }

  Ok(coerce_fields_to_formats(meta, document))
}

async fn secondary_steps(
  meta: &ScrapeMeta,
  config: &Config,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  let opts = &meta.options;
  let deadline = meta.started.checked_add(std::time::Duration::from_millis(
    opts.timeout.unwrap_or(300_000),
  ));
  let mut timed_out = Vec::<&str>::new();
  for kind in ["json", "summary", "query", "attributes"] {
    let kind = if kind == "query" && opts.has_format("question") {
      "question"
    } else {
      kind
    };
    if !opts.has_format(kind) {
      continue;
    }
    let has_type = |kind: &str| opts.has_format(kind);
    let has_primary = (has_type("markdown") && document.markdown.is_some())
      || (has_type("html") && document.html.is_some())
      || (has_type("rawHtml") && document.raw_html.is_some())
      || (has_type("links") && document.links.is_some())
      || (has_type("images") && document.images.is_some())
      || (has_type("screenshot") && document.screenshot.is_some())
      || (has_type("json") && (document.json.is_some() || document.extract.is_some()))
      || (has_type("summary") && document.summary.is_some())
      || ((has_type("question") || has_type("query")) && document.answer.is_some())
      || (has_type("attributes") && document.attributes.is_some());
    let partial = opts.timeout_behavior
      == Some(firecrawl_types::options::TimeoutBehavior::ReturnPartial)
      && has_primary;
    let step = async {
      match kind {
        "json" => perform_llm_extract(meta, config, document).await,
        "summary" => perform_summary(meta, config, document).await,
        "attributes" => perform_attributes(meta, document),
        _ => perform_query(meta, config, document).await,
      }
    };
    let result = if let Some(end) = deadline {
      if tokio::time::Instant::now() >= end {
        Err(ScrapeFailure::Timeout { processing: None })
      } else {
        tokio::time::timeout_at(end, step)
          .await
          .unwrap_or(Err(ScrapeFailure::Timeout { processing: None }))
      }
    } else {
      step.await
    };
    match result {
      Err(ScrapeFailure::Timeout { .. }) if partial => timed_out.push(kind),
      other => other?,
    }
  }
  if !timed_out.is_empty() {
    document.metadata.partial = Some(true);
    document.metadata.timed_out_formats =
      Some(timed_out.iter().map(|kind| (*kind).to_string()).collect());
    merge_warning(
      document,
      &format!(
        "Partial result returned: timed out while generating {}.",
        timed_out.join(", ")
      ),
    );
  }
  Ok(())
}

/// The original's warning-merge shape, from every transformer that writes
/// `document.warning`: the new text goes in front, a single space joining
/// any pre-existing warning
/// (`warning + (document.warning ? " " + document.warning : "")`).
pub(crate) fn merge_warning(document: &mut Document, warning: &str) {
  document.warning = Some(match document.warning.take() {
    Some(existing) => format!("{warning} {existing}"),
    None => warning.to_string(),
  });
}

/// `performCleanContent` from `transformers/llmExtract.ts`: when
/// `onlyCleanContent` is set, ask the default model to strip the
/// non-semantic parts of the markdown and replace it with the cleaned
/// content. Runs before the prompt-injection guard, so the guard scans the
/// cleaned content. `coerceFieldsToFormats` later drops the markdown again
/// when the request did not ask for the format — that is the v2 behavior.
///
/// The skip/failure outcomes the original wrote into `document.warning`
/// come back from [`firecrawl_llm::clean_content`] as
/// [`ScrapeFailure::Unknown`] with the exact warning text in `inner`,
/// merged here per the crate contract. A call that produces no usable
/// content keeps the original markdown silently, like the original.
async fn perform_clean_content(
  meta: &ScrapeMeta,
  config: &Config,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  if !meta.options.only_clean_content {
    return Ok(());
  }
  let Some(markdown) = document.markdown.clone() else {
    merge_warning(
      document,
      "onlyCleanContent requires markdown to be generated first.",
    );
    return Ok(());
  };
  match firecrawl_llm::clean_content(config, &markdown).await {
    Ok(Some(cleaned)) => {
      document.markdown = Some(cleaned);
    }
    // The model answered with nothing usable; the original keeps the
    // markdown as-is without a warning.
    Ok(None) => {}
    Err(ScrapeFailure::Unknown { inner }) => merge_warning(document, &inner),
    Err(failure) => return Err(failure),
  }
  Ok(())
}

/// `performPromptInjectionGuard` from
/// `transformers/promptInjectionGuard.ts`: scans the page markdown whenever
/// `checkPromptInjection` is set, before any LLM-backed format can consume
/// it. A detection ABORTS the scrape (the original throws
/// `PromptInjectionDetectedError`); content the guard could not scan in
/// full produces the original's partial-scan warning, merged here.
async fn perform_prompt_injection_guard(
  meta: &ScrapeMeta,
  config: &Config,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  // The deprecated per-json-format `checkPromptInjection` folds into the
  // document-level guard, covering callers that did not run the parse-time
  // lift (`ScrapeOptions::lift_check_prompt_injection`).
  let json_format_requests_guard = meta.options.formats.iter().any(|format| {
    matches!(
      format,
      Format::Json {
        check_prompt_injection: Some(true),
        ..
      }
    )
  });
  let requested = meta.options.check_prompt_injection || json_format_requests_guard;

  match firecrawl_llm::perform_prompt_injection_guard(
    config,
    document.markdown.as_deref(),
    requested,
  )
  .await
  {
    Ok(None) => {}
    Ok(Some(warning)) => merge_warning(document, &warning),
    // A detection (or any other hard guard failure) propagates and fails
    // the scrape.
    Err(failure) => return Err(failure),
  }
  Ok(())
}

/// `performLLMExtract` from `transformers/llmExtract.ts`, with the
/// `extractData` core of `lib/jsonExtract.ts` provided by
/// [`firecrawl_llm::extract_json`]: the `json` format turns the page
/// markdown into structured JSON per the optional prompt and schema.
///
/// Failure mapping, as the original produces it: content over the
/// extraction cap rethrows `JsonExtractionContentTooLargeError` and aborts
/// the scrape; every warning-class failure (a refused or failed generation,
/// no result) is merged into `document.warning`. A requested format never
/// vanishes silently — when extraction produced nothing the key is kept as
/// JSON `null`, exactly like the original's `extractedData ?? null`.
async fn perform_llm_extract(
  meta: &ScrapeMeta,
  config: &Config,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  let Some(Format::Json {
    schema,
    prompt,
    check_prompt_injection: _,
  }) = meta.options.format_of_type("json")
  else {
    return Ok(());
  };

  let extracted = match document.markdown.clone() {
    // generateCompletions throws on undefined markdown and extractData
    // turns that into the "JSON extraction failed" warning.
    None => {
      merge_warning(
        document,
        "JSON extraction failed: document.markdown is undefined -- this is unexpected",
      );
      None
    }
    Some(markdown) => {
      let grounding_config = meta
        .internal
        .json_grounding
        .clone()
        .unwrap_or_else(crate::json_grounding::JsonGroundingConfig::from_env);
      let grounding = grounding_config.system_prompt_for(
        &meta.internal.team_id,
        meta.internal.llm_function_id.as_deref(),
      );
      match firecrawl_llm::extract_json_detailed(
        config,
        &markdown,
        prompt.as_deref(),
        schema.as_ref(),
        grounding,
      )
      .await
      {
        Ok(outcome) => {
          if let Some(warning) = outcome.warning {
            merge_warning(document, &warning);
          }
          Some(outcome.value)
        }
        // Content too large is thrown before extractData's warning catch
        // in the original, so it aborts the scrape.
        Err(failure @ ScrapeFailure::JsonContentTooLarge { .. }) => {
          return Err(failure);
        }
        Err(ScrapeFailure::Unknown { inner }) => {
          merge_warning(document, &inner);
          None
        }
        Err(failure) => return Err(failure),
      }
    }
  };

  // Assign the final extracted data. For v1 API backward compatibility the
  // result lands in the field named by `v1OriginalFormat` (extract), else
  // `json`.
  let value = extracted.unwrap_or(serde_json::Value::Null);
  match meta.internal.v1_original_format {
    Some(V1OriginalFormat::Extract) => document.extract = Some(value),
    _ => document.json = Some(value),
  }
  Ok(())
}

/// `performSummary` from `transformers/llmExtract.ts`: the `summary` format
/// summarizes the page markdown. Warning-class outcomes return from
/// [`firecrawl_llm::summarize`] as [`ScrapeFailure::Unknown`] with the
/// exact original warning text in `inner` and are merged here.
async fn perform_summary(
  meta: &ScrapeMeta,
  config: &Config,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  if !meta.options.has_format("summary") {
    return Ok(());
  }
  let Some(markdown) = document.markdown.clone() else {
    merge_warning(
      document,
      "Summary mode is not supported without the markdown format.",
    );
    return Ok(());
  };
  match firecrawl_llm::summarize(config, &markdown).await {
    Ok(summary) => document.summary = Some(summary),
    Err(ScrapeFailure::Unknown { inner }) => merge_warning(document, &inner),
    Err(failure) => return Err(failure),
  }
  Ok(())
}

/// `performQuery` from `transformers/query.ts`: the `question`/`query`
/// formats answer a prompt about the page markdown — freeform by default,
/// `directQuote` mode when the legacy `query` format asks for it.
///
/// `Ok(None)` from [`firecrawl_llm::answer_question`] means every model in
/// the chain failed, which the original records as the "Query generation
/// failed after all models." warning. Missing/empty markdown produce their
/// own original warnings here, before any model is called.
async fn perform_query(
  meta: &ScrapeMeta,
  config: &Config,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  let Some((prompt, mode)) = answer_format(meta) else {
    return Ok(());
  };

  let Some(markdown) = document.markdown.clone() else {
    merge_warning(
      document,
      "Query mode is not supported without markdown content.",
    );
    return Ok(());
  };
  if markdown.trim().is_empty() {
    merge_warning(
      document,
      "Query was skipped because the markdown content is empty.",
    );
    return Ok(());
  }

  match firecrawl_llm::answer_question(config, &markdown, &prompt, mode, &meta.url).await {
    Ok(Some(answer)) => document.answer = Some(answer),
    Ok(None) => merge_warning(document, "Query generation failed after all models."),
    Err(ScrapeFailure::Unknown { inner }) => merge_warning(document, &inner),
    Err(failure) => return Err(failure),
  }
  Ok(())
}

/// The first `question`/`query` format with its prompt and query mode
/// (`question` maps to the freeform default; the legacy `query` format
/// carries its own mode), like `performQuery`'s `formats.find`.
fn answer_format(meta: &ScrapeMeta) -> Option<(String, QueryMode)> {
  meta.options.formats.iter().find_map(|format| match format {
    Format::Question { question } => Some((question.clone(), QueryMode::Freeform)),
    Format::Query { prompt, mode } => Some((prompt.clone(), *mode)),
    _ => None,
  })
}

/// `performAttributes` from `transformers/performAttributes.ts` +
/// `lib/extractAttributes.ts`: the `attributes` format pulls attribute
/// values off the elements matching the request's CSS selectors.
///
/// The original reads `document.html` and throws its out-of-order invariant
/// when it is missing — kept here as a scrape failure, with the raw body as
/// a fallback. Extraction errors are logged, not fatal (the Rust
/// html-transformer path the original calls first; the Cheerio fallback's
/// `data-` prefix behavior lives in `firecrawl_core::html::extract_attributes`),
/// and an empty result leaves the field unset.
fn perform_attributes(meta: &ScrapeMeta, document: &mut Document) -> Result<(), ScrapeFailure> {
  let Some(Format::Attributes { selectors }) = meta.options.format_of_type("attributes") else {
    return Ok(());
  };
  if selectors.is_empty() {
    return Ok(());
  }

  let html = document
    .html
    .clone()
    .or_else(|| document.raw_html.clone())
    .ok_or_else(|| ScrapeFailure::Unknown {
      inner: "html is undefined -- this transformer is being called out of order".to_string(),
    })?;

  let options = firecrawl_core::html::ExtractAttributesOptions {
    selectors: selectors
      .iter()
      .map(|selector| firecrawl_core::html::AttributeSelector {
        selector: selector.selector.clone(),
        attribute: selector.attribute.clone(),
      })
      .collect(),
  };

  match firecrawl_core::html::extract_attributes(&html, &options) {
    Ok(results) => {
      let attributes: Vec<firecrawl_types::document::ExtractedAttribute> = results
        .into_iter()
        .map(|result| firecrawl_types::document::ExtractedAttribute {
          selector: result.selector,
          attribute: result.attribute,
          values: result.values,
        })
        .collect();
      if !attributes.is_empty() {
        document.attributes = Some(attributes);
      }
    }
    Err(error) => {
      tracing::error!(error = %error, url = %meta.url, "Failed to extract attributes");
    }
  }
  Ok(())
}

fn clean_tag_list(tags: Option<&Vec<String>>) -> Vec<String> {
  tags
    .map(|tags| {
      tags
        .iter()
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect()
    })
    .unwrap_or_default()
}

async fn clean_html_plan(
  meta: &ScrapeMeta,
  raw_html: &str,
  target_url: &str,
  include_tags: Vec<String>,
  exclude_tags: Vec<String>,
  only_main_content: bool,
) -> Result<String, ScrapeFailure> {
  let mut plan = crate::hooks::HtmlCleanPlan {
    url: target_url.to_string(),
    raw_html: raw_html.to_string(),
    include_tags,
    exclude_tags,
    only_main_content,
    html: None,
  };
  if let Some(hooks) = crate::hooks::get() {
    plan = crate::hooks::call_html_clean(hooks.as_ref(), plan, meta).await?;
  }
  if let Some(html) = plan.html {
    return Ok(html);
  }
  let mut options = meta.options.clone();
  options.include_tags = (!plan.include_tags.is_empty()).then_some(plan.include_tags);
  options.exclude_tags = (!plan.exclude_tags.is_empty()).then_some(plan.exclude_tags);
  options.only_main_content = plan.only_main_content;
  meta.cleaned_page(|page| {
    page.clean(
      &plan.raw_html,
      &plan.url,
      &options,
      MisfireFallbackMode::from_env(),
    )
  })
}

fn out_of_order(message: &str) -> ScrapeFailure {
  ScrapeFailure::Unknown {
    inner: format!("{message} -- this transformer is being called out of order"),
  }
}

fn target_url(meta: &ScrapeMeta, document: &Document) -> String {
  document
    .metadata
    .url
    .clone()
    .or(document.metadata.source_url.clone())
    .unwrap_or_else(|| meta.rewritten_url_or_url().to_string())
}

async fn derive_html_from_raw_html(
  meta: &ScrapeMeta,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  let Some(raw_html) = document.raw_html.clone() else {
    return Err(out_of_order("rawHtml is undefined"));
  };
  let url = target_url(meta, document);
  let html = clean_html_plan(
    meta,
    &raw_html,
    &url,
    clean_tag_list(meta.options.include_tags.as_ref()),
    clean_tag_list(meta.options.exclude_tags.as_ref()),
    meta.options.only_main_content,
  )
  .await?;
  document.html = Some(html);
  Ok(())
}

async fn derive_markdown_from_html(
  meta: &ScrapeMeta,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  if !meta.options.needs_markdown() && !meta.needs_markdown {
    return Ok(());
  }
  if document.html.is_none() {
    return Err(out_of_order("html is undefined"));
  }

  let is_exchange = meta.winner_engine().as_deref() == Some("exchange")
    || document.metadata.custom.contains_key("provider");
  let is_direct = !is_exchange
    && crate::markdown_options::is_direct_markdown_content_type(
      document.metadata.content_type.as_deref(),
    );

  if crate::markdown_options::requires_markdown_direct_only(&meta.options.formats) && !is_direct {
    let received = document
      .metadata
      .content_type
      .as_ref()
      .map(|v| format!(" (received Content-Type: {v})"))
      .unwrap_or_default();
    return Err(ScrapeFailure::MarkdownNotAvailable {
      message: format!(
        r#"The site did not publish Markdown directly{received}, and sourcePreference only allows "markdown-direct". Include "html-conversion" in sourcePreference to allow HTML-to-Markdown conversion as a fallback."#
      ),
    });
  }

  // Skip derivation if the engine or a postprocessor already set markdown.
  if document.markdown.is_some() {
    if is_direct {
      document.metadata.markdown_source =
        Some(firecrawl_types::options::MarkdownSource::MarkdownDirect);
    }
    return Ok(());
  }

  if is_direct {
    let Some(raw_html) = document.raw_html.clone() else {
      return Err(out_of_order("rawHtml is undefined"));
    };
    document.markdown = Some(raw_html);
    document.metadata.markdown_source =
      Some(firecrawl_types::options::MarkdownSource::MarkdownDirect);
    return Ok(());
  }

  let Some(raw_html) = document.raw_html.clone() else {
    return Err(out_of_order("rawHtml is undefined"));
  };
  let content_type = document
    .metadata
    .content_type
    .as_deref()
    .map(str::to_ascii_lowercase);

  // JSON responses become fenced code blocks.
  if content_type
    .as_deref()
    .is_some_and(|ct| ct.contains("application/json"))
  {
    document.markdown = Some(format!("```json\n{raw_html}\n```"));
    return Ok(());
  }

  // text/plain bodies (e.g. llms.txt) are already plain text; converting them
  // would escape markdown punctuation inside link URLs.
  if content_type
    .as_deref()
    .is_some_and(|ct| ct.contains("text/plain"))
  {
    document.markdown = Some(raw_html);
    return Ok(());
  }

  let html = document.html.clone().unwrap_or_default();
  document.markdown = Some(meta.cleaned_page(|page| page.markdown(&html)));

  // Main-content extraction came back empty: fall back to full content,
  // exactly like the original.
  if meta.options.only_main_content
    && document
      .markdown
      .as_deref()
      .is_some_and(|markdown| markdown.trim().is_empty())
  {
    tracing::info!(
      "Main content extraction resulted in empty markdown, falling back to full content extraction"
    );
    let raw_html = document.raw_html.clone().unwrap_or_default();
    let fallback_url = target_url(meta, document);
    let fallback_html = clean_html_plan(
      meta,
      &raw_html,
      &fallback_url,
      clean_tag_list(meta.options.include_tags.as_ref()),
      clean_tag_list(meta.options.exclude_tags.as_ref()),
      false,
    )
    .await?;
    document.html = Some(fallback_html);
    let html = document.html.clone().unwrap_or_default();
    document.markdown = Some(parse_markdown(&html));
  }

  document.metadata.markdown_source =
    Some(firecrawl_types::options::MarkdownSource::HtmlConversion);
  Ok(())
}

fn derive_links_from_html(meta: &ScrapeMeta, document: &mut Document) {
  if !meta.options.has_format("links")
    || matches!(
      meta.options.format_of_type("links"),
      Some(Format::Links { include_text: true })
    )
  {
    return;
  }

  let source = if is_markdown_content_type(document.metadata.content_type.as_deref()) {
    document
      .markdown
      .clone()
      .or(document.raw_html.clone())
      .unwrap_or_default()
  } else {
    document.html.clone().unwrap_or_default()
  };

  let base_url = document
    .metadata
    .url
    .clone()
    .or(document.metadata.source_url.clone())
    .unwrap_or_else(|| meta.rewritten_url_or_url().to_string());

  if is_markdown_content_type(document.metadata.content_type.as_deref()) {
    document.links = Some(extract_links_from_markdown(&source, &base_url));
  } else {
    document.links = Some(extract_links_from_html(&source, &base_url));
  }
}

fn derive_images_from_html(
  meta: &ScrapeMeta,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  let Some(Format::Images(opts)) = meta.options.format_of_type("images") else {
    return Ok(());
  };
  let Some(html) = document.html.as_deref() else {
    return Err(ScrapeFailure::Unknown {
      inner: "html is undefined -- this transformer is being called out of order".into(),
    });
  };
  let base_url = document
    .metadata
    .url
    .clone()
    .or_else(|| document.metadata.source_url.clone())
    .unwrap_or_else(|| meta.rewritten_url_or_url().to_string());
  if crate::image_details::is_plain_images_format(opts) {
    document.images = Some(crate::image_details::extract_image_urls(html, &base_url));
  }
  Ok(())
}

fn is_html_metadata_content_type(content_type: Option<&str>) -> bool {
  let Some(content_type) = content_type else {
    return true;
  };
  let media_type = content_type
    .split(';')
    .next()
    .unwrap_or_default()
    .trim()
    .to_ascii_lowercase();
  matches!(media_type.as_str(), "text/html" | "application/xhtml+xml")
}

fn derive_metadata_from_raw_html(
  meta: &ScrapeMeta,
  document: &mut Document,
) -> Result<(), ScrapeFailure> {
  let Some(raw_html) = document.raw_html.clone() else {
    return Err(out_of_order("rawHtml is undefined"));
  };
  let is_exchange = meta.winner_engine().as_deref() == Some("exchange")
    || document.metadata.custom.contains_key("provider");
  if !is_exchange && !is_html_metadata_content_type(document.metadata.content_type.as_deref()) {
    if document.metadata.scrape_id.is_none() {
      document.metadata.scrape_id = Some(meta.id.clone());
    }
    return Ok(());
  }
  if document.metadata.scrape_id.is_none() {
    document.metadata.scrape_id = Some(meta.id.clone());
  }
  let mut extracted = match firecrawl_core::html::extract_metadata(&raw_html) {
    Ok(extracted) => extracted,
    Err(error) => {
      tracing::warn!(?error, "Failed to extract metadata");
      return Ok(());
    }
  };
  // Pages usually link their favicon relatively.
  let base_url = target_url(meta, document);
  let favicon = extracted
    .remove("favicon")
    .and_then(|favicon| favicon.as_str().map(str::to_string))
    .filter(|favicon| !favicon.is_empty())
    .and_then(|favicon| {
      let base = url::Url::parse(&base_url).ok()?;
      base.join(&favicon).ok()
    });
  if let Some(favicon) = favicon {
    extracted.insert("favicon".to_string(), favicon.to_string().into());
  }
  document.metadata.merge_extracted(extracted);
  Ok(())
}

/// `removeBase64Images`: replace inlined data: images with a placeholder.
fn remove_base64_images(meta: &ScrapeMeta, document: &mut Document) {
  if !meta.options.remove_base64_images {
    return;
  }
  if let Some(markdown) = document.markdown.as_mut() {
    let re = regex::Regex::new(r"(!\[.*?\])\(data:image/.*?;base64,.*?\)").ok();
    if let Some(re) = re {
      *markdown = re
        .replace_all(markdown, "${1}(<Base64-Image-Removed>)")
        .into_owned();
    }
  }
}

/// `coerceFieldsToFormats`: drop fields the caller did not ask for, warn about
/// wasteful ones, and clean up empty action results.
fn coerce_fields_to_formats(meta: &ScrapeMeta, mut document: Document) -> Document {
  let options = &meta.options;

  if !options.has_format("markdown") {
    document.markdown = None;
    document.metadata.markdown_source = None;
    document.metadata.custom.remove("markdownSource");
  }
  if !options.has_format("rawHtml") {
    document.raw_html = None;
  }
  if !options.has_format("rawBase64") {
    document.raw_base64 = None;
  }
  if !options.has_format("html") {
    document.html = None;
  }
  if !options.has_format("screenshot") {
    document.screenshot = None;
  }
  let has_links_with_text = matches!(
    options.format_of_type("links"),
    Some(Format::Links { include_text: true })
  );
  if !options.has_format("links") {
    document.links = None;
  }
  if !has_links_with_text {
    document.links_with_text = None;
  }
  if !options.has_format("emails") {
    document.emails = None;
  }
  if !options.has_format("phoneNumbers") {
    document.phone_numbers = None;
  }
  if !options.has_format("parse") {
    document.parsed = None;
  }
  if !options.has_format("network") {
    document.network = None;
  }
  if !options.has_format("images") {
    document.images = None;
    document.image_details = None;
  } else {
    let keep_details = match options.format_of_type("images") {
      Some(Format::Images(opts)) => {
        let plain = opts.detailed != Some(true)
          && opts.enrich.is_empty()
          && opts.dedupe != Some(firecrawl_types::options::Dedupe::Visual);
        !plain && (opts.detailed != Some(false) || !opts.enrich.is_empty())
      }
      _ => false,
    };
    if !keep_details {
      document.image_details = None;
    } else if document.image_details.is_some() {
      crate::image_details::apply_coercion_warning(meta, &mut document);
    }
  }

  // The original's keepJson gate: a json-format request keeps both fields;
  // otherwise each survives only when v1 backward compatibility names it
  // (`v1OriginalFormat === "extract"` / `"json"`).
  let has_json = options.has_format("json");
  let keep_extract =
    has_json || meta.internal.v1_original_format == Some(V1OriginalFormat::Extract);
  let keep_json = has_json || meta.internal.v1_original_format == Some(V1OriginalFormat::Json);
  if !keep_extract {
    document.extract = None;
  }
  if !keep_json {
    document.json = None;
  }

  if !options.has_format("summary") {
    document.summary = None;
  }
  let has_answer_format = options.has_format("question") || options.has_format("query");
  if !has_answer_format {
    document.answer = None;
  }

  // Drop empty action results.
  if options.actions.as_ref().is_none_or(Vec::is_empty) {
    document.actions = None;
  } else if let Some(actions) = document.actions.as_ref() {
    let any = !actions.outcomes.is_empty()
      || !actions.screenshots.is_empty()
      || !actions.scrapes.is_empty()
      || !actions.javascript_returns.is_empty()
      || !actions.pdfs.is_empty();
    if !any {
      document.actions = None;
    }
  }

  document
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::internal::InternalOptions;
  use firecrawl_types::options::{AttributeSelector, ScrapeOptions};

  fn config() -> Config {
    Config::from_env()
  }

  fn meta(options: ScrapeOptions) -> ScrapeMeta {
    ScrapeMeta::new(
      "test".to_string(),
      "https://example.com".to_string(),
      options,
      InternalOptions::default(),
    )
  }

  fn meta_with_internal(options: ScrapeOptions, internal: InternalOptions) -> ScrapeMeta {
    ScrapeMeta::new(
      "test".to_string(),
      "https://example.com".to_string(),
      options,
      internal,
    )
  }

  #[tokio::test]
  async fn partial_timeout_requires_opt_in_and_a_requested_primary_result() {
    use firecrawl_types::options::TimeoutBehavior;
    for (opt_in, request_primary, have_primary) in [
      (true, true, true),
      (false, true, true),
      (true, false, true),
      (true, true, false),
    ] {
      let mut formats = vec![Format::Summary];
      if request_primary {
        formats.push(Format::markdown());
      }
      let m = meta(ScrapeOptions {
        formats,
        timeout: Some(0),
        timeout_behavior: opt_in.then_some(TimeoutBehavior::ReturnPartial),
        ..Default::default()
      });
      let mut doc = base_document();
      doc.markdown = have_primary.then(|| "kept".to_string());
      let result = secondary_steps(&m, &config(), &mut doc).await;
      if opt_in && request_primary && have_primary {
        assert!(result.is_ok());
        assert_eq!(doc.markdown.as_deref(), Some("kept"));
        assert_eq!(doc.metadata.partial, Some(true));
        assert_eq!(
          doc.metadata.timed_out_formats,
          Some(vec!["summary".to_string()])
        );
      } else {
        assert!(matches!(result, Err(ScrapeFailure::Timeout { .. })));
        assert!(doc.metadata.partial.is_none());
      }
    }
  }

  fn base_document() -> Document {
    Document {
      raw_html: Some(
        r#"<html><head><title>Example</title><meta name="description" content="An example page"></head>
        <body><main><p>Content with <a href="/about">a link</a> and <img src="/img.png"></p></main></body></html>"#
          .to_string(),
      ),
      metadata: firecrawl_types::DocumentMetadata::from_engine(
        "https://example.com",
        "https://example.com",
        200,
      ),
      ..Document::default()
    }
  }

  #[tokio::test]
  async fn full_stack_derives_html_markdown_links_images() {
    let options = ScrapeOptions {
      formats: vec![
        Format::markdown(),
        Format::Html,
        Format::RawHtml,
        Format::Links {
          include_text: false,
        },
        Format::images(),
      ],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let document = execute_transformers(&meta, &config(), base_document())
      .await
      .expect("transformers");

    assert!(
      document
        .markdown
        .as_deref()
        .is_some_and(|md| md.contains("Content with"))
    );
    assert!(
      document
        .html
        .as_deref()
        .is_some_and(|html| html.contains("Content with"))
    );
    assert!(document.raw_html.is_some());
    assert_eq!(
      document.links,
      Some(vec!["https://example.com/about".to_string()])
    );
    assert!(
      document
        .images
        .as_deref()
        .is_some_and(|images| images.contains(&"https://example.com/img.png".to_string()))
    );
    assert_eq!(document.metadata.status_code, 200);
  }

  #[tokio::test]
  async fn unrequested_fields_are_dropped() {
    let options = ScrapeOptions::default(); // markdown only
    let meta = meta(options);
    let mut document = base_document();
    document.links = Some(vec!["https://example.com".to_string()]);
    document.images = Some(vec!["https://example.com".into()]);
    document.json = Some(serde_json::json!({"a": 1}));
    document.extract = Some(serde_json::json!({"b": 2}));
    document.summary = Some("summary".to_string());
    document.answer = Some("answer".to_string());
    let document = execute_transformers(&meta, &config(), document)
      .await
      .expect("transformers");

    assert!(document.markdown.is_some());
    assert!(document.links.is_none());
    assert!(document.images.is_none());
    assert!(document.html.is_none());
    assert!(document.raw_html.is_none());
    assert!(document.json.is_none());
    assert!(document.extract.is_none());
    assert!(document.summary.is_none());
    assert!(document.answer.is_none());
  }

  #[tokio::test]
  async fn base64_images_removed_by_default() {
    let options = ScrapeOptions::default();
    let meta = meta(options);
    let mut document = base_document();
    document.raw_html =
      Some(r#"<main><p>text <img src="data:image/png;base64,iVBOR"> </p></main>"#.to_string());
    let document = execute_transformers(&meta, &config(), document)
      .await
      .expect("transformers");
    assert!(
      document
        .markdown
        .as_deref()
        .is_some_and(|md| !md.contains("base64"))
    );
  }

  #[test]
  fn markdown_links_extracted_from_text_plain() {
    let markdown = "See [the docs](/docs) and https://example.com for more.";
    let links = extract_links_from_markdown(markdown, "https://example.com");
    assert!(links.contains(&"https://example.com/docs".to_string()));
    // Like the original's `new URL(candidate, baseUrl).href`, resolving a
    // bare origin normalizes the empty path to "/".
    assert!(links.contains(&"https://example.com/".to_string()));
  }

  #[test]
  fn merge_warning_prepends_to_the_existing_warning() {
    let mut document = Document::default();
    merge_warning(&mut document, "first");
    assert_eq!(document.warning.as_deref(), Some("first"));
    merge_warning(&mut document, "second");
    assert_eq!(document.warning.as_deref(), Some("second first"));
  }

  #[tokio::test]
  async fn clean_content_is_a_noop_when_not_requested() {
    let meta = meta(ScrapeOptions::default());
    let mut document = base_document();
    perform_clean_content(&meta, &config(), &mut document)
      .await
      .expect("clean content");
    assert!(document.warning.is_none());
    assert!(document.markdown.is_none());
  }

  #[tokio::test]
  async fn clean_content_without_markdown_warns() {
    let options = ScrapeOptions {
      only_clean_content: true,
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document::default();
    perform_clean_content(&meta, &config(), &mut document)
      .await
      .expect("clean content");
    assert_eq!(
      document.warning.as_deref(),
      Some("onlyCleanContent requires markdown to be generated first.")
    );
  }

  #[tokio::test]
  async fn prompt_injection_guard_disabled_is_a_noop() {
    let meta = meta(ScrapeOptions::default());
    let mut document = base_document();
    perform_prompt_injection_guard(&meta, &config(), &mut document)
      .await
      .expect("guard");
    assert!(document.warning.is_none());
  }

  #[tokio::test]
  async fn prompt_injection_guard_warns_when_content_is_too_large_to_scan() {
    // Content over the extraction cap is never sent to the guard model, so
    // the transformer gets the original's partial-scan warning without a
    // call.
    let options = ScrapeOptions {
      check_prompt_injection: true,
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document {
      markdown: Some(
        "a".repeat(firecrawl_llm::MAX_JSON_EXTRACTION_MARKDOWN_CHARS.saturating_add(1)),
      ),
      ..Document::default()
    };
    perform_prompt_injection_guard(&meta, &config(), &mut document)
      .await
      .expect("guard");
    assert_eq!(
      document.warning.as_deref(),
      Some(
        "The prompt injection check could not scan all of the page content, so some of it was not checked. The prompt injection check was not billed."
      )
    );
  }

  #[tokio::test]
  async fn llm_extract_ignores_requests_without_the_json_format() {
    let meta = meta(ScrapeOptions::default());
    let mut document = base_document();
    perform_llm_extract(&meta, &config(), &mut document)
      .await
      .expect("extract");
    assert!(document.json.is_none());
    assert!(document.extract.is_none());
  }

  #[tokio::test]
  async fn llm_extract_aborts_when_content_is_too_large() {
    // extractData throws JsonExtractionContentTooLargeError before its
    // warning catch; performLLMExtract lets it abort the scrape.
    let options = ScrapeOptions {
      formats: vec![Format::Json {
        schema: None,
        prompt: None,
        check_prompt_injection: None,
      }],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document {
      markdown: Some(
        "a".repeat(firecrawl_llm::MAX_JSON_EXTRACTION_MARKDOWN_CHARS.saturating_add(1)),
      ),
      ..Document::default()
    };
    assert!(matches!(
      perform_llm_extract(&meta, &config(), &mut document).await,
      Err(ScrapeFailure::JsonContentTooLarge { .. })
    ));
  }

  #[tokio::test]
  async fn llm_extract_without_markdown_keeps_the_key_null_with_a_warning() {
    // The requested format must never vanish silently: the key stays (null)
    // and the generateCompletions undefined-markdown failure becomes the
    // original's "JSON extraction failed" warning.
    let options = ScrapeOptions {
      formats: vec![Format::Json {
        schema: None,
        prompt: None,
        check_prompt_injection: None,
      }],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document::default();
    perform_llm_extract(&meta, &config(), &mut document)
      .await
      .expect("extract");
    assert_eq!(document.json, Some(serde_json::Value::Null));
    assert_eq!(
      document.warning.as_deref(),
      Some("JSON extraction failed: document.markdown is undefined -- this is unexpected")
    );
  }

  #[tokio::test]
  async fn llm_extract_v1_writes_the_extract_field() {
    let options = ScrapeOptions {
      formats: vec![Format::Json {
        schema: None,
        prompt: None,
        check_prompt_injection: None,
      }],
      ..ScrapeOptions::default()
    };
    let internal = InternalOptions {
      v1_original_format: Some(V1OriginalFormat::Extract),
      ..InternalOptions::default()
    };
    let meta = meta_with_internal(options, internal);
    let mut document = Document::default();
    perform_llm_extract(&meta, &config(), &mut document)
      .await
      .expect("extract");
    assert_eq!(document.extract, Some(serde_json::Value::Null));
    assert!(document.json.is_none());
  }

  #[tokio::test]
  async fn summary_without_markdown_warns() {
    let options = ScrapeOptions {
      formats: vec![Format::Summary],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document::default();
    perform_summary(&meta, &config(), &mut document)
      .await
      .expect("summary");
    assert_eq!(
      document.warning.as_deref(),
      Some("Summary mode is not supported without the markdown format.")
    );
    assert!(document.summary.is_none());
  }

  #[tokio::test]
  async fn query_without_markdown_and_empty_markdown_warn() {
    let options = ScrapeOptions {
      formats: vec![Format::Question {
        question: "What is this?".to_string(),
      }],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document::default();
    perform_query(&meta, &config(), &mut document)
      .await
      .expect("query");
    assert_eq!(
      document.warning.as_deref(),
      Some("Query mode is not supported without markdown content.")
    );
    assert!(document.answer.is_none());

    // Empty markdown produces the original's skip warning, merged in front
    // of the earlier one.
    document.markdown = Some("   ".to_string());
    perform_query(&meta, &config(), &mut document)
      .await
      .expect("query");
    assert_eq!(
      document.warning.as_deref(),
      Some(
        "Query was skipped because the markdown content is empty. Query mode is not supported without markdown content."
      )
    );
  }

  #[test]
  fn attributes_extracted_from_the_html_selectors() {
    let options = ScrapeOptions {
      formats: vec![Format::Attributes {
        selectors: vec![AttributeSelector {
          selector: "div.item".to_string(),
          attribute: "price".to_string(),
        }],
      }],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document {
      html: Some(
        r#"<div class="item" data-price="3">a</div><div class="item" data-price="5">b</div><span>x</span>"#
          .to_string(),
      ),
      ..Document::default()
    };
    perform_attributes(&meta, &mut document).expect("attributes");
    let attributes = document.attributes.expect("attributes set");
    assert_eq!(attributes.len(), 1);
    assert_eq!(attributes[0].selector, "div.item");
    assert_eq!(attributes[0].attribute, "price");
    // The data-* fallback of extractAttributes.
    assert_eq!(attributes[0].values, vec!["3".to_string(), "5".to_string()]);
  }

  #[test]
  fn attributes_without_selectors_and_html_leave_the_document_untouched() {
    let options = ScrapeOptions {
      formats: vec![Format::Attributes { selectors: vec![] }],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document {
      html: Some("<div>x</div>".to_string()),
      ..Document::default()
    };
    perform_attributes(&meta, &mut document).expect("attributes");
    assert!(document.attributes.is_none());
  }

  #[test]
  fn attributes_missing_html_fails_the_scrape() {
    let options = ScrapeOptions {
      formats: vec![Format::Attributes {
        selectors: vec![AttributeSelector {
          selector: "div".to_string(),
          attribute: "id".to_string(),
        }],
      }],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let mut document = Document::default();
    assert!(matches!(
      perform_attributes(&meta, &mut document),
      Err(ScrapeFailure::Unknown { inner }) if inner.contains("html is undefined")
    ));
  }

  #[test]
  fn coerce_keeps_json_for_requested_and_v1_formats() {
    // A json-format request keeps both fields (the original's keepJson gate)...
    let options = ScrapeOptions {
      formats: vec![
        Format::markdown(),
        Format::Json {
          schema: None,
          prompt: None,
          check_prompt_injection: None,
        },
      ],
      ..ScrapeOptions::default()
    };
    let meta = meta(options);
    let document = Document {
      json: Some(serde_json::json!({"a": 1})),
      extract: Some(serde_json::json!({"b": 2})),
      ..Document::default()
    };
    let document = coerce_fields_to_formats(&meta, document);
    assert!(document.json.is_some());
    assert!(document.extract.is_some());

    // ...while without it, v1 keeps only the field its original format named.
    let internal = InternalOptions {
      v1_original_format: Some(V1OriginalFormat::Extract),
      ..InternalOptions::default()
    };
    let meta = meta_with_internal(ScrapeOptions::default(), internal);
    let document = Document {
      json: Some(serde_json::json!({"a": 1})),
      extract: Some(serde_json::json!({"b": 2})),
      ..Document::default()
    };
    let document = coerce_fields_to_formats(&meta, document);
    assert!(document.extract.is_some());
    assert!(document.json.is_none());
  }

  #[test]
  fn coerce_fields_to_formats_strips_file_urls_under_zero_data_retention() {
    let options: ScrapeOptions = serde_json::from_value(serde_json::json!({
      "formats": [{"type": "images", "enrich": ["file"]}]
    }))
    .expect("options");
    let meta = meta_with_internal(
      options,
      InternalOptions {
        zero_data_retention: true,
        ..InternalOptions::default()
      },
    );
    let document = Document {
      image_details: Some(vec![serde_json::json!({
        "url": "https://example.com/a.png",
        "alt": null,
        "fileUrl": "https://storage.example/a.png"
      })]),
      ..Document::default()
    };
    let document = coerce_fields_to_formats(&meta, document);
    let details = document.image_details.clone().unwrap_or_default();
    assert!(details[0].get("fileUrl").is_none());
    let warning = document.warning.clone().unwrap_or_default();
    assert!(warning.contains(crate::image_details::IMAGE_FILE_ZDR_WARNING));
    assert!(!warning.contains(crate::image_details::IMAGE_FILE_UNCONFIGURED_WARNING));
  }
}
