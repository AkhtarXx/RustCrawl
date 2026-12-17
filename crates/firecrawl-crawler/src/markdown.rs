//! Link extraction from markdown and plaintext bodies, ported from
//! `apps/api/src/scraper/scrapeURL/lib/extractLinksFromMarkdown.ts`
//! (`isMarkdownContentType` and `extractLinksFromMarkdown`), which the
//! original crawler uses for pages served as `text/markdown` (e.g. llms.txt).
//!
//! The Rust `regex` crate has no look-around, so the original's inline
//! code-span pattern (`(`+)(?:(?!\1)[^\n])*\1`) is re-implemented
//! procedurally: a backtick run blanks out through the next run of at least
//! the same length. The approximation is over-inclusive â€” it may blank text
//! the original kept â€” which only ever removes candidate links, never
//! invents one.

use url::Url;

/// Media types treated as markdown bodies. Ported from
/// `MARKDOWN_CONTENT_TYPES`.
const MARKDOWN_CONTENT_TYPES: &[&str] = &["text/plain", "text/markdown", "text/x-markdown"];

/// Whether a `Content-Type` header value is served text authored as
/// markdown. Ported from `isMarkdownContentType`: media types are
/// case-insensitive and may carry parameters (`"; charset="`).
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
  MARKDOWN_CONTENT_TYPES.contains(&media_type.as_str())
}

/// The compiled link patterns of `extractLinksFromMarkdown`. Compiled per
/// call: they are small, and this keeps a pattern bug from becoming a
/// compile-time panic under the workspace's `panic = "deny"` lint.
struct MarkdownPatterns {
  image: regex::Regex,
  inline_link: regex::Regex,
  reference_definition: regex::Regex,
  autolink: regex::Regex,
  bare_url: regex::Regex,
}

