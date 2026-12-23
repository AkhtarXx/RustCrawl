//! Markdown source negotiation and link/image filtering, ported from
//! `apps/api/src/scraper/scrapeURL/lib/markdownOptions.ts`.
//!
//! `with_markdown_negotiation_headers` adds the `Accept` header for a
//! markdown `sourcePreference` when the caller did not set one;
//! `apply_markdown_format_options` strips links and/or images while leaving
//! fenced/indented code blocks, inline code spans and raw HTML untouched.

use firecrawl_types::options::{Format, MarkdownOptions, MarkdownSource};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::collections::{BTreeMap, BTreeSet};

/// `isDirectMarkdownContentType`: `text/markdown` or `text/x-markdown`,
/// ignoring parameters and casing.
pub fn is_direct_markdown_content_type(content_type: Option<&str>) -> bool {
  let Some(content_type) = content_type else {
    return false;
  };
  let media_type = content_type
    .split(';')
    .next()
    .unwrap_or_default()
    .trim()
    .to_ascii_lowercase();
  matches!(media_type.as_str(), "text/markdown" | "text/x-markdown")
}

fn markdown_options(formats: &[Format]) -> Option<&MarkdownOptions> {
  formats.iter().find_map(|format| match format {
    Format::Markdown(options) => Some(options),
    _ => None,
  })
}

fn source_preference(formats: &[Format]) -> Option<&[MarkdownSource]> {
  markdown_options(formats).and_then(|options| options.source_preference.as_deref())
}

/// `prefersMarkdownDirect`: the first preference is `markdown-direct`.
pub fn prefers_markdown_direct(formats: &[Format]) -> bool {
  source_preference(formats)
    .is_some_and(|pref| pref.first() == Some(&MarkdownSource::MarkdownDirect))
}

/// `requiresMarkdownDirectOnly`: `markdown-direct` is preferred and
/// `html-conversion` is not an allowed fallback.
pub fn requires_markdown_direct_only(formats: &[Format]) -> bool {
  source_preference(formats).is_some_and(|pref| {
    pref.contains(&MarkdownSource::MarkdownDirect)
      && !pref.contains(&MarkdownSource::HtmlConversion)
  })
}

/// `isRawBase64Only`: the request asks for nothing but rawBase64.
pub fn is_raw_base64_only(formats: &[Format]) -> bool {
  !formats.is_empty()
    && formats
      .iter()
      .all(|format| matches!(format, Format::RawBase64))
}

fn has_header_case_insensitive(headers: Option<&BTreeMap<String, String>>, name: &str) -> bool {
  headers.is_some_and(|headers| headers.keys().any(|key| key.eq_ignore_ascii_case(name)))
}

/// `withMarkdownNegotiationHeaders`: returns the headers with an `Accept`
/// header when `sourcePreference` requests one and the caller did not already
/// specify one. Otherwise returns the headers unchanged.
pub fn with_markdown_negotiation_headers(
  headers: Option<&BTreeMap<String, String>>,
  formats: &[Format],
) -> Option<BTreeMap<String, String>> {
  let Some(pref) = source_preference(formats) else {
    return headers.cloned();
  };
  if pref.is_empty() || has_header_case_insensitive(headers, "accept") {
    return headers.cloned();
  }
  let accept = match pref.first()? {
    MarkdownSource::MarkdownDirect => {
      if requires_markdown_direct_only(formats) {
        "text/markdown, text/x-markdown;q=0.9"
      } else {
        "text/markdown, text/x-markdown;q=0.9, text/html;q=0.8, */*;q=0.5"
      }
    }
    MarkdownSource::HtmlConversion => {
      if pref.contains(&MarkdownSource::MarkdownDirect) {
        "text/html, application/xhtml+xml;q=0.9, text/markdown;q=0.8, text/x-markdown;q=0.7, */*;q=0.5"
      } else {
        "text/html, application/xhtml+xml;q=0.9, */*;q=0.8"
      }
    }
  };
  let mut out = headers.cloned().unwrap_or_default();
  out.insert("Accept".to_string(), accept.to_string());
  Some(out)
}

