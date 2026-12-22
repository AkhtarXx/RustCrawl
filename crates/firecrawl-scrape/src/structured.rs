//! Deterministic output formats over cleaned content. Selectors run only for
//! opted-in formats and share a per-document result budget.
use crate::transformers::{is_markdown_content_type, resolve_url_with_base_href};
use firecrawl_types::{Document, ScrapeFailure, ScrapeOptions, options::Format};
use kuchikiki::{ElementData, NodeDataRef, NodeRef, parse_html, traits::TendrilSink};
use regex::Regex;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::LazyLock};

#[path = "contacts.rs"]
mod contacts;
#[path = "parse_selectors.rs"]
mod selectors;

static HTML_DOC_PREFIX_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)^\s*(?:<!doctype\s+html|<html\b)").ok());

const BUDGET: usize = 5000;
type Rules = Vec<(String, Rule)>;
struct Rule {
  selector: selectors::SelectorList,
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
    if selector.is_empty() || selector.len() > 1000 {
      return Err("Invalid CSS selector in parse rules".into());
    }
    let selector =
      selectors::compile(selector).map_err(|_| "Invalid CSS selector in parse rules")?;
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
        Output::Attr(attr.to_string())
      }
      None if output.is_object() => Output::Nested(rules(&output, depth.saturating_add(1), count)?),
      _ => return Err("Invalid parse output".into()),
    };
    out.push((
      key.clone(),
      Rule {
        selector,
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

const BOOLEAN_ATTRS: &[&str] = &[
  "autofocus",
  "autoplay",
  "async",
  "checked",
  "controls",
  "defer",
  "disabled",
  "hidden",
  "loop",
  "multiple",
  "open",
  "readonly",
  "required",
  "scoped",
  "selected",
];

fn find_attr(element: &NodeDataRef<ElementData>, key: &str) -> Option<String> {
  let attrs = element.attributes.borrow();
  attrs.map.iter().find_map(|(name, value)| {
    (name.ns.as_ref().is_empty() && name.local.as_ref() == key).then(|| value.value.clone())
  })
}

/// `element.attr(name) ?? element.attr(name.toLowerCase())` from cheerio,
/// with the HTML-namespace checks of `extractElementValue` and cheerio's
/// boolean / option / radio attribute value semantics.
fn extract_attr(element: &NodeDataRef<ElementData>, name: &str) -> Option<String> {
  let foreign = selectors::is_foreign_namespace(element);
  let lower = name.to_ascii_lowercase();
  let (lookup_name, found) = if foreign {
    (name.to_string(), find_attr(element, name))
  } else if let Some(value) = find_attr(element, name) {
    (name.to_string(), Some(value))
  } else {
    (lower.clone(), find_attr(element, &lower))
  };
  if let Some(value) = found {
    if !foreign
      && BOOLEAN_ATTRS
        .iter()
        .any(|attr| attr.eq_ignore_ascii_case(&lookup_name))
    {
      return Some(lookup_name);
    }
    return Some(value);
  }
  if lower == "value" {
    let tag = element.name.local.as_ref().to_ascii_lowercase();
    if tag == "option" {
      return Some(element.text_contents());
    }
    if tag == "input" {
      let kind = find_attr(element, "type").unwrap_or_default();
      if kind == "radio" || kind == "checkbox" {
        return Some("on".to_string());
      }
    }
  }
  None
}

fn extract_value(
  root: &NodeRef,
  element: &NodeDataRef<ElementData>,
  output: &Output,
  budget: &mut Budget,
) -> Value {
  let node = element.as_node();
  match output {
    Output::Text => Value::String(clean(&node.text_contents())),
    Output::Html => Value::String(node.children().map(|c| c.to_string()).collect()),
    Output::Attr(attr) => Value::from(extract_attr(element, attr)),
    Output::Nested(children) => evaluate(root, Some(node), children, budget),
  }
}

fn evaluate(root: &NodeRef, scope: Option<&NodeRef>, rules: &Rules, budget: &mut Budget) -> Value {
  let mut result = serde_json::Map::new();
  for (name, rule) in rules {
    let value = if !budget.take() {
      if rule.list {
        Value::Array(Vec::new())
      } else {
        Value::Null
      }
    } else {
      let matched = selectors::select(root, scope, &rule.selector);
      if rule.list {
        let mut values = Vec::new();
        let remaining = BUDGET.saturating_sub(budget.used);
        if matched.len() > remaining {
          budget.truncated = true;
        }
        let limit = matched.len().min(remaining);
        for element in matched.into_iter().take(limit) {
          if !budget.take() {
            break;
          }
          let v = extract_value(root, &element, &rule.output, budget);
          if !matches!(&rule.output, Output::Attr(_)) || !v.is_null() {
            values.push(v);
          }
        }
        Value::Array(values)
      } else {
        match matched.first() {
          Some(element) => extract_value(root, element, &rule.output, budget),
          None => Value::Null,
        }
      }
    };
    result.insert(name.clone(), value);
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

/// Derives `links` / `linksWithText` when the links format asked for anchor
/// text. Runs before images and metadata, like `deriveLinksFromHTML`.
pub(crate) fn derive_links(opts: &ScrapeOptions, doc: &mut Document) -> Result<(), ScrapeFailure> {
  if !matches!(
    opts.format_of_type("links"),
    Some(Format::Links { include_text: true })
  ) {
    return Ok(());
  }
  let html = doc.html.as_deref().unwrap_or_default();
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
    parse_html().one(html).document_node
  };
  if let Ok(nodes) = root.select("script,style,noscript,template") {
    for n in nodes.collect::<Vec<_>>() {
      n.as_node().detach();
    }
  }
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
  Ok(())
}

/// `performParse`: extracts structured data from the filtered HTML with the
/// declared rules and appends the truncation warning when the budget fired.
pub(crate) fn derive_parse(opts: &ScrapeOptions, doc: &mut Document) -> Result<(), ScrapeFailure> {
  let Some(Format::Parse { rules: spec }) = opts.format_of_type("parse") else {
    return Ok(());
  };
  let Some(html) = doc.html.as_deref() else {
    return Err(ScrapeFailure::Unknown {
      inner: "html is undefined -- this transformer is being called out of order".into(),
    });
  };
  let normalized = rules(spec, 1, &mut 0).map_err(|inner| ScrapeFailure::Unknown { inner })?;
  let root = parse_html().one(html).document_node;
  let mut budget = Budget::default();
  doc.parsed = Some(evaluate(&root, None, &normalized, &mut budget));
  if budget.truncated {
    let warning = "Parse rule evaluation reached the maximum node budget; results were truncated.";
    doc.warning = Some(match doc.warning.take() {
      Some(w) => format!("{w} {warning}"),
      None => warning.into(),
    });
  }
  Ok(())
}

/// `performContacts`: extracts deduplicated emails and phone numbers from the
/// filtered document. Markdown/plaintext bodies prefer `rawHtml` when it is
/// not an HTML document so conversion does not escape `_` or drop autolinks.
pub(crate) fn derive_contacts(
  opts: &ScrapeOptions,
  doc: &mut Document,
) -> Result<(), ScrapeFailure> {
  let wants_emails = opts.has_format("emails");
  let wants_phones = opts.has_format("phoneNumbers");
  if !wants_emails && !wants_phones {
    return Ok(());
  }
  let content_type = doc.metadata.content_type.as_deref();
  let source = if is_markdown_content_type(content_type) {
    let raw_html = doc.raw_html.as_deref();
    let raw_is_html = raw_html.is_some_and(|raw| {
      HTML_DOC_PREFIX_RE
        .as_ref()
        .is_some_and(|re| re.is_match(raw))
    });
    match raw_html {
      Some(raw) if !raw_is_html => raw.to_string(),
      _ => doc
        .markdown
        .clone()
        .or_else(|| doc.raw_html.clone())
        .unwrap_or_default(),
    }
  } else {
    match doc.html.as_deref() {
      Some(html) => html.to_string(),
      None => {
        return Err(ScrapeFailure::Unknown {
          inner: "html is undefined -- this transformer is being called out of order".into(),
        });
      }
    }
  };
  if wants_emails {
    doc.emails = Some(contacts::extract_emails(&source, content_type));
  }
  if wants_phones {
    doc.phone_numbers = Some(contacts::extract_phone_numbers(&source, content_type));
  }
  Ok(())
}

/// Convenience composition used by unit tests.
#[cfg(test)]
pub(crate) fn derive(opts: &ScrapeOptions, doc: &mut Document) -> Result<(), ScrapeFailure> {
  derive_links(opts, doc)?;
  derive_parse(opts, doc)?;
  derive_contacts(opts, doc)
}

#[cfg(test)]
mod tests {
  use super::*;
  use firecrawl_types::Config;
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
      let _ = evaluate(&root, None, &spec, &mut budget);
    }
    assert!(budget.truncated);
  }

  fn parse_with(spec: &Value, html: &str) -> Value {
    let normalized = rules(spec, 1, &mut 0).expect("valid rules");
    let root = parse_html().one(html).document_node;
    let mut budget = Budget::default();
    evaluate(&root, None, &normalized, &mut budget)
  }

  #[test]
  fn matches_reference_parse_rule_extraction() {
    let html = r#"
    <html><body><main>
      <h1>  Featured   Products
	&amp; Deals </h1>
      <a class="cta" href="https://shop.example/deals">Shop&nbsp;Now</a>
      <a href="mailto:sales@shop.example">Email Sales</a>
      <div class="rich"><p>Hello <strong>World</strong></p></div>
      <span class="empty">   </span>
      <input class="flag" disabled />
      <section class="products">
        <article class="card" data-id="p-1">
          <h2 class="name">Widget Alpha</h2>
          <span class="price">$19.99</span>
          <a class="link" href="https://shop.example/p-1">View</a>
          <ul class="tags">
            <li data-code="new">New</li>
            <li data-code="sale">Sale</li>
            <li>Featured</li>
          </ul>
          <div class="meta"><span class="sku">SKU-001</span></div>
        </article>
        <article class="card" data-id="p-2">
          <h2 class="name">Widget Beta</h2>
          <span class="price">$29.99</span>
          <ul class="tags"></ul>
        </article>
      </section>
    </main></body></html>"#;
    let spec = json!({
      "title": "h1",
      "ctaText": "a.cta",
      "ctaHref": "a.cta@href",
      "mailtoText": "a[href*=\"sales@shop.example\"]",
      "mailtoHref": "a[href*=\"sales@shop.example\"]@href",
      "richHtml": {"selector": ".rich", "output": "html"},
      "emptyText": ".empty",
      "boolAttr": "input.flag@disabled",
      "missingText": ".does-not-exist",
      "missingAttr": "h1@data-missing",
      "missingNested": {"selector": ".no-section", "output": {"child": "span"}},
      "missingList": {"selector": ".no-items", "type": "list"},
      "products": {
        "selector": "article.card",
        "type": "list",
        "output": {
          "id": ":scope@data-id",
          "name": ".name",
          "price": ".price",
          "url": "a.link@href",
          "tagNames": {"selector": ".tags li", "type": "list"},
          "tagCodes": {"selector": ".tags li", "type": "list", "output": "@data-code"},
          "meta": {"selector": ".meta", "output": {"sku": ".sku"}}
        }
      }
    });
    assert_eq!(
      parse_with(&spec, html),
      json!({
        "title": "Featured Products & Deals",
        "ctaText": "Shop Now",
        "ctaHref": "https://shop.example/deals",
        "mailtoText": "Email Sales",
        "mailtoHref": "mailto:sales@shop.example",
        "richHtml": "<p>Hello <strong>World</strong></p>",
        "emptyText": "",
        "boolAttr": "disabled",
        "missingText": null,
        "missingAttr": null,
        "missingNested": null,
        "missingList": [],
        "products": [
          {
            "id": "p-1",
            "name": "Widget Alpha",
            "price": "$19.99",
            "url": "https://shop.example/p-1",
            "tagNames": ["New", "Sale", "Featured"],
            "tagCodes": ["new", "sale"],
            "meta": {"sku": "SKU-001"}
          },
          {
            "id": "p-2",
            "name": "Widget Beta",
            "price": "$29.99",
            "url": null,
            "tagNames": [],
            "tagCodes": [],
            "meta": null
          }
        ]
      })
    );
  }

  #[test]
  fn supports_five_nested_levels_and_attr_field_name() {
    let html = r#"
      <div class="l1"><div class="l2"><div class="l3"><div class="l4">
        <span class="l5" data-v="ok">Deep Value</span>
      </div></div></div></div>
      <div class="box"><span class="label">Color</span></div>"#;
    let spec = json!({
      "l1": {"selector": ".l1", "output": {
        "l2": {"selector": ".l2", "output": {
          "l3": {"selector": ".l3", "output": {
            "l4": {"selector": ".l4", "output": {
              "text": ".l5",
              "val": ".l5@data-v"
            }}
          }}
        }}
      }},
      "box": {"selector": ".box", "output": {"attr": ".label"}}
    });
    assert_eq!(
      parse_with(&spec, html),
      json!({
        "l1": {"l2": {"l3": {"l4": {"text": "Deep Value", "val": "ok"}}}},
        "box": {"attr": "Color"}
      })
    );
    // Depth 6 is rejected; 101 total fields are rejected.
    let depth6 = json!({"l1": {"selector": ".l1", "output": {"l2": {"selector": ".l2", "output": {
      "l3": {"selector": ".l3", "output": {"l4": {"selector": ".l4", "output": {
        "l5": {"selector": ".l5", "output": {"l6": "span"}}}}}}}}}}});
    assert!(rules(&depth6, 1, &mut 0).is_err());
    let mut fields = serde_json::Map::new();
    for i in 0..100 {
      fields.insert(format!("f{i}"), json!("span"));
    }
    assert!(rules(&Value::Object(fields.clone()), 1, &mut 0).is_ok());
    fields.insert("f100".to_string(), json!("span"));
    assert!(rules(&Value::Object(fields), 1, &mut 0).is_err());
  }

  #[test]
  fn handles_escaped_at_and_attribute_case_rules() {
    let html = r#"
      <div class="foo@bar" data-sku="SKU-9">Escaped Class</div>
      <a HREF="https://example.com/go" data-SKU="UPPER">Go</a>
      <svg viewBox="0 0 24 24" class="icon"><path d="M0 0" class="stroke"/></svg>"#;
    let spec = json!({
      "escapedText": r"div.foo\@bar",
      "escapedAttr": r"div.foo\@bar@data-sku",
      "upperHref": "a@HREF",
      "mixedAttr": "a@data-SKU",
      "svgViewBox": "svg@viewBox",
      "svgWrongCaseClass": "svg@CLASS",
      "pathWrongCaseClass": "path@CLASS"
    });
    assert_eq!(
      parse_with(&spec, html),
      json!({
        "escapedText": "Escaped Class",
        "escapedAttr": "SKU-9",
        "upperHref": "https://example.com/go",
        "mixedAttr": "UPPER",
        "svgViewBox": "0 0 24 24",
        "svgWrongCaseClass": null,
        "pathWrongCaseClass": null
      })
    );
  }

  async fn serve_once(
    body: String,
  ) -> Result<(String, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
      if let Ok((mut stream, _)) = listener.accept().await {
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf).await;
        let response = format!(
          "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
          body.len(),
          body
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
      }
    });
    Ok((format!("http://{addr}/page.html"), handle))
  }

  #[tokio::test]
  async fn parse_rules_through_parse_upload_and_url_scrape()
  -> Result<(), Box<dyn std::error::Error>> {
    use crate::internal::{InternalOptions, UploadedFile, UploadedFileKind};
    let html = r#"<html><body><main>
      <section class="products">
        <article class="card" data-id="p-1">
          <h2 class="name">Widget Alpha</h2>
          <a class="link" href="https://shop.example/p-1">View</a>
          <ul class="tags"><li data-code="new">New</li><li>Featured</li></ul>
          <div class="meta"><span class="sku">SKU-001</span></div>
        </article>
        <article class="card" data-id="p-2">
          <h2 class="name">Widget Beta</h2>
          <ul class="tags"></ul>
        </article>
      </section>
      <p>Contact sales@example.com</p>
    </main></body></html>"#;
    let rules = json!({
      "products": {
        "selector": "article.card",
        "type": "list",
        "output": {
          "id": ":scope@data-id",
          "name": ".name",
          "url": "a.link@href",
          "tagCodes": {"selector": ".tags li", "type": "list", "output": "@data-code"},
          "meta": {"selector": ".meta", "output": {"sku": ".sku"}},
          "missingList": {"selector": ".none", "type": "list"}
        }
      }
    });
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": [{"type": "parse", "rules": rules}]
    }))?;
    let expected = json!({
      "products": [
        {
          "id": "p-1",
          "name": "Widget Alpha",
          "url": "https://shop.example/p-1",
          "tagCodes": ["new"],
          "meta": {"sku": "SKU-001"},
          "missingList": []
        },
        {
          "id": "p-2",
          "name": "Widget Beta",
          "url": null,
          "tagCodes": [],
          "meta": null,
          "missingList": []
        }
      ]
    });

    let config = Config::from_env();
    let internal = InternalOptions {
      team_id: "bypass".to_string(),
      is_parse: true,
      unnormalized_source_url: Some("page.html".to_string()),
      uploaded_file: Some(UploadedFile {
        filename: "page.html".to_string(),
        content_type: Some("text/html; charset=utf-8".to_string()),
        kind: UploadedFileKind::Html,
        data: html.as_bytes().to_vec(),
      }),
      ..InternalOptions::default()
    };
    let uploaded = crate::scrape(
      "parse-upload".to_string(),
      "https://parse.firecrawl.dev/uploads/page.html".to_string(),
      options.clone(),
      internal,
      &config,
    )
    .await?;
    assert_eq!(uploaded.parsed, Some(expected.clone()));
    // Unrequested contact fields are omitted.
    assert!(uploaded.emails.is_none());
    assert!(uploaded.phone_numbers.is_none());

    let (url, server) = serve_once(html.to_string()).await?;
    let mut local_config = Config::from_env();
    local_config.allow_local_webhooks = true;
    let scraped = crate::scrape(
      "parse-url".to_string(),
      url,
      options,
      InternalOptions {
        team_id: "bypass".to_string(),
        ..InternalOptions::default()
      },
      &local_config,
    )
    .await?;
    server.abort();
    assert_eq!(scraped.parsed, Some(expected));
    Ok(())
  }

  #[tokio::test]
  async fn contacts_through_upload_and_markdown_transformer()
  -> Result<(), Box<dyn std::error::Error>> {
    use crate::internal::{InternalOptions, UploadedFile, UploadedFileKind};
    let html = r#"<html><body><main>
      <a href="mailto:Sales@Example.com?subject=Hi">Email</a>
      <a href="tel:+1-415-555-0199">Call</a>
      <a href="tel:02079460959;phone-context=+44">UK</a>
      <p>Obfuscated: <span>hello</span>@<span>acme.ai</span></p>
      <p>London: +44 (0) 20 7946 0958</p>
      <script>hidden@example.com +1 212 555 0100</script>
    </main></body></html>"#;
    let options: ScrapeOptions = serde_json::from_value(json!({
      "onlyMainContent": false,
      "formats": ["emails", "phoneNumbers"]
    }))?;
    let config = Config::from_env();
    let internal = InternalOptions {
      team_id: "bypass".to_string(),
      is_parse: true,
      unnormalized_source_url: Some("page.html".to_string()),
      uploaded_file: Some(UploadedFile {
        filename: "page.html".to_string(),
        content_type: Some("text/html; charset=utf-8".to_string()),
        kind: UploadedFileKind::Html,
        data: html.as_bytes().to_vec(),
      }),
      ..InternalOptions::default()
    };
    let uploaded = crate::scrape(
      "contacts-upload".to_string(),
      "https://parse.firecrawl.dev/uploads/page.html".to_string(),
      options,
      internal,
      &config,
    )
    .await?;
    assert_eq!(
      uploaded.emails,
      Some(vec![
        "sales@example.com".to_string(),
        "hello@acme.ai".to_string()
      ])
    );
    assert_eq!(
      uploaded.phone_numbers,
      Some(vec![
        "+14155550199".to_string(),
        "+442079460959".to_string(),
        "+442079460958".to_string()
      ])
    );

    // Markdown/plaintext bodies prefer rawHtml when it is not an HTML document.
    let markdown = [
      "Email <sales@example.com> or [support](mailto:Support%20Team%20%3Csupport@example.io%3E).",
      "Call <tel:+44%2020%207946%200958> or (415) 555-0199.",
      "Inline `fake@example.com` and `+1 212 555 0100` are ignored.",
      "```",
      "hidden@example.com +49 30 901820",
      "```",
    ]
    .join("\n");
    let md_options: ScrapeOptions = serde_json::from_value(json!({
      "formats": ["markdown", "emails", "phoneNumbers"]
    }))?;
    let meta = crate::meta::ScrapeMeta::new(
      "md".to_string(),
      "https://example.com/page".to_string(),
      md_options,
      InternalOptions::default(),
    );
    let mut metadata = firecrawl_types::DocumentMetadata::from_engine(
      "https://example.com/page",
      "https://example.com/page",
      200,
    );
    metadata.content_type = Some("text/markdown; charset=utf-8".to_string());
    let document = Document {
      raw_html: Some(markdown),
      metadata,
      ..Document::default()
    };
    let result = crate::transformers::execute_transformers(&meta, &config, document).await?;
    assert_eq!(
      result.emails,
      Some(vec![
        "support@example.io".to_string(),
        "sales@example.com".to_string()
      ])
    );
    assert_eq!(
      result.phone_numbers,
      Some(vec![
        "+442079460958".to_string(),
        "+14155550199".to_string()
      ])
    );
    Ok(())
  }

  #[test]
  fn bounds_combinatorial_nested_lists() {
    let nested = format!("{}leaf{}", "<div>".repeat(50), "</div>".repeat(50));
    let spec = json!({
      "a": {"selector": "div", "type": "list", "output": {
        "b": {"selector": "div", "type": "list", "output": {
          "c": {"selector": "div", "type": "list", "output": {
            "d": {"selector": "div", "type": "list", "output": {
              "e": {"selector": "div", "type": "list"}
            }}
          }}
        }}
      }}
    });
    let normalized = rules(&spec, 1, &mut 0).expect("valid rules");
    let root = parse_html().one(nested).document_node;
    let mut budget = Budget::default();
    let _ = evaluate(&root, None, &normalized, &mut budget);
    assert!(budget.truncated);
  }
}
