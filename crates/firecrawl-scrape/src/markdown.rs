//! HTML → Markdown conversion, ported from `lib/html-to-markdown.ts`.
//!
//! The original tries a Go shared library, an HTTP conversion service and
//! Turndown (with the GFM plugin and a custom inline-link rule). The Rust port
//! uses `htmd` — a turndown-modeled converter that passes turndown's own test
//! suite and emits GFM tables — followed by the same
//! `post_process_markdown_text` post-processing step the original always
//! applies.

use std::sync::OnceLock;

use firecrawl_core::html::post_process_markdown_text;
use htmd::HtmlToMarkdown;
use htmd::options::{BulletListMarker, Options};

fn converter() -> &'static HtmlToMarkdown {
  static CONVERTER: OnceLock<HtmlToMarkdown> = OnceLock::new();
  CONVERTER.get_or_init(|| {
    HtmlToMarkdown::builder()
      .options(Options {
        pad_table_cells: false,
        bullet_list_marker: BulletListMarker::Dash,
        ..Options::default()
      })
      .build()
  })
}

/// `parseMarkdown`: convert cleaned HTML to markdown, then post-process.
/// Empty input yields empty output; conversion failures fall back to an empty
/// string, exactly like the original's catch blocks.
pub fn parse_markdown(html: &str) -> String {
  if html.is_empty() {
    return String::new();
  }

  match convert_html(html) {
    Ok(markdown) => post_process_markdown_text(&markdown),
    Err(error) => {
      tracing::warn!(%error, "Error converting HTML to Markdown");
      String::new()
    }
  }
}

/// The bare conversion, what `apps/go-html-to-md-service` answers with.
pub fn convert_html(html: &str) -> std::io::Result<String> {
  let markdown = converter().convert(html)?;
  let mut result = widen_table_rules(&unescape_symbols(&markdown));
  if result.contains('*') && (html.contains("<em") || html.contains("<i")) {
    normalize_emphasis(&mut result);
  }
  Ok(result)
}

// Use Turndown's underscore delimiter where CommonMark permits it.
// Never rewrite code, strong text, intraword markers, or nested runs.
fn normalize_emphasis(markdown: &mut String) {
  use pulldown_cmark::{Event, Parser, Tag};
  let mut positions = Vec::new();
  for (event, span) in Parser::new(markdown).into_offset_iter() {
    if !matches!(event, Event::Start(Tag::Emphasis)) {
      continue;
    }
    let Some(text) = markdown.get(span.clone()) else {
      continue;
    };
    let boundary = |ch: char| {
      ch.is_whitespace() || (ch.is_ascii_punctuation() && !matches!(ch, '_' | '*' | '\\'))
    };
    if text.starts_with('*')
      && text.ends_with('*')
      && !text.starts_with("**")
      && !text.ends_with("**")
      && markdown
        .get(..span.start)
        .and_then(|s| s.chars().next_back())
        .is_none_or(boundary)
      && markdown
        .get(span.end..)
        .and_then(|s| s.chars().next())
        .is_none_or(boundary)
    {
      positions.extend([span.start, span.end.saturating_sub(1)]);
    }
  }
  for i in positions {
    markdown.replace_range(i..i.saturating_add(1), "_");
  }
}

/// Writes table rules as `| --- |`: `htmd` uses a single dash, which some
/// Markdown parsers do not accept.
fn widen_table_rules(markdown: &str) -> String {
  let is_rule = |line: &str| {
    let line = line.trim();
    line.starts_with("| ") && line.contains('-') && line.chars().all(|c| "|-: ".contains(c))
  };
  let lines: Vec<String> = markdown
    .split('\n')
    .map(|line| {
      if is_rule(line) {
        line.replace('-', "---")
      } else {
        line.to_string()
      }
    })
    .collect();
  lines.join("\n")
}