/// Applies the `markdown` format's `includeLinks` / `includeImages` options.
pub(crate) fn filter(source: &mut String, options: &MarkdownOptions) {
  if options.include_links != Some(false) && options.include_images != Some(false) {
    return;
  }
  *source = apply_markdown_format_options(
    source,
    options.include_links != Some(false),
    options.include_images != Some(false),
  );
}

fn normalize_ref_label(label: &str) -> String {
  label
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
    .to_lowercase()
}

#[derive(Debug, Clone)]
enum NodeKind {
  Link {
    id: String,
    autolink: bool,
    label_start: usize,
    label_end: usize,
    suffix_start: usize,
  },
  Image {
    id: String,
  },
}

#[derive(Debug, Clone)]
struct InlineNode {
  kind: NodeKind,
  start: usize,
  end: usize,
  parent: Option<usize>,
}

/// Finds the byte offset of the `]` matching the `[` at the start of
/// `fragment`, skipping escapes and inline code spans and balancing nested
/// brackets.
fn label_end(fragment: &str) -> Option<usize> {
  if !fragment.starts_with('[') {
    return None;
  }
  let mut depth = 0_usize;
  let mut escaped = false;
  let mut code = 0;
  let mut chars = fragment.char_indices().peekable();
  while let Some((offset, ch)) = chars.next() {
    if escaped {
      escaped = false;
      continue;
    }
    if ch == '\x60' {
      let mut run = 1_usize;
      while chars.next_if(|(_, c)| *c == '\x60').is_some() {
        run = run.saturating_add(1);
      }
      if code == 0 {
        code = run;
      } else if code == run {
        code = 0;
      }
    } else if code == 0 {
      match ch {
        '\\' => escaped = true,
        '[' => depth = depth.saturating_add(1),
        ']' => {
          depth = depth.saturating_sub(1);
          if depth == 0 {
            return Some(offset);
          }
        }
        _ => {}
      }
    }
  }
  None
}

fn has_image_descendant(nodes: &[InlineNode], index: usize) -> bool {
  nodes
    .iter()
    .enumerate()
    .any(|(i, node)| matches!(node.kind, NodeKind::Image { .. }) && is_descendant(nodes, i, index))
}

fn is_descendant(nodes: &[InlineNode], mut index: usize, ancestor: usize) -> bool {
  let mut hops = 0_usize;
  while let Some(parent) = nodes.get(index).and_then(|node| node.parent) {
    if parent == ancestor {
      return true;
    }
    index = parent;
    hops = hops.saturating_add(1);
    if hops > nodes.len() {
      return false;
    }
  }
  false
}

fn is_ascii_letter(byte: u8) -> bool {
  byte.is_ascii_alphabetic()
}

fn is_tag_name_char(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':')
}

