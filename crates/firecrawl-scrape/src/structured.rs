//! Deterministic output formats over cleaned content. Selectors run only for
//! opted-in formats and share a per-document result budget.
use crate::transformers::{is_markdown_content_type, resolve_url_with_base_href};
use firecrawl_types::{Document, ScrapeFailure, ScrapeOptions, options::Format};
use kuchikiki::{NodeRef, Selectors, parse_html, traits::TendrilSink};
use regex::Regex;
use serde_json::{Value, json};
use std::{
  collections::{HashMap, HashSet},
  sync::LazyLock,
};

const BUDGET: usize = 5000;
type Rules = Vec<(String, Rule)>;
struct Rule {
  selector: String,
  list: bool,
  output: Output,
}
enum Output {
  Text,
  Html,
  Attr(String),
  Nested(Rules),
}

fn split_selector(raw: &str) -> (&str, Option<&str>) {
  let mut escaped = false;
  let mut quote = None;
  let mut depth = 0_usize;
  let mut split = None;
  for (i, c) in raw.char_indices() {
    if escaped {
      escaped = false;
      continue;
    }
    if c == '\\' {
      escaped = true;
      continue;
    }
    if let Some(delimiter) = quote {
      if c == delimiter {
        quote = None;
      }
    } else {
      match c {
        '\'' | '"' => quote = Some(c),
        '[' => depth = depth.saturating_add(1),
        ']' => depth = depth.saturating_sub(1),
        '@' if depth == 0 => split = Some(i),
        _ => {}
      }
    }
  }
  match split {
    Some(at) => {
      let (selector, attr) = raw.split_at(at);
      (selector, Some(attr))
    }
    None => (raw, None),
  }
}

fn rules(value: &Value, depth: usize, count: &mut usize) -> Result<Rules, String> {
  let fields = value
    .as_object()
    .filter(|o| !o.is_empty())
    .ok_or("Expected non-empty parse rules")?;
  if depth > 5 {
    return Err("Parse rules exceed maximum depth of 5".into());
  }
  let mut out = Vec::new();
  for (key, v) in fields {
    *count = count.saturating_add(1);
    if *count > 100
      || key.trim().is_empty()
      || matches!(key.as_str(), "__proto__" | "prototype" | "constructor")
    {
      return Err("Invalid parse rule key or too many fields".into());
    }
    let (selector, list, output) = if let Some(s) = v.as_str() {
      let (sel, attr) = split_selector(s.trim());
      (sel, false, Value::from(attr.unwrap_or("text")))
    } else {
      let obj = v.as_object().ok_or("Invalid parse rule")?;
      if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "selector" | "type" | "output"))
      {
        return Err("Unknown parse rule field".into());
      }
      let list = match v.get("type") {
        None => false,
        Some(t) if t == "list" => true,
        Some(t) if t == "item" => false,
        _ => return Err("Invalid parse rule type".into()),
      };
      (
        v.get("selector")
          .and_then(Value::as_str)
          .ok_or("Missing selector")?,
        list,
        v.get("output").cloned().unwrap_or_else(|| json!("text")),
      )
    };
    let selector = selector.trim();
    if selector.is_empty() || selector.len() > 1000 || Selectors::compile(selector).is_err() {
      return Err("Invalid CSS selector in parse rules".into());
    }
    let output = match output.as_str() {
      Some("text") => Output::Text,
      Some("html") => Output::Html,
      Some(s) if s.starts_with('@') => {
        let attr = s.trim_start_matches('@').trim();
        if s.starts_with("@@")
          || !attr.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
          || !attr
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
        {
          return Err("Invalid attribute name".into());
        }
        Output::Attr(attr.to_ascii_lowercase())
      }
      None if output.is_object() => Output::Nested(rules(&output, depth.saturating_add(1), count)?),
      _ => return Err("Invalid parse output".into()),
    };
    out.push((
      key.clone(),
      Rule {
        selector: selector.into(),
        list,
        output,
      },
    ));
  }
  Ok(out)
}

pub fn validate(options: &ScrapeOptions) -> Result<(), String> {
  let mut found = false;
  for format in &options.formats {
    if let Format::Parse { rules: spec } = format {
      if found {
        return Err("Only one parse format may be specified".into());
      }
      rules(spec, 1, &mut 0)?;
      found = true;
    }
  }
  Ok(())
}