/// Drops the backslash `htmd` puts before `&` and `$`. The original's
/// converters leave both alone, and `\$49.50` is not what the page says. Code
/// is copied as it is: a backslash there belongs to the page. An `&` that
/// would turn into an entity keeps its escape.
fn unescape_symbols(markdown: &str) -> String {
  let mut out = String::with_capacity(markdown.len());
  let mut rest = markdown;
  while let Some(at) = rest.find(['\\', '`']) {
    let (before, special) = rest.split_at(at);
    out.push_str(before);
    if special.starts_with('`') {
      let ticks = special
        .len()
        .saturating_sub(special.trim_start_matches('`').len());
      let (fence, body) = special.split_at(ticks);
      out.push_str(fence);
      // Without a closing run the backticks are plain text.
      let code = code_length(body, ticks).unwrap_or(0);
      let (code, after) = body.split_at(code);
      out.push_str(code);
      rest = after;
      continue;
    }
    let mut chars = special.chars();
    chars.next();
    let Some(escaped) = chars.next() else {
      rest = special;
      break;
    };
    let after = chars.as_str();
    if !(escaped == '$' || escaped == '&' && !starts_entity(after)) {
      out.push('\\');
    }
    out.push(escaped);
    rest = after;
  }
  out.push_str(rest);
  out
}

/// The length of a code span's body and its closing run of `ticks` backticks.
fn code_length(body: &str, ticks: usize) -> Option<usize> {
  let mut from = 0usize;
  while let Some(found) = body.get(from..)?.find('`') {
    let start = from.saturating_add(found);
    let tail = body.get(start..)?;
    let run = tail
      .len()
      .saturating_sub(tail.trim_start_matches('`').len());
    let end = start.saturating_add(run);
    if run == ticks {
      return Some(end);
    }
    from = end;
  }
  None
}

/// Whether text after an `&` completes an entity such as `amp;` or `#39;`.
fn starts_entity(text: &str) -> bool {
  text.split_once(';').is_some_and(|(name, _)| {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '#')
  })
}

#[cfg(test)]
mod tests {
  #[test]
  fn emphasis_preserves_literal_and_intraword_stars() {
    let mut text = "A *note* a*b*c **strong** \x60*x*\x60".to_string();
    super::normalize_emphasis(&mut text);
    assert_eq!(text, "A _note_ a*b*c **strong** \x60*x*\x60");
  }
  use super::*;

  #[test]
  fn converts_headings_and_links() {
    let markdown = parse_markdown("<h1>Hello</h1><p><a href=\"https://example.com\">Link</a></p>");
    assert!(markdown.contains("# Hello"));
    assert!(markdown.contains("[Link](https://example.com)"));
  }

  #[test]
  fn converts_gfm_tables() {
    let html = r#"
      <table>
        <thead><tr><th>Language</th><th>Type</th></tr></thead>
        <tbody><tr><td>Rust</td><td>Systems</td></tr></tbody>
      </table>
    "#;
    let markdown = parse_markdown(html);
    assert!(markdown.contains("Language"));
    assert!(markdown.contains("| Rust"));
    assert!(markdown.contains("| --- | --- |"));
  }

  #[test]
  fn prices_and_ampersands_read_like_the_page() {
    assert_eq!(
      parse_markdown("<p>R&amp;D costs $49.50 &amp; tax</p>"),
      "R&D costs $49.50 & tax"
    );
    // Text that spells an entity stays escaped, and so do other symbols.
    assert_eq!(unescape_symbols(r"\&amp; \*x\* \\$"), r"\&amp; \*x\* \\$");
    // A backslash inside code is the page's own.
    let code = "`a \\& b` \\& c\n```tex\nx \\& y \\$\n```\n\\$5 `open";
    let expected = "`a \\& b` & c\n```tex\nx \\& y \\$\n```\n$5 `open";
    assert_eq!(unescape_symbols(code), expected);
  }

  #[test]
  fn empty_input_yields_empty_output() {
    assert_eq!(parse_markdown(""), "");
  }
}