/// Replaces raw HTML comments, `<script>`/`<style>`/`<pre>` blocks and
/// inline/block tags with spaces of the same byte length, preserving line
/// breaks. Parsing the masked text with pulldown-cmark then finds Markdown
/// links outside raw HTML tags even when a line starts with a block tag,
/// while offsets still index the original source.
fn mask_raw_html(source: &str) -> String {
  let bytes = source.as_bytes();
  let len = bytes.len();
  let mut masked = bytes.to_vec();
  let mut i = 0_usize;
  let lower = source.to_ascii_lowercase();
  let lower_bytes = lower.as_bytes();
  let mask = |masked: &mut [u8], start: usize, end: usize| {
    let len = masked.len();
    let end = end.min(len);
    let start = start.min(len);
    for byte in masked.iter_mut().take(end).skip(start) {
      if !matches!(*byte, b'\n' | b'\r') {
        *byte = b'x';
      }
    }
  };
  while i < len {
    if bytes.get(i) != Some(&b'<') {
      i = i.saturating_add(1);
      continue;
    }
    // Autolinks are Markdown, not raw HTML tags.
    if let Some(gt) = bytes
      .get(i.saturating_add(1)..)
      .and_then(|tail| tail.iter().position(|b| *b == b'>'))
      .map(|pos| i.saturating_add(1).saturating_add(pos))
    {
      let inner = source.get(i.saturating_add(1)..gt).unwrap_or_default();
      if !inner.is_empty()
        && !inner.chars().any(char::is_whitespace)
        && (inner.contains("://")
          || inner.contains('@')
          || inner.to_ascii_lowercase().starts_with("mailto:"))
      {
        i = gt.saturating_add(1);
        continue;
      }
    }
    // HTML comment.
    if bytes
      .get(i..i.saturating_add(4))
      .is_some_and(|slice| slice == b"<!--")
    {
      let close = lower_bytes
        .get(i.saturating_add(4)..)
        .and_then(|tail| tail.windows(3).position(|w| w == b"-->"))
        .map(|pos| i.saturating_add(4).saturating_add(pos).saturating_add(3));
      if let Some(end) = close {
        mask(&mut masked, i, end);
        i = end;
      } else {
        i = i.saturating_add(1);
      }
      continue;
    }
    let mut j = i.saturating_add(1);
    let closing = bytes.get(j) == Some(&b'/');
    if closing {
      j = j.saturating_add(1);
    }
    let Some(first) = bytes.get(j).copied() else {
      i = i.saturating_add(1);
      continue;
    };
    if !is_ascii_letter(first) {
      i = i.saturating_add(1);
      continue;
    }
    let name_start = j;
    while bytes.get(j).copied().is_some_and(is_tag_name_char) {
      j = j.saturating_add(1);
    }
    let tag_name = lower.get(name_start..j).unwrap_or_default();
    // Scan attributes to the closing `>`, respecting quoted values.
    let mut quote: Option<u8> = None;
    let mut tag_end: Option<usize> = None;
    while let Some(&ch) = bytes.get(j) {
      if let Some(q) = quote {
        if ch == q {
          quote = None;
        }
      } else if ch == b'"' || ch == b'\'' {
        quote = Some(ch);
      } else if ch == b'>' {
        tag_end = Some(j.saturating_add(1));
        break;
      }
      j = j.saturating_add(1);
    }
    let Some(tag_end) = tag_end else {
      i = i.saturating_add(1);
      continue;
    };
    let self_closing = bytes.get(tag_end.saturating_sub(2)) == Some(&b'/');
    let mut end = tag_end;
    if !closing && !self_closing && matches!(tag_name, "script" | "style" | "pre") {
      let close_marker = format!("</{tag_name}");
      let mut search = tag_end;
      while search < len {
        let Some(pos) = lower_bytes
          .get(search..)
          .and_then(|tail| find_subslice(tail, close_marker.as_bytes()))
          .map(|pos| search.saturating_add(pos))
        else {
          break;
        };
        let after = pos.saturating_add(close_marker.len());
        let Some(gt) = bytes
          .get(after..)
          .and_then(|tail| tail.iter().position(|b| *b == b'>'))
          .map(|offset| after.saturating_add(offset))
        else {
          break;
        };
        let between = source.get(after..gt).unwrap_or_default().trim();
        if between.is_empty() {
          end = gt.saturating_add(1);
          break;
        }
        search = after;
      }
    }
    mask(&mut masked, i, end);
    i = end;
  }
  match String::from_utf8(masked) {
    Ok(text) => text,
    Err(_) => source.to_string(),
  }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
  if needle.is_empty() || haystack.len() < needle.len() {
    return None;
  }
  haystack
    .windows(needle.len())
    .position(|window| window == needle)
}

fn collect_nodes(source: &str, masked: &str) -> Vec<InlineNode> {
  let parser = Parser::new_ext(
    masked,
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
  );
  let mut nodes: Vec<InlineNode> = Vec::new();
  let mut stack: Vec<usize> = Vec::new();
  for (event, span) in parser.into_offset_iter() {
    match event {
      Event::Start(Tag::Link { link_type, id, .. }) => {
        let fragment = source.get(span.clone()).unwrap_or_default();
        let autolink = fragment.starts_with('<')
          || matches!(
            link_type,
            pulldown_cmark::LinkType::Autolink | pulldown_cmark::LinkType::Email
          );
        let (label_start, label_end, suffix_start) = if autolink {
          (span.start, span.end, span.end)
        } else if let Some(close) = label_end(fragment) {
          (
            span.start.saturating_add(1),
            span.start.saturating_add(close),
            span.start.saturating_add(close).saturating_add(1),
          )
        } else {
          (span.start, span.start, span.end)
        };
        let parent = stack.last().copied();
        let index = nodes.len();
        nodes.push(InlineNode {
          kind: NodeKind::Link {
            id: id.to_string(),
            autolink,
            label_start,
            label_end: label_end.min(span.end),
            suffix_start: suffix_start.min(span.end),
          },
          start: span.start,
          end: span.end,
          parent,
        });
        stack.push(index);
      }
      Event::Start(Tag::Image { id, .. }) => {
        let parent = stack.last().copied();
        let index = nodes.len();
        nodes.push(InlineNode {
          kind: NodeKind::Image { id: id.to_string() },
          start: span.start,
          end: span.end,
          parent,
        });
        stack.push(index);
      }
      Event::End(TagEnd::Link | TagEnd::Image) => {
        stack.pop();
      }
      _ => {}
    }
  }
  nodes
}