impl MarkdownPatterns {
  fn compile() -> Option<Self> {
    Some(Self {
      image: regex::Regex::new(r"!\[[^\]]*\]\([^)]*\)").ok()?,
      inline_link: regex::Regex::new(
        r#"\[[^\]]*\]\(\s*(<[^>\n]*>|[^)\s]+)(?:\s+["'][^"']*["'])?\s*\)"#,
      )
      .ok()?,
      reference_definition: regex::Regex::new(r"(?m)^[ \t]{0,3}\[[^\]]+\]:[ \t]*(<[^>]+>|\S+)")
        .ok()?,
      autolink: regex::Regex::new(r"<((?:https?://|mailto:)[^>\s]+)>").ok()?,
      bare_url: regex::Regex::new(r#"(?:^|[\s(<])(https?://[^\s<>"'`)\]]+)"#).ok()?,
    })
  }
}

/// Blanks out fenced blocks and inline code spans. Port of `stripCode`.
fn strip_code(text: &str) -> String {
  let mut out: Vec<String> = Vec::new();
  let mut fence: Option<(char, usize)> = None;

  for line in text.split('\n') {
    let marker = fence_marker(line);
    if let Some((fence_char, fence_length)) = fence {
      // A closing fence carries no info string: same marker, at least as
      // long, and nothing trailing it (`line.slice(match[0].length).trim()`).
      let closes = match marker {
        Some((marker_char, marker_length, consumed)) => {
          marker_char == fence_char
            && marker_length >= fence_length
            && line
              .get(consumed..)
              .is_some_and(|rest| rest.trim().is_empty())
        }
        None => false,
      };
      if closes {
        fence = None;
      }
      out.push(String::new());
      continue;
    }

    if let Some((marker_char, marker_length, _)) = marker {
      fence = Some((marker_char, marker_length));
      out.push(String::new());
      continue;
    }

    out.push(blank_code_spans(line));
  }

  out.join("\n")
}

/// The `^[ \t]{0,3}(`{3,}|~{3,})` fence marker: (marker char, run length,
/// byte offset of indent + run).
fn fence_marker(line: &str) -> Option<(char, usize, usize)> {
  let mut indent = 0usize;
  for byte in line.bytes() {
    if (byte == b' ' || byte == b'\t') && indent < 3 {
      indent = indent.saturating_add(1);
    } else {
      break;
    }
  }
  let rest = line.get(indent..)?;
  let first = rest.chars().next()?;
  if first != '`' && first != '~' {
    return None;
  }
  let run = rest.chars().take_while(|&c| c == first).count();
  if run < 3 {
    return None;
  }
  let run_bytes = rest
    .chars()
    .take(run)
    .map(char::len_utf8)
    .fold(0usize, |sum, len| sum.saturating_add(len));
  Some((first, run, indent.saturating_add(run_bytes)))
}

/// Blanks inline code spans on one line, leaving the line's length intact.
/// See the module docs for how this approximates the original regex.
fn blank_code_spans(line: &str) -> String {
  let bytes = line.as_bytes();
  // Maximal backtick runs as (start, length), in order.
  let mut runs: Vec<(usize, usize)> = Vec::new();
  let mut start: Option<usize> = None;
  let mut length = 0usize;
  for (i, &byte) in bytes.iter().enumerate() {
    if byte == b'`' {
      if start.is_none() {
        start = Some(i);
        length = 0;
      }
      length = length.saturating_add(1);
    } else if let Some(run_start) = start.take() {
      runs.push((run_start, length));
    }
  }
  if let Some(run_start) = start {
    runs.push((run_start, length));
  }

  let mut blanked = bytes.to_vec();
  let mut run_index = 0usize;
  while let Some((opener_start, opener_length)) = runs.get(run_index).copied() {
    let closer = runs
      .get(run_index.saturating_add(1)..)
      .and_then(|later| later.iter().position(|(_, len)| *len >= opener_length))
      .map(|offset| run_index.saturating_add(1).saturating_add(offset));
    let Some(closer_index) = closer else {
      run_index = run_index.saturating_add(1);
      continue;
    };
    let (closer_start, closer_length) = runs.get(closer_index).copied().unwrap_or((0, 0));
    let end = closer_start.saturating_add(opener_length);
    if let Some(slice) = blanked.get_mut(opener_start..end) {
      for byte in slice.iter_mut() {
        *byte = b' ';
      }
    }
    // The closing run's first `opener_length` backticks were consumed, like
    // the original's match. Leftover backticks of a longer run can open the
    // next span; a fully consumed run cannot.
    let leftover = closer_length.saturating_sub(opener_length);
    if leftover > 0 {
      if let Some(entry) = runs.get_mut(closer_index) {
        *entry = (end, leftover);
      }
      run_index = closer_index;
    } else {
      run_index = closer_index.saturating_add(1);
    }
  }

  String::from_utf8_lossy(&blanked).into_owned()
}

/// Resolves one found destination against the base URL. Port of `resolve`:
/// `<...>` wrappers are unwrapped, bare URLs lose trailing punctuation
/// (`[.,;:!?]+$`), empty and anchor-only targets are dropped, and anything
/// unparseable is discarded.
fn resolve(href: &str, base_url: &str, trim_punctuation: bool) -> Option<String> {
  let mut candidate = href.trim();
  if candidate.starts_with('<') && candidate.ends_with('>') {
    let inner_end = candidate.len().saturating_sub(1);
    candidate = candidate.get(1..inner_end).unwrap_or_default().trim();
  }
  if trim_punctuation {
    candidate = candidate.trim_end_matches(['.', ',', ';', ':', '!', '?']);
  }
  if candidate.is_empty() || candidate.starts_with('#') {
    return None;
  }
  match Url::parse(base_url) {
    Ok(base) => base.join(candidate).ok().map(|url| url.to_string()),
    Err(_) => None,
  }
}

/// Extracts links from a markdown or plaintext body, excluding images.
/// Port of `extractLinksFromMarkdown`; the result is deduped in discovery
/// order, like the original's final `new Set`.
pub fn extract_links_from_markdown(text: &str, base_url: &str) -> Vec<String> {
  let Some(patterns) = MarkdownPatterns::compile() else {
    return Vec::new();
  };
  let stripped = strip_code(text);
  let body = patterns.image.replace_all(&stripped, " ");

  let mut links: Vec<String> = Vec::new();
  let mut push = |href: &str, trim_punctuation: bool| {
    if let Some(resolved) = resolve(href, base_url, trim_punctuation)
      && !links.contains(&resolved)
    {
      links.push(resolved);
    }
  };

  for capture in patterns.inline_link.captures_iter(&body) {
    if let Some(destination) = capture.get(1) {
      push(destination.as_str(), false);
    }
  }
  for capture in patterns.reference_definition.captures_iter(&body) {
    if let Some(destination) = capture.get(1) {
      push(destination.as_str(), false);
    }
  }
  for capture in patterns.autolink.captures_iter(&body) {
    if let Some(destination) = capture.get(1) {
      push(destination.as_str(), false);
    }
  }
  for capture in patterns.bare_url.captures_iter(&body) {
    if let Some(destination) = capture.get(1) {
      push(destination.as_str(), true);
    }
  }

  links
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn content_type_detection() {
    assert!(is_markdown_content_type(Some("text/markdown")));
    assert!(is_markdown_content_type(Some(
      "text/x-markdown; charset=utf-8"
    )));
    assert!(is_markdown_content_type(Some("TEXT/PLAIN")));
    assert!(!is_markdown_content_type(Some("text/html")));
    assert!(!is_markdown_content_type(None));
  }

  #[test]
  fn extracts_inline_reference_autolink_and_bare_links() {
    let text = "# Docs\n\
                See [the guide](/guide) and [reference][1].\n\
                [1]: https://example.com/reference\n\
                Also <https://example.com/angle> and\n\
                visit https://example.com/bare?x=1 today.\n";
    let links = extract_links_from_markdown(text, "https://example.com/");
    assert_eq!(
      links,
      vec![
        "https://example.com/guide".to_string(),
        "https://example.com/reference".to_string(),
        "https://example.com/angle".to_string(),
        "https://example.com/bare?x=1".to_string(),
      ]
    );
  }

  #[test]
  fn images_are_not_links() {
    let text = "![alt](https://example.com/pic.png)[real](https://example.com/real)";
    let links = extract_links_from_markdown(text, "https://example.com/");
    assert_eq!(links, vec!["https://example.com/real".to_string()]);
  }

  #[test]
  fn skips_fenced_blocks_and_code_spans() {
    let text = "```\n[link](https://example.com/in-fence)\n```\n\
                Use `code [x](https://example.com/in-span)` here.\n\
                [ok](https://example.com/ok)";
    let links = extract_links_from_markdown(text, "https://example.com/");
    assert_eq!(links, vec!["https://example.com/ok".to_string()]);
  }

  #[test]
  fn tilde_fences_do_not_close_backtick_fences() {
    // The `~~~` line does not close a backtick fence, so everything up to
    // the closing ``` is still code.
    let text = "```\n[no](https://example.com/no)\n~~~\n[still](https://example.com/still)\n```\n\
                [yes](https://example.com/yes)";
    let links = extract_links_from_markdown(text, "https://example.com/");
    assert_eq!(links, vec!["https://example.com/yes".to_string()]);
  }

  #[test]
  fn fenced_code_with_info_string_stays_open() {
    // "```js" opens a fence (info strings are allowed on openers only); the
    // second "```js" is not a closing fence because text trails it, so every
    // later line is still inside the block.
    let text = "```js\n[no](https://example.com/no)\n```js\n[yes](https://example.com/yes)";
    let links = extract_links_from_markdown(text, "https://example.com/");
    assert!(links.is_empty());
  }

  #[test]
  fn code_span_with_inner_single_backtick_is_blanked() {
    let text = "Use ``a `b` c`` and [ok](https://example.com/ok).";
    let links = extract_links_from_markdown(text, "https://example.com/");
    assert_eq!(links, vec!["https://example.com/ok".to_string()]);
  }

  #[test]
  fn anchors_and_empty_targets_are_dropped() {
    let text = "[jump](#top) [ok](https://example.com/ok)";
    let links = extract_links_from_markdown(text, "https://example.com");
    assert_eq!(links, vec!["https://example.com/ok".to_string()]);
  }

  #[test]
  fn bare_urls_lose_sentence_punctuation() {
    let links = extract_links_from_markdown(
      "go to (https://example.com/a), end. https://example.com/b!",
      "https://example.com",
    );
    assert_eq!(
      links,
      vec![
        "https://example.com/a".to_string(),
        "https://example.com/b".to_string(),
      ]
    );
  }
}