#[derive(Default)]
struct Budget {
  used: usize,
  truncated: bool,
}
impl Budget {
  fn take(&mut self) -> bool {
    if self.used >= BUDGET {
      self.truncated = true;
      return false;
    }
    self.used = self.used.saturating_add(1);
    true
  }
}
fn clean(s: &str) -> String {
  s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn evaluate(node: &NodeRef, rules: &Rules, budget: &mut Budget) -> Value {
  let mut result = serde_json::Map::new();
  for (name, rule) in rules {
    let mut values = Vec::new();
    if budget.take()
      && let Ok(matches) = node.select(&rule.selector)
    {
      for element in matches {
        if element.as_node() == node {
          continue;
        }
        if rule.list && !budget.take() {
          break;
        }
        let n = element.as_node();
        let v = match &rule.output {
          Output::Text => Value::String(clean(&n.text_contents())),
          Output::Html => Value::String(n.children().map(|c| c.to_string()).collect()),
          Output::Attr(attr) => Value::from(element.attributes.borrow().get(attr.as_str())),
          Output::Nested(children) => evaluate(n, children, budget),
        };
        if !rule.list || !v.is_null() {
          values.push(v);
        }
        if !rule.list {
          break;
        }
      }
    }
    result.insert(
      name.clone(),
      if rule.list {
        Value::Array(values)
      } else {
        values.pop().unwrap_or(Value::Null)
      },
    );
  }
  Value::Object(result)
}

fn labeled_links(root: &NodeRef, base: &str) -> Vec<Value> {
  let resolution = url::Url::parse(base)
    .ok()
    .map(|url| firecrawl_core::html::base_href_of_document(root, &url))
    .unwrap_or_else(|| base.into());
  let mut labels = HashMap::new();
  let mut urls = Vec::new();
  if let Ok(anchors) = root.select("a[href]") {
    for a in anchors {
      let attrs = a.attributes.borrow();
      let Some(href) = attrs.get("href").map(str::trim).filter(|h| !h.is_empty()) else {
        continue;
      };
      let Some(link) = resolve_url_with_base_href(href, &resolution, "") else {
        continue;
      };
      let label = clean(&a.text_contents());
      if !labels.contains_key(&link) {
        urls.push(link.clone());
      }
      labels
        .entry(link)
        .and_modify(|old: &mut String| {
          if old.is_empty() {
            old.clone_from(&label)
          }
        })
        .or_insert(label);
    }
  }
  urls
    .into_iter()
    .map(|url| json!({"text":labels.remove(&url),"url":url}))
    .collect()
}

static MAIL: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r"(?i)[a-z0-9_+%.-]+@[a-z0-9-]+(?:\.[a-z0-9-]+)*\.[a-z]{2,63}\b").ok()
});
static PHONE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"\+[1-9](?:[ ()\-.]*[0-9]){6,14}\b").ok());
fn contacts(root: &NodeRef, email: bool) -> Vec<String> {
  let mut values = Vec::new();
  let mut seen = HashSet::new();
  let Some(pattern) = (if email { MAIL.as_ref() } else { PHONE.as_ref() }) else {
    return values;
  };
  let mut extract = |text: &str| {
    for m in pattern.find_iter(text) {
      let value = if email {
        let v = m.as_str().to_ascii_lowercase();
        if v.starts_with('.')
          || v.contains("..")
          || v.contains(".@")
          || [".png", ".jpg", ".jpeg", ".webp", ".gif", ".svg"]
            .iter()
            .any(|ext| v.ends_with(ext))
        {
          continue;
        }
        v
      } else {
        let digits: String = m.as_str().chars().filter(char::is_ascii_digit).collect();
        if digits.starts_with('1') && digits.len() != 11 {
          continue;
        }
        format!("+{digits}")
      };
      if seen.insert(value.clone()) {
        values.push(value);
      }
    }
  };
  if let Ok(anchors) = root.select("a[href]") {
    for a in anchors {
      if let Some((scheme, raw)) = a
        .attributes
        .borrow()
        .get("href")
        .and_then(|s| s.split_once(':'))
        && scheme.eq_ignore_ascii_case(if email { "mailto" } else { "tel" })
      {
        let encoded = raw
          .split(['?', '#'])
          .next()
          .unwrap_or_default()
          .replace('+', "%2B");
        if let Some((decoded, _)) = url::form_urlencoded::parse(encoded.as_bytes()).next() {
          extract(&decoded);
        }
      }
    }
  }
  let mut text = String::new();
  for event in root.traverse() {
    use kuchikiki::iter::NodeEdge;
    let node = match event {
      NodeEdge::Start(ref n) | NodeEdge::End(ref n) => n,
    };
    if let NodeEdge::Start(n) = &event
      && let Some(t) = n.as_text()
    {
      text.push_str(&t.borrow());
    }
    if let Some(el) = node.as_element()
      && matches!(
        el.name.local.as_ref(),
        "p" | "div" | "li" | "td" | "tr" | "br" | "section" | "article" | "h1" | "h2"
      )
    {
      text.push('\n');
    }
  }
  extract(&text);
  values
}