#[allow(clippy::too_many_arguments)]
fn transform_range(
  source: &str,
  start: usize,
  end: usize,
  nodes: &[InlineNode],
  parent: Option<usize>,
  strip_links: bool,
  strip_images: bool,
  used: &mut BTreeSet<String>,
  stripped: &mut BTreeSet<String>,
) -> String {
  let mut children: Vec<usize> = nodes
    .iter()
    .enumerate()
    .filter(|(_, node)| node.parent == parent && node.start >= start && node.end <= end)
    .map(|(index, _)| index)
    .collect();
  children.sort_by_key(|index| nodes.get(*index).map(|node| node.start).unwrap_or(0));

  let mut out = String::new();
  let mut cursor = start;
  for index in children {
    let Some(node) = nodes.get(index) else {
      continue;
    };
    if node.start < cursor || node.end > end {
      continue;
    }
    out.push_str(source.get(cursor..node.start).unwrap_or_default());
    let mut consume_end = node.end;
    if let NodeKind::Link {
      autolink: false,
      suffix_start,
      ..
    } = &node.kind
      && *suffix_start == node.end
      && source
        .get(node.end..)
        .is_some_and(|tail| tail.starts_with("[]"))
    {
      // Pulldown omits the empty `[]` of a collapsed reference from the
      // link span; consume it with the link.
      consume_end = node.end.saturating_add(2);
    }
    match &node.kind {
      NodeKind::Image { id } => {
        let key = normalize_ref_label(id);
        if strip_images {
          if !key.is_empty() {
            stripped.insert(key);
          }
        } else {
          if !key.is_empty() {
            used.insert(key);
          }
          out.push_str(source.get(node.start..node.end).unwrap_or_default());
        }
      }
      NodeKind::Link {
        id,
        autolink,
        label_start,
        label_end,
        suffix_start,
      } => {
        let key = normalize_ref_label(id);
        if *autolink {
          if strip_links {
            let inner = source
              .get(node.start.saturating_add(1)..node.end.saturating_sub(1))
              .unwrap_or_default();
            let lower = inner.to_ascii_lowercase();
            if lower.starts_with("mailto:") {
              out.push_str(inner.get(7..).unwrap_or_default());
            } else {
              out.push_str(inner);
            }
          } else {
            out.push_str(source.get(node.start..node.end).unwrap_or_default());
          }
        } else {
          let label_out = transform_range(
            source,
            *label_start,
            *label_end,
            nodes,
            Some(index),
            strip_links,
            strip_images,
            used,
            stripped,
          );
          let had_image_syntax = strip_images && has_image_descendant(nodes, index);
          if strip_links {
            if !key.is_empty() {
              stripped.insert(key);
            }
            if had_image_syntax {
              out.push_str(label_out.trim());
            } else {
              out.push_str(&label_out);
            }
          } else if had_image_syntax && label_out.trim().is_empty() {
            if !key.is_empty() {
              stripped.insert(key);
            }
          } else {
            if !key.is_empty() {
              used.insert(key);
            }
            let label = if had_image_syntax {
              label_out.trim()
            } else {
              label_out.as_str()
            };
            out.push('[');
            out.push_str(label);
            out.push(']');
            out.push_str(source.get(*suffix_start..node.end).unwrap_or_default());
            out.push_str(source.get(node.end..consume_end).unwrap_or_default());
          }
        }
      }
    }
    cursor = consume_end;
  }
  out.push_str(source.get(cursor..end).unwrap_or_default());
  out
}

