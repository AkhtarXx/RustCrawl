//! Markdown â†’ HTML for the PDF engine's `html` format, ported from
//! `apps/api/src/scraper/scrapeURL/engines/pdf/markdownToHtml.ts`. The
//! original renders the extracted markdown back to HTML with
//! `marked.parse`; this module is the same job as a compact structural
//! renderer covering exactly the constructs the PDF extractor emits
//! (`pdf-inspector` markdown): ATX and setext headings, paragraphs, bullet
//! and ordered lists, GFM pipe tables, fenced code and thematic breaks,
//! plus the inline markup marked produces inside them (strong, emphasis,
//! code spans, links, images, hard breaks). Output formatting follows
//! marked's HTML shape (`<ul>\n<li>â€¦</li>\n</ul>\n`,
//! `<th align="center">`, `class="language-x"` code blocks, â€¦).
//!
//! Not covered, deliberately: blockquotes, nested lists, loose lists
//! (a blank line ends a list), table cell padding to header width and raw
//! inline HTML passthrough â€” raw HTML is escaped like the original's
//! `<pre>` fallback does. The renderer is total (it cannot throw), so the
//! original's fallback branch is unreachable here.

/// Escapes HTML text with the original `<pre>` fallback's replacement
/// table: `&` (always - the fallback's blanket `&` -> `&amp;` replaceAll,
/// so an already-encoded `&amp;` becomes `&amp;amp;` and still renders as
/// "&"), `<`, `>`, `"` and `'`.
pub fn escape_html(text: &str) -> String {
  let chars: Vec<char> = text.chars().collect();
  let mut out = String::with_capacity(text.len());
  let mut i = 0;
  while let Some(&c) = chars.get(i) {
    match c {
      '&' => out.push_str("&amp;"),
      '<' => out.push_str("&lt;"),
      '>' => out.push_str("&gt;"),
      '"' => out.push_str("&quot;"),
      '\'' => out.push_str("&#39;"),
      _ => out.push(c),
    }
    i = i.saturating_add(1);
  }
  out
}

/// `marked.parse(markdown)` for the PDF extractor's construct list.
pub fn markdown_to_html(markdown: &str) -> String {
  let mut lines: Vec<&str> = markdown
    .split('\n')
    .map(|line| line.trim_end_matches('\r'))
    .collect();
  // A trailing newline ends the last line; it does not open a new one
  // (otherwise an unclosed code fence would gain a phantom blank line).
  if markdown.ends_with('\n') {
    lines.pop();
  }
  let mut out = String::new();
  let mut i = 0;
  while let Some(&line) = lines.get(i) {
    if line.trim().is_empty() {
      i = i.saturating_add(1);
      continue;
    }
    if let Some(fence) = fence_start(line) {
      i = render_fence(&lines, i, fence, &mut out);
      continue;
    }
    if let Some((level, text)) = atx_heading(line) {
      out.push_str(&format!("<h{level}>{}</h{level}>\n", render_inline(&text)));
      i = i.saturating_add(1);
      continue;
    }
    if is_thematic_break(line) {
      out.push_str("<hr>\n");
      i = i.saturating_add(1);
      continue;
    }
    if starts_table(&lines, i) {
      i = render_table(&lines, i, &mut out);
      continue;
    }
    if list_marker(line).is_some() {
      i = render_list(&lines, i, &mut out);
      continue;
    }
    i = render_paragraph(&lines, i, &mut out);
  }
  out
}

// ---------------------------------------------------------------------------
// Block constructs.
// ---------------------------------------------------------------------------

/// A fenced code block opener: three or more backticks or tildes plus an
/// info string.
struct Fence {
  ch: char,
  len: usize,
  info: String,
}

fn fence_start(line: &str) -> Option<Fence> {
  let trimmed = line.trim_start();
  let ch = trimmed.chars().next()?;
  if ch != '`' && ch != '~' {
    return None;
  }
  let len = run_of(trimmed, ch);
  if len < 3 {
    return None;
  }
  let info: String = trimmed.chars().skip(len).collect();
  let info = info.trim().to_string();
  // A backtick fence's info string may not contain backticks.
  if ch == '`' && info.contains('`') {
    return None;
  }
  Some(Fence { ch, len, info })
}

