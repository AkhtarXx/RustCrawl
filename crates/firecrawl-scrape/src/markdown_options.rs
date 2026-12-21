//! Edit the original Markdown using CommonMark source ranges. This preserves
//! unrelated whitespace, code spans, tables, and the spelling of kept links.
use firecrawl_types::options::MarkdownOptions;
use pulldown_cmark::{Event, Options, Parser, Tag};
use std::collections::HashSet;

pub(crate) fn filter(source: &mut String, options: &MarkdownOptions) {
  let links = options.include_links == Some(false);
  let images = options.include_images == Some(false);
  if !links && !images {
    return;
  }
  let parser = Parser::new_ext(
    source,
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
  );
  let defs: Vec<_> = parser
    .reference_definitions()
    .iter()
    .map(|(id, def)| (id.to_lowercase(), def.span.clone()))
    .collect();
  let mut kept = HashSet::new();
  let mut removed = HashSet::new();
  let mut cuts = Vec::new();
  let mut skip_until = 0;
  for (event, span) in parser.into_offset_iter() {
    if span.start < skip_until {
      continue;
    }
    let (image, id) = match event {
      Event::Start(Tag::Link { id, .. }) => (false, id),
      Event::Start(Tag::Image { id, .. }) => (true, id),
      _ => continue,
    };
    let strip = if image { images } else { links };
    if !id.is_empty() {
      let refs = if strip { &mut removed } else { &mut kept };
      refs.insert(id.to_lowercase());
    }
    if !strip {
      continue;
    }
    if image {
      skip_until = span.end;
      cuts.push(span);
      continue;
    }
    let Some(fragment) = source.get(span.clone()) else {
      continue;
    };
    if fragment.starts_with('<') && fragment.ends_with('>') {
      let start = if fragment
        .get(1..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("mailto:"))
      {
        8
      } else {
        1
      };
      cuts.push(span.start..span.start.saturating_add(start));
      cuts.push(span.end.saturating_sub(1)..span.end);
    } else if let Some(end) = label_end(fragment) {
      cuts.push(span.start..span.start.saturating_add(1));
      cuts.push(span.start.saturating_add(end)..span.end);
    }
  }
  for (id, span) in defs {
    if !kept.contains(&id) && (links || removed.contains(&id)) {
      cuts.push(span);
    }
  }
  if cuts.is_empty() {
    return;
  }
  cuts.sort_unstable_by_key(|range| range.start);
  let mut result = String::with_capacity(source.len());
  let mut offset = 0;
  for cut in cuts {
    if offset < cut.start {
      result.push_str(source.get(offset..cut.start).unwrap_or_default());
    }
    offset = offset.max(cut.end);
  }
  result.push_str(source.get(offset..).unwrap_or_default());
  *source = result;
}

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

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn respects_code_inline_nested_and_shared_reference_definitions() {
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