fn apply_markdown_format_options(
  markdown: &str,
  include_links: bool,
  include_images: bool,
) -> String {
  let strip_links = !include_links;
  let strip_images = !include_images;
  if !strip_links && !strip_images {
    return markdown.to_string();
  }

  let masked = mask_raw_html(markdown);
  let parser = Parser::new_ext(
    &masked,
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
  );
  let defs: Vec<(String, std::ops::Range<usize>)> = parser
    .reference_definitions()
    .iter()
    .map(|(id, def)| (normalize_ref_label(id), def.span.clone()))
    .collect();
  let nodes = collect_nodes(markdown, &masked);

  let mut used = BTreeSet::new();
  let mut stripped = BTreeSet::new();
  let transformed = transform_range(
    markdown,
    0,
    markdown.len(),
    &nodes,
    None,
    strip_links,
    strip_images,
    &mut used,
    &mut stripped,
  );

  // Reference definitions live outside inline nodes, so remove them from the
  // transformed output by re-running the transformation with skip ranges.
  let mut skip_ranges: Vec<(usize, usize)> = Vec::new();
  for (key, span) in &defs {
    let should_drop = !used.contains(key) && (strip_links || stripped.contains(key));
    if should_drop {
      let mut end = span.end.min(markdown.len());
      if markdown
        .get(end..)
        .is_some_and(|tail| tail.starts_with("\r\n"))
      {
        end = end.saturating_add(2);
      } else if markdown
        .get(end..)
        .is_some_and(|tail| tail.starts_with('\n'))
      {
        end = end.saturating_add(1);
      }
      skip_ranges.push((span.start.min(markdown.len()), end));
    }
  }

  let output = if skip_ranges.is_empty() {
    transformed
  } else {
    // Remove the definition lines from the original before transforming, but
    // keep node offsets valid by blanking the range with a same-length cut in
    // the final output instead: locate the definition text in `transformed`.
    let mut text = transformed;
    for (key, span) in &defs {
      let should_drop = !used.contains(key) && (strip_links || stripped.contains(key));
      if !should_drop {
        continue;
      }
      let def_text = markdown.get(span.clone()).unwrap_or_default();
      if def_text.is_empty() {
        continue;
      }
      if let Some(pos) = text.find(def_text) {
        let mut end = pos.saturating_add(def_text.len());
        if text.get(end..).is_some_and(|tail| tail.starts_with("\r\n")) {
          end = end.saturating_add(2);
        } else if text.get(end..).is_some_and(|tail| tail.starts_with('\n')) {
          end = end.saturating_add(1);
        }
        text.replace_range(pos..end, "");
      }
    }
    text
  };

  normalize_markdown_lines(&output)
}