/// `<pre><code[ class="language-x"]>â€¦</code></pre>`, the content escaped
/// and keeping its trailing newline, like marked.
fn render_fence(lines: &[&str], start: usize, fence: Fence, out: &mut String) -> usize {
  let mut code: Vec<&str> = Vec::new();
  let mut i = start.saturating_add(1);
  loop {
    match lines.get(i) {
      None => break,
      Some(&line) => {
        let trimmed = line.trim_start();
        let run = run_of(trimmed, fence.ch);
        if run >= fence.len && trimmed.chars().all(|c| c == fence.ch || c.is_whitespace()) {
          i = i.saturating_add(1);
          break;
        }
        code.push(line);
        i = i.saturating_add(1);
      }
    }
  }
  out.push_str("<pre><code");
  if let Some(lang) = fence.info.split_whitespace().next() {
    out.push_str(" class=\"language-");
    out.push_str(&escape_html(lang));
    out.push('"');
  }
  out.push('>');
  let mut content = code.join("\n");
  if !code.is_empty() {
    content.push('\n');
  }
  out.push_str(&escape_html(&content));
  out.push_str("</code></pre>\n");
  i
}

/// An ATX heading: one to six `#` followed by a space, closing `#`s
/// trimmed, like `<h2>Hello</h2>` for `## Hello ##`.
fn atx_heading(line: &str) -> Option<(usize, String)> {
  let trimmed = line.trim_start();
  let hashes = run_of(trimmed, '#');
  if hashes == 0 || hashes > 6 {
    return None;
  }
  let rest: String = trimmed.chars().skip(hashes).collect();
  // The `#`s must be followed by a space, a tab or nothing — `#hashtag`
  // is a paragraph, not a heading.
  if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
    return None;
  }
  let rest = rest.trim();
  // Closing `#`s are stripped only when a closing sequence (preceded by
  // whitespace, or the whole content) â€” `## C#` keeps its trailing hash.
  let stripped = rest.trim_end_matches('#');
  let text = if stripped.len() == rest.len() {
    rest
  } else if stripped.is_empty() || stripped.ends_with([' ', '\t']) {
    stripped.trim_end()
  } else {
    rest
  };
  Some((hashes, text.to_string()))
}

/// A thematic break: three or more `-`, `*` or `_` with nothing else.
fn is_thematic_break(line: &str) -> bool {
  let trimmed = line.trim();
  let Some(first) = trimmed.chars().next() else {
    return false;
  };
  if !matches!(first, '-' | '*' | '_') {
    return false;
  }
  let mut count: u32 = 0;
  let mut clean = true;
  for c in trimmed.chars() {
    if c == first {
      count = count.saturating_add(1);
    } else if !c.is_whitespace() {
      clean = false;
      break;
    }
  }
  count >= 3 && clean
}

/// The setext underline of a heading: `=` (h1) or `-` (h2).
fn setext_underline(line: Option<&str>) -> Option<usize> {
  let line = line?.trim();
  let first = line.chars().next()?;
  if first != '=' && first != '-' {
    return None;
  }
  if !line.chars().all(|c| c == first) {
    return None;
  }
  Some(if first == '=' { 1 } else { 2 })
}

/// A paragraph: plain text until a blank line or another block start. A
/// `=`/`-` underline turns the collected lines into a setext heading, like
/// `Foo\n---` rendering as `<h2>Foo</h2>`.
fn render_paragraph(lines: &[&str], start: usize, out: &mut String) -> usize {
  let mut collected: Vec<&str> = Vec::new();
  let mut i = start;
  while let Some(&line) = lines.get(i) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
      break;
    }
    // A `=`/`-` underline right under the collected text is a setext
    // heading â€” checked before the break conditions, since `---` alone is
    // also a thematic break.
    if !collected.is_empty()
      && let Some(level) = setext_underline(Some(trimmed))
    {
      out.push_str(&format!(
        "<h{level}>{}</h{level}>\n",
        render_inline(&collected.join("\n"))
      ));
      return i.saturating_add(1);
    }
    if fence_start(line).is_some() || atx_heading(line).is_some() || is_thematic_break(trimmed) {
      break;
    }
    if list_marker(line).is_some() || starts_table(lines, i) {
      break;
    }
    collected.push(line.trim_start());
    i = i.saturating_add(1);
  }
  if !collected.is_empty() {
    out.push_str(&format!(
      "<p>{}</p>\n",
      render_inline(&collected.join("\n"))
    ));
  }
  i
}