pub(crate) fn derive(opts: &ScrapeOptions, doc: &mut Document) -> Result<(), ScrapeFailure> {
  let labels = matches!(
    opts.format_of_type("links"),
    Some(Format::Links { include_text: true })
  );
  if !(labels
    || opts.has_format("emails")
    || opts.has_format("phoneNumbers")
    || opts.has_format("parse"))
  {
    return Ok(());
  }
  let html = doc.html.as_deref().unwrap_or_default();
  let root = parse_html().one(html).document_node;
  if let Some(Format::Parse { rules: spec }) = opts.format_of_type("parse") {
    let normalized = rules(spec, 1, &mut 0).map_err(|inner| ScrapeFailure::Unknown { inner })?;
    let mut budget = Budget::default();
    doc.parsed = Some(evaluate(&root, &normalized, &mut budget));
    if budget.truncated {
      let warning =
        "Parse rule evaluation reached the maximum node budget; results were truncated.";
      doc.warning = Some(match doc.warning.take() {
        Some(w) => format!("{w} {warning}"),
        None => warning.into(),
      });
    }
  }
  let root = if is_markdown_content_type(doc.metadata.content_type.as_deref()) {
    let md = doc
      .markdown
      .as_deref()
      .or(doc.raw_html.as_deref())
      .unwrap_or_default();
    parse_html()
      .one(crate::md_html::markdown_to_html(md))
      .document_node
  } else {
    root
  };
  if let Ok(nodes) = root.select("script,style,noscript,template") {
    for n in nodes.collect::<Vec<_>>() {
      n.as_node().detach();
    }
  }
  if labels {
    let base = doc
      .metadata
      .url
      .as_deref()
      .or(doc.metadata.source_url.as_deref())
      .unwrap_or_default();
    let links = labeled_links(&root, base);
    doc.links = Some(
      links
        .iter()
        .filter_map(|l| l.get("url")?.as_str().map(String::from))
        .collect(),
    );
    doc.links_with_text = Some(links);
  }
  if opts.has_format("emails") {
    doc.emails = Some(contacts(&root, true));
  }
  if opts.has_format("phoneNumbers") {
    doc.phone_numbers = Some(contacts(&root, false));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn deterministic_formats() -> Result<(), Box<dyn std::error::Error>> {
    let opts: ScrapeOptions = serde_json::from_value(json!({"formats":[
      {"type":"parse","rules":{"items":{"selector":"li","type":"list","output":{"name":"b","url":"a@href"}},"none":".absent","ids":{"type":"list","selector":"li","output":"@id"}}},
      {"type":"links","includeText":true},"emails","phoneNumbers"]}))?;
    validate(&opts)?;
    let mut doc=Document{html:Some(r#"<ul><li id="AA"><b>  Red   Widget </b><a href="/x"></a></li><li><a href="/x"> Order </a></li></ul><a href="mailto:Hi%2BTest@example.org">Email</a><p>+1 (415) 555-0199</p><script>x@invalid.com</script>"#.into()),..Default::default()};
    doc.metadata.url = Some("https://example.org/shop".into());
    derive(&opts, &mut doc)?;
    assert_eq!(
      doc.parsed,
      Some(
        json!({"items":[{"name":"Red Widget","url":"/x"},{"name":null,"url":"/x"}],"none":null,"ids":["AA"]})
      )
    );
    assert_eq!(
      doc.links_with_text.and_then(|v| v.first().cloned()),
      Some(json!({"url":"https://example.org/x","text":"Order"}))
    );
    assert_eq!(doc.emails, Some(vec!["hi+test@example.org".into()]));
    assert_eq!(doc.phone_numbers, Some(vec!["+14155550199".into()]));
    Ok(())
  }
  #[test]
  fn bounded_selectors() {
    for v in [
      json!({}),
      json!({"constructor":"a"}),
      json!({"field":"["}),
      json!({"a":{"selector":"li","type":"bad"}}),
    ] {
      assert!(rules(&v, 1, &mut 0).is_err());
    }
    let root = parse_html().one("<b>x</b>".repeat(BUDGET)).document_node;
    let mut budget = Budget::default();
    if let Ok(spec) = rules(
      &json!({"entries":{"selector":"b","type":"list"}}),
      1,
      &mut 0,
    ) {
      let _ = evaluate(&root, &spec, &mut budget);
    }
    assert!(budget.truncated);
  }
}