/// Collapses runs of blank lines in text outside fenced/indented code,
/// removes leading/trailing non-code blank lines and trims trailing
/// whitespace from the final non-code line, matching the chunk assembly of
/// the original `applyMarkdownFormatOptions`.
fn normalize_markdown_lines(text: &str) -> String {
  let lines: Vec<&str> = text.split('\n').collect();
  let mut code = vec![false; lines.len()];
  let mut fence: Option<(char, usize)> = None;
  for (line, is_code) in lines.iter().zip(&mut code) {
    if let Some((ch, len)) = fence {
      *is_code = true;
      let trimmed = line.trim_start();
      let run = trimmed.chars().take_while(|c| *c == ch).count();
      if run >= len
        && trimmed
          .get(run..)
          .is_some_and(|suffix| suffix.trim().is_empty())
      {
        fence = None;
      }
      continue;
    }
    let trimmed = line.trim_start();
    let indent = line.len().saturating_sub(trimmed.len());
    if indent <= 3 {
      let ch = trimmed.chars().next();
      if matches!(ch, Some('`' | '~')) {
        let ch = ch.unwrap_or('`');
        let run = trimmed.chars().take_while(|c| *c == ch).count();
        let info = trimmed.get(run..).unwrap_or_default();
        if run >= 3 && !(ch == '`' && info.contains('`')) {
          fence = Some((ch, run));
          *is_code = true;
          continue;
        }
      }
    }
    if line.starts_with("    ") || line.starts_with('\t') {
      *is_code = true;
    }
  }

  // Blank lines that sit inside indented code blocks are code-adjacent and
  // must be preserved.
  let mut preserve_blank = vec![false; lines.len()];
  for (index, ((line, &is_code), preserve)) in
    lines.iter().zip(&code).zip(&mut preserve_blank).enumerate()
  {
    if line.trim().is_empty() && !is_code {
      let prev_indented = (0..index)
        .rev()
        .find(|i| !lines.get(*i).map(|l| l.trim().is_empty()).unwrap_or(false))
        .is_some_and(|i| {
          code.get(i).copied().unwrap_or(false)
            && lines
              .get(i)
              .is_some_and(|l| l.starts_with("    ") || l.starts_with('\t'))
        });
      let next_indented = (index.saturating_add(1)..lines.len())
        .find(|i| !lines.get(*i).map(|l| l.trim().is_empty()).unwrap_or(false))
        .is_some_and(|i| {
          code.get(i).copied().unwrap_or(false)
            && lines
              .get(i)
              .is_some_and(|l| l.starts_with("    ") || l.starts_with('\t'))
        });
      *preserve = prev_indented && next_indented;
    }
  }

  let mut out: Vec<String> = Vec::new();
  let mut consecutive_blank = 0_usize;
  for ((line, &is_code), &preserve) in lines.iter().zip(&code).zip(&preserve_blank) {
    let is_blank = line.trim().is_empty();
    if is_blank && !is_code && !preserve {
      consecutive_blank = consecutive_blank.saturating_add(1);
      if consecutive_blank <= 1 {
        out.push(String::new());
      }
      continue;
    }
    consecutive_blank = 0;
    out.push((*line).to_string());
  }

  let is_code_line = |line: &String| {
    let trimmed = line.trim_start();
    line.starts_with("    ")
      || line.starts_with('\t')
      || trimmed.starts_with("```")
      || trimmed.starts_with("~~~")
  };
  while out
    .first()
    .is_some_and(|line| line.trim().is_empty() && !is_code_line(line))
  {
    out.remove(0);
  }
  while out
    .last()
    .is_some_and(|line| line.trim().is_empty() && !is_code_line(line))
  {
    out.pop();
  }
  if let Some(last) = out.last_mut()
    && !is_code_line(last)
  {
    *last = last.trim_end().to_string();
  }
  out.join("\n")
}

#[cfg(test)]
mod tests {
  use super::*;
  use firecrawl_types::options::MarkdownSource;

  fn formats(pref: &[MarkdownSource]) -> Vec<Format> {
    vec![Format::Markdown(MarkdownOptions {
      source_preference: Some(pref.to_vec()),
      ..Default::default()
    })]
  }

  #[test]
  fn detects_direct_markdown_content_types() {
    assert!(is_direct_markdown_content_type(Some("text/markdown")));
    assert!(is_direct_markdown_content_type(Some(
      "TEXT/MARKDOWN; charset=utf-8"
    )));
    assert!(is_direct_markdown_content_type(Some("text/x-markdown")));
    assert!(!is_direct_markdown_content_type(Some("text/plain")));
    assert!(!is_direct_markdown_content_type(Some("text/html")));
    assert!(!is_direct_markdown_content_type(None));
  }