/// A list marker: `-`/`*`/`+` bullets or `N.`/`N)` ordinals, each followed
/// by a space or the line end.
#[derive(Debug, Clone, PartialEq)]
enum ListMarker {
  Bullet,
  Ordered { start: u64 },
}

fn list_marker(line: &str) -> Option<(ListMarker, String)> {
  let trimmed = line.trim_start();
  let first = trimmed.chars().next()?;
  match first {
    '-' | '*' | '+' => {
      let rest: String = trimmed.chars().skip(1).collect();
      if rest.is_empty() {
        return Some((ListMarker::Bullet, String::new()));
      }
      if !rest.starts_with([' ', '\t']) {
        return None;
      }
      Some((ListMarker::Bullet, rest.trim_start().to_string()))
    }
    '0'..='9' => {
      let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
      let rest: String = trimmed.chars().skip(digits.chars().count()).collect();
      let ch = rest.chars().next()?;
      if ch != '.' && ch != ')' {
        return None;
      }
      let after: String = rest.chars().skip(1).collect();
      if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
      }
      Some((
        ListMarker::Ordered {
          start: digits.parse().ok()?,
        },
        after.trim_start().to_string(),
      ))
    }
    _ => None,
  }
}

/// A tight list: `<ul>`/`<ol>[ start="N"]` with one `<li>` per line â€”
/// marked's shape. Continuation lines join the open item; a blank line ends
/// the list.
fn render_list(lines: &[&str], start: usize, out: &mut String) -> usize {
  let first = match list_marker(lines.get(start).copied().unwrap_or_default()) {
    Some((marker, _)) => marker,
    None => return start,
  };
  let ordered = matches!(first, ListMarker::Ordered { .. });
  let mut items: Vec<String> = Vec::new();
  let mut current: Option<String> = None;
  let mut i = start;
  while let Some(&line) = lines.get(i) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
      break;
    }
    match list_marker(line) {
      Some((marker, text)) => {
        if matches!(marker, ListMarker::Ordered { .. }) != ordered {
          break;
        }
        if let Some(item) = current.take() {
          items.push(item);
        }
        current = Some(text);
      }
      None => match current.as_mut() {
        Some(item) => {
          item.push('\n');
          item.push_str(trimmed);
        }
        None => break,
      },
    }
    i = i.saturating_add(1);
  }
  if let Some(item) = current.take() {
    items.push(item);
  }

  match first {
    ListMarker::Ordered { start: 1, .. } => out.push_str("<ol>\n"),
    ListMarker::Ordered { start, .. } => out.push_str(&format!("<ol start=\"{start}\">\n")),
    ListMarker::Bullet => out.push_str("<ul>\n"),
  }
  for item in &items {
    out.push_str(&format!("<li>{}</li>\n", render_inline(item)));
  }
  out.push_str(if ordered { "</ol>\n" } else { "</ul>\n" });
  i
}

/// A GFM table row: cells split on `|`, edge pipes dropped.
fn split_table_row(line: &str) -> Vec<String> {
  let trimmed = line.trim();
  let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
  let inner = inner.strip_suffix('|').unwrap_or(inner);
  inner
    .split('|')
    .map(|cell| cell.trim().to_string())
    .collect()
}

/// One delimiter cell: `Some(None)` for plain `---` (no align attribute),
/// `Some(Some(align))` for `:---`, `---:` and `:---:`, `None` for anything
/// that is not a delimiter cell.
fn delimiter_cell(cell: &str) -> Option<Option<&'static str>> {
  let cell = cell.trim();
  let left = cell.starts_with(':');
  let right = cell.ends_with(':');
  let core = cell.trim_start_matches(':').trim_end_matches(':').trim();
  if core.is_empty() || !core.chars().all(|c| c == '-') {
    return None;
  }
  Some(match (left, right) {
    (true, true) => Some("center"),
    (true, false) => Some("left"),
    (false, true) => Some("right"),
    (false, false) => None,
  })
}

/// The `| --- | :-: |` line under a table header, as one alignment per
/// column (`None` when the column carries no align attribute).
fn table_delimiter(line: Option<&str>) -> Option<Vec<Option<&'static str>>> {
  let trimmed = line?.trim();
  if trimmed.is_empty() || !trimmed.contains('-') {
    return None;
  }
  let mut aligns = Vec::new();
  for cell in split_table_row(trimmed) {
    aligns.push(delimiter_cell(&cell)?);
  }
  Some(aligns)
}

fn starts_table(lines: &[&str], i: usize) -> bool {
  matches!(lines.get(i), Some(line)
    if line.contains('|')
      && table_delimiter(lines.get(i.saturating_add(1)).copied()).is_some())
}

/// `<th align="center">` / `<td>`, marked's tablecell shape.
fn cell_tag(tag: &str, align: Option<&'static str>) -> String {
  match align {
    Some(align) => format!("<{tag} align=\"{align}\">"),
    None => format!("<{tag}>"),
  }
}

/// `<table>â€¦</table>` with the header row, the delimiter's alignments and
/// every following pipe row, in marked's layout.
fn render_table(lines: &[&str], start: usize, out: &mut String) -> usize {
  let aligns = match table_delimiter(lines.get(start.saturating_add(1)).copied()) {
    Some(aligns) => aligns,
    None => return start,
  };
  out.push_str("<table>\n<thead>\n<tr>\n");
  for (cell, align) in split_table_row(lines.get(start).copied().unwrap_or_default())
    .iter()
    .zip(aligns.iter())
  {
    out.push_str(&cell_tag("th", *align));
    out.push_str(&render_inline(cell));
    out.push_str("</th>\n");
  }
  out.push_str("</tr>\n</thead>\n");

  let mut body: Vec<Vec<String>> = Vec::new();
  let mut i = start.saturating_add(2);
  while let Some(&line) = lines.get(i) {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('|') {
      break;
    }
    body.push(split_table_row(trimmed));
    i = i.saturating_add(1);
  }
  if !body.is_empty() {
    out.push_str("<tbody>\n");
    for row in &body {
      out.push_str("<tr>\n");
      for (cell, align) in row.iter().zip(aligns.iter()) {
        out.push_str(&cell_tag("td", *align));
        out.push_str(&render_inline(cell));
        out.push_str("</td>\n");
      }
      out.push_str("</tr>\n");
    }
    out.push_str("</tbody>\n");
  }
  out.push_str("</table>\n");
  i
}

// ---------------------------------------------------------------------------
// Inline constructs.
// ---------------------------------------------------------------------------

/// Renders inline markdown: strong, emphasis, code spans, links, images,
/// hard breaks and entity-aware HTML escaping.
fn render_inline(text: &str) -> String {
  let chars: Vec<char> = text.chars().collect();
  let mut out = String::with_capacity(text.len());
  render_inline_into(&chars, &mut out);
  out
}