  #[test]
  fn negotiation_headers_follow_source_preference() {
    use MarkdownSource::*;
    let direct_only = formats(&[MarkdownDirect]);
    assert!(prefers_markdown_direct(&direct_only));
    assert!(requires_markdown_direct_only(&direct_only));
    assert_eq!(
      with_markdown_negotiation_headers(None, &direct_only),
      Some(BTreeMap::from([(
        "Accept".to_string(),
        "text/markdown, text/x-markdown;q=0.9".to_string()
      )]))
    );

    let direct_first = formats(&[MarkdownDirect, HtmlConversion]);
    assert!(prefers_markdown_direct(&direct_first));
    assert!(!requires_markdown_direct_only(&direct_first));
    assert_eq!(
      with_markdown_negotiation_headers(None, &direct_first).and_then(|h| h.get("Accept").cloned()),
      Some("text/markdown, text/x-markdown;q=0.9, text/html;q=0.8, */*;q=0.5".to_string())
    );

    let html_first = formats(&[HtmlConversion, MarkdownDirect]);
    assert!(!prefers_markdown_direct(&html_first));
    assert_eq!(
      with_markdown_negotiation_headers(None, &html_first)
        .and_then(|h| h.get("Accept").cloned()),
      Some("text/html, application/xhtml+xml;q=0.9, text/markdown;q=0.8, text/x-markdown;q=0.7, */*;q=0.5".to_string())
    );

    let html_only = formats(&[HtmlConversion]);
    assert_eq!(
      with_markdown_negotiation_headers(None, &html_only).and_then(|h| h.get("Accept").cloned()),
      Some("text/html, application/xhtml+xml;q=0.9, */*;q=0.8".to_string())
    );

    // Caller-provided Accept wins case-insensitively.
    let provided = BTreeMap::from([("accept".to_string(), "application/octet-stream".to_string())]);
    assert_eq!(
      with_markdown_negotiation_headers(Some(&provided), &direct_only),
      Some(provided.clone())
    );

    // Unset sourcePreference leaves headers untouched.
    let plain = vec![Format::markdown()];
    let headers = BTreeMap::from([("X-Test".to_string(), "1".to_string())]);
    assert_eq!(
      with_markdown_negotiation_headers(Some(&headers), &plain),
      Some(headers)
    );
  }

  #[test]
  fn filters_inline_reference_shortcut_and_autolinks() {
    let md = [
      "Visit [Firecrawl](https://firecrawl.dev \"Homepage\") and [**Bold** link](https://en.wikipedia.org/wiki/Rust_(programming_language)).",
      "Angle link: [Space](<https://example.com/a b>).",
      "Reference: [Guide][g], collapsed [Docs][], shortcut [Blog].",
      "Autolink: <https://example.com/auto>, <mailto:hi@example.com>, and <user@example.com>.",
      "Image kept: ![Logo](https://example.com/logo.png) and ![RefImg][img].",
      "Linked image keeps image: [![Badge](https://example.com/badge.svg)](https://example.com/ci).",
      "",
      "[g]: https://example.com/guide",
      "[Docs]: https://example.com/docs",
      "[Blog]: https://example.com/blog",
      "[img]: https://example.com/ref.png",
    ]
    .join("\n");
    let out = apply_markdown_format_options(&md, false, true);
    assert!(out.contains("Visit Firecrawl and **Bold** link."), "{out}");
    assert!(out.contains("Angle link: Space."), "{out}");
    assert!(
      out.contains("Reference: Guide, collapsed Docs, shortcut Blog."),
      "{out}"
    );
    assert!(
      out.contains("Autolink: https://example.com/auto, hi@example.com, and user@example.com."),
      "{out}"
    );
    assert!(
      out.contains("Image kept: ![Logo](https://example.com/logo.png) and ![RefImg][img]."),
      "{out}"
    );
    assert!(
      out.contains("Linked image keeps image: ![Badge](https://example.com/badge.svg)."),
      "{out}"
    );
    assert!(!out.contains("[g]:"), "{out}");
    assert!(!out.contains("[Docs]:"), "{out}");
    assert!(!out.contains("[Blog]:"), "{out}");
    assert!(out.contains("[img]: https://example.com/ref.png"), "{out}");
  }

  #[test]
  fn filters_images_and_keeps_links() {
    let md = [
      "# Title",
      "",
      "![Hero](https://example.com/hero.png \"Hero\")",
      "",
      "Inline ![Icon](https://example.com/icon.png) text with [a link](https://example.com/page).",
      "Linked image only: [![Badge](https://example.com/badge.svg)](https://example.com/ci)",
      "Linked image with text: [![Logo](https://example.com/logo.png) Home](https://example.com)",
      "Ref image: ![Diagram][diag] and ref link: [Spec][spec].",
      "",
      "[diag]: https://example.com/diagram.png",
      "[spec]: https://example.com/spec",
    ]
    .join("\n");
    let out = apply_markdown_format_options(&md, true, false);
    assert!(!out.contains("hero.png"), "{out}");
    assert!(!out.contains("icon.png"), "{out}");
    assert!(!out.contains("badge.svg"), "{out}");
    assert!(!out.contains("logo.png"), "{out}");
    assert!(!out.contains("diagram.png"), "{out}");
    assert!(!out.contains("[diag]:"), "{out}");
    assert!(out.contains("[a link](https://example.com/page)"), "{out}");
    assert!(
      out.contains("Linked image with text: [Home](https://example.com)"),
      "{out}"
    );
    assert!(out.contains("[Spec][spec]"), "{out}");
    assert!(out.contains("[spec]: https://example.com/spec"), "{out}");
    assert!(!out.contains("[](https://example.com/ci)"), "{out}");
  }