fn render_inline_into(chars: &[char], out: &mut String) {
  let mut i = 0;
  let mut pending_spaces: usize = 0;
  while let Some(&c) = chars.get(i) {
    match c {
      ' ' => {
        pending_spaces = pending_spaces.saturating_add(1);
        i = i.saturating_add(1);
      }
      '\n' => {
        // Two or more trailing spaces are a hard break; trailing
        // whitespace is otherwise dropped, like marked.
        if pending_spaces >= 2 {
          out.push_str("<br>");
        }
        pending_spaces = 0;
        out.push('\n');
        i = i.saturating_add(1);
      }
      '`' => {
        flush_spaces(out, &mut pending_spaces);
        let run = run_length_from(chars, i, '`');
        match find_marker_close(chars, i.saturating_add(run), '`', run) {
          Some(close) if close > i.saturating_add(run) => {
            let content: String = chars
              .get(i.saturating_add(run)..close)
              .unwrap_or(&[])
              .iter()
              .collect();
            out.push_str("<code>");
            out.push_str(&escape_html(content.trim()));
            out.push_str("</code>");
            i = close.saturating_add(run);
          }
          _ => {
            push_run(out, '`', run);
            i = i.saturating_add(run);
          }
        }
      }
      '!' if chars.get(i.saturating_add(1)) == Some(&'[') => {
        flush_spaces(out, &mut pending_spaces);
        match parse_bracket(chars, i.saturating_add(1)) {
          Some(((text_start, text_end), (url_start, url_end), after)) => {
            let alt: String = chars
              .get(text_start..text_end)
              .unwrap_or(&[])
              .iter()
              .collect();
            let url: String = chars
              .get(url_start..url_end)
              .unwrap_or(&[])
              .iter()
              .collect();
            out.push_str(&format!(
              "<img src=\"{}\" alt=\"{}\">",
              escape_html(&url),
              escape_html(&alt)
            ));
            i = after;
          }
          None => {
            out.push('!');
            i = i.saturating_add(1);
          }
        }
      }
      '[' => {
        flush_spaces(out, &mut pending_spaces);
        match parse_bracket(chars, i) {
          Some(((text_start, text_end), (url_start, url_end), after)) => {
            let url: String = chars
              .get(url_start..url_end)
              .unwrap_or(&[])
              .iter()
              .collect();
            out.push_str(&format!("<a href=\"{}\">", escape_html(&url)));
            render_inline_into(chars.get(text_start..text_end).unwrap_or(&[]), out);
            out.push_str("</a>");
            i = after;
          }
          None => {
            out.push('[');
            i = i.saturating_add(1);
          }
        }
      }
      '~' if run_length_from(chars, i, '~') == 2 => {
        flush_spaces(out, &mut pending_spaces);
        let content_start = i.saturating_add(2);
        match find_marker_close(chars, content_start, '~', 2) {
          Some(close) if close > content_start => {
            out.push_str("<del>");
            render_inline_into(chars.get(content_start..close).unwrap_or(&[]), out);
            out.push_str("</del>");
            i = close.saturating_add(2);
          }
          _ => {
            out.push_str("~~");
            i = content_start;
          }
        }
      }
      '*' | '_' => {
        flush_spaces(out, &mut pending_spaces);
        let run = run_length_from(chars, i, c);
        let len = run.min(2);
        // Intraword `_` never emphasizes, like CommonMark/marked.
        if c == '_'
          && matches!(i.checked_sub(1).and_then(|j| chars.get(j).copied()), Some(prev) if prev.is_alphanumeric())
        {
          push_run(out, c, run);
          i = i.saturating_add(run);
          continue;
        }
        let content_start = i.saturating_add(len);
        match find_marker_close(chars, content_start, c, len) {
          Some(close) if close > content_start => {
            let tag = if len == 2 { "strong" } else { "em" };
            out.push_str(&format!("<{tag}>"));
            render_inline_into(chars.get(content_start..close).unwrap_or(&[]), out);
            out.push_str(&format!("</{tag}>"));
            i = close.saturating_add(len);
          }
          _ => {
            push_run(out, c, run);
            i = i.saturating_add(run);
          }
        }
      }
      _ => {
        flush_spaces(out, &mut pending_spaces);
        match c {
          '<' => out.push_str("&lt;"),
          '>' => out.push_str("&gt;"),
          '"' => out.push_str("&quot;"),
          '\'' => out.push_str("&#39;"),
          '&' => out.push_str("&amp;"),
          _ => out.push(c),
        }
        i = i.saturating_add(1);
      }
    }
  }
}