  #[test]
  fn strips_both_links_and_images_and_preserves_inline_code() {
    let md = "[![Logo](https://example.com/logo.png) Home](https://example.com) — see [Guide](https://example.com/guide) ![pic](https://example.com/p.png)";
    let out = apply_markdown_format_options(md, false, false);
    assert_eq!(out, "Home — see Guide");

    let md = [
      "Inline `[keep](https://example.com)` and `![keep](img.png)`.",
      "",
      "```markdown",
      "[code-link](https://example.com)",
      "![code-img](https://example.com/img.png)",
      "```",
      "",
      "~~~md",
      "[tilde-link](https://example.com)",
      "~~~",
      "",
      "Outside [strip](https://example.com) and ![drop](https://example.com/drop.png).",
    ]
    .join("\n");
    let out = apply_markdown_format_options(&md, false, false);
    assert!(out.contains("`[keep](https://example.com)`"), "{out}");
    assert!(out.contains("`![keep](img.png)`"), "{out}");
    assert!(out.contains("[code-link](https://example.com)"), "{out}");
    assert!(
      out.contains("![code-img](https://example.com/img.png)"),
      "{out}"
    );
    assert!(out.contains("[tilde-link](https://example.com)"), "{out}");
    assert!(out.contains("Outside strip and ."), "{out}");
  }

  #[test]
  fn preserves_indented_code_raw_html_and_blockquote_fences() {
    let indented = [
      "    const link = '[literal](https://example.com)';",
      "",
      "",
      "    const img = '![pic](https://example.com/a.png)';",
      "",
      "See [docs](https://example.com).",
    ]
    .join("\n");
    assert_eq!(
      apply_markdown_format_options(&indented, false, false),
      [
        "    const link = '[literal](https://example.com)';",
        "",
        "",
        "    const img = '![pic](https://example.com/a.png)';",
        "",
        "See docs.",
      ]
      .join("\n")
    );

    let with_html = [
      r#"<div data-label="[keep](https://example.com)">See [strip](https://example.com)</div>"#,
      "<!-- [comment](https://example.com) ![img](https://example.com/a.png) -->",
      "<script>const s = '[script-link](https://example.com)';</script>",
    ]
    .join("\n");
    assert_eq!(
      apply_markdown_format_options(&with_html, false, false),
      [
        r#"<div data-label="[keep](https://example.com)">See strip</div>"#,
        "<!-- [comment](https://example.com) ![img](https://example.com/a.png) -->",
        "<script>const s = '[script-link](https://example.com)';</script>",
      ]
      .join("\n")
    );

    let quoted = [
      "> ```md",
      "> [quoted-code](https://example.com)",
      "> ![quoted-img](https://example.com/a.png)",
      "> ```",
      "",
      "[not-a-ref]: https://example.com trailing literal text",
    ]
    .join("\n");
    assert_eq!(apply_markdown_format_options(&quoted, false, false), quoted);
  }

  #[test]
  fn filter_entry_point_keeps_legacy_expectations() {
    let options = MarkdownOptions {
      include_links: Some(false),
      ..Default::default()
    };
    let mut text="[**α**](a(b)) [![img][id]](target) [url][id] <https://x.test> \x60[x](a)\x60\n\n[id]: https://example.org/img".to_owned();
    filter(&mut text, &options);
    assert_eq!(
      text,
      "**α** ![img][id] url https://x.test \x60[x](a)\x60\n\n[id]: https://example.org/img"
    );
    let mut text = "![logo](a(b)) [keep](url)\n\n~~~\n![code](a)\n~~~".to_owned();
    filter(
      &mut text,
      &MarkdownOptions {
        include_images: Some(false),
        ..Default::default()
      },
    );
    assert_eq!(text, " [keep](url)\n\n~~~\n![code](a)\n~~~");
  }
}