fn flush_spaces(out: &mut String, pending: &mut usize) {
  for _ in 0..*pending {
    out.push(' ');
  }
  *pending = 0;
}

fn push_run(out: &mut String, ch: char, count: usize) {
  for _ in 0..count {
    out.push(ch);
  }
}

fn run_of(text: &str, ch: char) -> usize {
  text.chars().take_while(|&c| c == ch).count()
}

fn run_length_from(chars: &[char], start: usize, ch: char) -> usize {
  chars.iter().skip(start).take_while(|&&c| c == ch).count()
}

/// Finds the closing marker run of `len` characters at or after `from`.
fn find_marker_close(chars: &[char], from: usize, marker: char, len: usize) -> Option<usize> {
  let mut j = from;
  while let Some(&c) = chars.get(j) {
    if c == marker && run_length_from(chars, j, marker) >= len {
      if marker == '_' {
        // Intraword `_` never emphasizes, like CommonMark/marked.
        if matches!(chars.get(j.saturating_add(len)).copied(), Some(next) if next.is_alphanumeric())
        {
          j = j.saturating_add(run_length_from(chars, j, marker));
          continue;
        }
      }
      return Some(j);
    }
    j = j.saturating_add(1);
  }
  None
}

/// One parsed `[text](url)` structure: the link-text range, the url range,
/// and the index just past the closing `)`.
type BracketLink = ((usize, usize), (usize, usize), usize);

/// Parses `[text](url)` starting at the `[`. Returns the text and url
/// ranges plus the index just past the closing `)`; `None` when the
/// bracket structure is not a link.
fn parse_bracket(chars: &[char], open: usize) -> Option<BracketLink> {
  let text_start = open.saturating_add(1);
  let mut j = text_start;
  loop {
    match chars.get(j) {
      Some(']') => break,
      Some('[') | None => return None,
      Some(_) => j = j.saturating_add(1),
    }
  }
  let text_end = j;
  if chars.get(text_end.saturating_add(1)) != Some(&'(') {
    return None;
  }
  let url_start = text_end.saturating_add(2);
  let mut k = url_start;
  loop {
    match chars.get(k) {
      Some(')') => break,
      Some('(') | None => return None,
      Some(_) => k = k.saturating_add(1),
    }
  }
  Some(((text_start, text_end), (url_start, k), k.saturating_add(1)))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn renders_atx_headings() {
    assert_eq!(
      markdown_to_html("# Title\n\n## Sub heading ##\n"),
      "<h1>Title</h1>\n<h2>Sub heading</h2>\n"
    );
    // Seven hashes are not a heading.
    assert!(markdown_to_html("####### deep\n").starts_with("<p>"));
  }

  #[test]
  fn renders_setext_headings() {
    assert_eq!(
      markdown_to_html("Title\n=====\n\nSub\n---\n"),
      "<h1>Title</h1>\n<h2>Sub</h2>\n"
    );
  }

  #[test]
  fn renders_paragraphs_with_inline_markup() {
    assert_eq!(
      markdown_to_html("Hello **world** and *stars*.\n"),
      "<p>Hello <strong>world</strong> and <em>stars</em>.</p>\n"
    );
    assert_eq!(
      markdown_to_html("~~gone~~ and ~~ open\n"),
      "<p><del>gone</del> and ~~ open</p>\n"
    );
  }

  #[test]
  fn bold_inside_link_text_renders_nested() {
    assert_eq!(
      markdown_to_html("[**Firecrawl**](https://firecrawl.dev)\n"),
      "<p><a href=\"https://firecrawl.dev\"><strong>Firecrawl</strong></a></p>\n"
    );
  }

  #[test]
  fn escapes_html_and_preserves_entities() {
    // `&` starts an entity only before `#?\w+;`, like marked's escape rule.
    assert_eq!(
      markdown_to_html("A <tag> & &amp; \"q\" 'a'\n"),
      "<p>A &lt;tag&gt; &amp; &amp;amp; &quot;q&quot; &#39;a&#39;</p>\n"
    );
    assert_eq!(markdown_to_html("R&D budget\n"), "<p>R&amp;D budget</p>\n");
  }

  #[test]
  fn intraword_underscores_stay_literal() {
    assert_eq!(
      markdown_to_html("some_var_name\n"),
      "<p>some_var_name</p>\n"
    );
  }

  #[test]
  fn renders_bullet_and_ordered_lists() {
    assert_eq!(
      markdown_to_html("- a\n- b\n"),
      "<ul>\n<li>a</li>\n<li>b</li>\n</ul>\n"
    );
    assert_eq!(
      markdown_to_html("1. a\n2. b\n"),
      "<ol>\n<li>a</li>\n<li>b</li>\n</ol>\n"
    );
    // A list that does not start at 1 carries start, like marked.
    assert_eq!(
      markdown_to_html("3. c\n"),
      "<ol start=\"3\">\n<li>c</li>\n</ol>\n"
    );
    // Continuation lines stay inside the item; bold renders inline.
    assert_eq!(
      markdown_to_html("- first\n  wrapped\n- **second**\n"),
      "<ul>\n<li>first\nwrapped</li>\n<li><strong>second</strong></li>\n</ul>\n"
    );
  }

  #[test]
  fn renders_fenced_code_with_language_and_escaping() {
    assert_eq!(
      markdown_to_html("```js\nif (a < b) {\n  pass();\n}\n```\n"),
      "<pre><code class=\"language-js\">if (a &lt; b) {\n  pass();\n}\n</code></pre>\n"
    );
    assert_eq!(
      markdown_to_html("```\nplain\n```\n"),
      "<pre><code>plain\n</code></pre>\n"
    );
    // An unclosed fence runs to the end of input.
    assert_eq!(
      markdown_to_html("~~~\n till the end\n"),
      "<pre><code> till the end\n</code></pre>\n"
    );
  }

  #[test]
  fn renders_gfm_tables_with_alignment() {
    let markdown = "| h1 | h2 | h3 |\n| --- | :-: | --: |\n| a | b | c |\n";
    assert_eq!(
      markdown_to_html(markdown),
      concat!(
        "<table>\n<thead>\n<tr>\n",
        "<th>h1</th>\n",
        "<th align=\"center\">h2</th>\n",
        "<th align=\"right\">h3</th>\n",
        "</tr>\n</thead>\n",
        "<tbody>\n<tr>\n",
        "<td>a</td>\n",
        "<td align=\"center\">b</td>\n",
        "<td align=\"right\">c</td>\n",
        "</tr>\n</tbody>\n</table>\n",
      )
    );
  }

  #[test]
  fn renders_thematic_breaks() {
    assert_eq!(
      markdown_to_html("a\n\n---\n\nb\n"),
      "<p>a</p>\n<hr>\n<p>b</p>\n"
    );
  }

  #[test]
  fn renders_code_spans_images_and_hard_breaks() {
    assert_eq!(
      markdown_to_html("Use `go()` now.\n"),
      "<p>Use <code>go()</code> now.</p>\n"
    );
    assert_eq!(
      markdown_to_html("![Logo](logo.png)\n"),
      "<p><img src=\"logo.png\" alt=\"Logo\"></p>\n"
    );
    assert_eq!(
      markdown_to_html("line1  \nline2\n"),
      "<p>line1<br>\nline2</p>\n"
    );
  }

  #[test]
  fn mixed_document_renders_each_block_in_order() {
    let markdown = concat!(
      "# Report\n",
      "\n",
      "Intro paragraph.\n",
      "\n",
      "- one\n",
      "- two\n",
      "\n",
      "```python\n",
      "x = 1 < 2\n",
      "```\n",
    );
    assert_eq!(
      markdown_to_html(markdown),
      concat!(
        "<h1>Report</h1>\n",
        "<p>Intro paragraph.</p>\n",
        "<ul>\n<li>one</li>\n<li>two</li>\n</ul>\n",
        "<pre><code class=\"language-python\">x = 1 &lt; 2\n</code></pre>\n",
      )
    );
  }
}
