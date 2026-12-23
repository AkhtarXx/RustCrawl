//! Image candidate extraction, ported from
//! `apps/api/src/scraper/scrapeURL/lib/extractImages.ts` (`extractImageCandidates`
//! plus the Cheerio fallback of `extractImages`).
use kuchikiki::{ElementData, NodeDataRef, NodeRef, parse_html, traits::TendrilSink};
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageSource {
  Img,
  Picture,
  Meta,
  LinkIcon,
  Background,
  VideoPoster,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ContextHints {
  pub class_name: Option<String>,
  pub id: Option<String>,
  pub role: Option<String>,
  pub aria_label: Option<String>,
  pub in_header_or_nav: bool,
  pub in_footer: bool,
  pub in_link_to_home: bool,
  pub is_svg: bool,
  pub is_inline_data_uri: bool,
}

impl ContextHints {
  fn merge(&mut self, candidate: &ContextHints) {
    if self.class_name.is_none() {
      self.class_name.clone_from(&candidate.class_name);
    }
    if self.id.is_none() {
      self.id.clone_from(&candidate.id);
    }
    if self.role.is_none() {
      self.role.clone_from(&candidate.role);
    }
    if self.aria_label.is_none() {
      self.aria_label.clone_from(&candidate.aria_label);
    }
    self.in_header_or_nav |= candidate.in_header_or_nav;
    self.in_footer |= candidate.in_footer;
    self.in_link_to_home |= candidate.in_link_to_home;
    self.is_svg |= candidate.is_svg;
    self.is_inline_data_uri |= candidate.is_inline_data_uri;
  }
}

#[derive(Debug, Clone)]
pub(crate) struct ImageCandidate {
  pub url: String,
  pub alt: Option<String>,
  pub html_width: Option<u32>,
  pub html_height: Option<u32>,
  pub source: ImageSource,
  pub context: ContextHints,
}

static POSITIVE_INT_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)^([0-9]+)(?:\.[0-9]+)?(?:px)?$").ok());
static STYLE_WIDTH_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)(?:^|;)\s*width\s*:\s*([0-9]+(?:\.[0-9]+)?)px\b").ok());
static STYLE_HEIGHT_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)(?:^|;)\s*height\s*:\s*([0-9]+(?:\.[0-9]+)?)px\b").ok());
static LINK_SIZE_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)^([0-9]+)x([0-9]+)$").ok());
static BACKGROUND_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r#"(?i)background-image:\s*url\(['"]?([^'")]+)['"]?\)"#).ok());

fn parse_positive_int(value: Option<&str>) -> Option<u32> {
  let raw = value?.trim();
  let re = POSITIVE_INT_RE.as_ref()?;
  let captures = re.captures(raw)?;
  let digits = captures.get(1)?.as_str();
  let num: u32 = digits.parse().ok()?;
  (num > 0 && num <= 65_536).then_some(num)
}

fn parse_style_dimensions(style: Option<&str>) -> (Option<u32>, Option<u32>) {
  let Some(style) = style else {
    return (None, None);
  };
  let width = STYLE_WIDTH_RE
    .as_ref()
    .and_then(|re| re.captures(style))
    .and_then(|caps| {
      caps
        .get(1)
        .and_then(|m| parse_positive_int(Some(m.as_str())))
    });
  let height = STYLE_HEIGHT_RE
    .as_ref()
    .and_then(|re| re.captures(style))
    .and_then(|caps| {
      caps
        .get(1)
        .and_then(|m| parse_positive_int(Some(m.as_str())))
    });
  (width, height)
}

fn parse_link_sizes(sizes: Option<&str>) -> (Option<u32>, Option<u32>) {
  let Some(sizes) = sizes else {
    return (None, None);
  };
  let mut best_area = 0_u64;
  let mut best = (None, None);
  let Some(re) = LINK_SIZE_RE.as_ref() else {
    return best;
  };
  for token in sizes.split_whitespace() {
    let Some(caps) = re.captures(token) else {
      continue;
    };
    let width = caps
      .get(1)
      .and_then(|m| parse_positive_int(Some(m.as_str())));
    let height = caps
      .get(2)
      .and_then(|m| parse_positive_int(Some(m.as_str())));
    if let (Some(width), Some(height)) = (width, height) {
      let area = u64::from(width).saturating_mul(u64::from(height));
      if area > best_area {
        best_area = area;
        best = (Some(width), Some(height));
      }
    }
  }
  best
}

fn parse_srcset_urls(srcset: &str) -> Vec<String> {
  let mut urls = Vec::new();
  let trimmed = srcset.trim();
  if trimmed.is_empty() {
    return urls;
  }
  let chars: Vec<char> = trimmed.chars().collect();
  let len = chars.len();
  let mut i = 0_usize;
  while i < len {
    while i < len && chars.get(i).is_some_and(|c| *c == ',' || c.is_whitespace()) {
      i = i.saturating_add(1);
    }
    if i >= len {
      break;
    }
    let start = i;
    let is_data = chars
      .get(i..i.saturating_add(5))
      .map(|slice| {
        slice
          .iter()
          .collect::<String>()
          .eq_ignore_ascii_case("data:")
      })
      .unwrap_or(false);
    if is_data {
      while i < len && chars.get(i).is_some_and(|c| !c.is_whitespace()) {
        i = i.saturating_add(1);
      }
      let raw: String = chars
        .get(start..i)
        .map(|s| s.iter().collect())
        .unwrap_or_default();
      let candidate = raw.trim_end_matches(',');
      if !candidate.is_empty() {
        urls.push(candidate.to_string());
      }
    } else {
      while i < len && chars.get(i).is_some_and(|c| !c.is_whitespace()) {
        let at_comma_end = chars.get(i) == Some(&',')
          && (i.saturating_add(1) >= len
            || chars
              .get(i.saturating_add(1))
              .is_some_and(|c| c.is_whitespace()));
        if at_comma_end {
          break;
        }
        i = i.saturating_add(1);
      }
      let candidate: String = chars
        .get(start..i)
        .map(|s| s.iter().collect())
        .unwrap_or_default();
      if !candidate.is_empty() {
        urls.push(candidate);
      }
    }
    while i < len && chars.get(i) != Some(&',') {
      i = i.saturating_add(1);
    }
    if i < len && chars.get(i) == Some(&',') {
      i = i.saturating_add(1);
    }
  }
  urls
}

fn normalize_alt(raw: Option<&str>) -> Option<String> {
  let raw = raw?;
  let trimmed = raw.trim();
  (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn attr_trimmed(element: &NodeDataRef<ElementData>, name: &str) -> Option<String> {
  let attrs = element.attributes.borrow();
  let value = attrs.get(name)?.trim();
  (!value.is_empty()).then(|| value.to_string())
}

fn tag_name(element: &NodeDataRef<ElementData>) -> String {
  element.name.local.as_ref().to_ascii_lowercase()
}

fn resolve_image_url(src: &str, base_url: &str, base_href: &str) -> String {
  let mut resolution_base = base_url.to_string();
  if !base_href.is_empty() {
    if let Ok(parsed) = Url::parse(base_href) {
      resolution_base = parsed.to_string();
    } else if let Ok(base) = Url::parse(base_url)
      && let Ok(joined) = base.join(base_href)
    {
      resolution_base = joined.to_string();
    }
  }
  if src.starts_with("data:") || src.starts_with("blob:") {
    return src.to_string();
  }
  if src.starts_with("http://") || src.starts_with("https://") {
    return src.to_string();
  }
  if src.starts_with("//") {
    return match Url::parse(base_url) {
      Ok(base) => format!("{}:{src}", base.scheme()),
      Err(_) => String::new(),
    };
  }
  Url::parse(&resolution_base)
    .ok()
    .and_then(|base| base.join(src).ok())
    .map(|url| url.to_string())
    .unwrap_or_default()
}

fn is_valid_image_url(url: &str) -> bool {
  if url.is_empty() || url.to_ascii_lowercase().starts_with("javascript:") {
    return false;
  }
  Url::parse(url).is_ok()
}

fn is_svg_url(url: &str) -> bool {
  if url.to_ascii_lowercase().starts_with("data:image/svg+xml") {
    return true;
  }
  Url::parse(url)
    .ok()
    .map(|parsed| {
      let path = parsed.path().to_ascii_lowercase();
      path.ends_with(".svg") || path.ends_with(".svgz")
    })
    .unwrap_or(false)
}

fn build_url_context_hints(url: &str) -> ContextHints {
  ContextHints {
    is_svg: is_svg_url(url),
    is_inline_data_uri: url.starts_with("data:"),
    ..ContextHints::default()
  }
}

fn ancestor_chain(element: &NodeDataRef<ElementData>) -> Vec<NodeRef> {
  let mut chain = vec![element.as_node().clone()];
  let mut current = element.as_node().parent();
  while let Some(node) = current {
    if node.as_element().is_some() {
      chain.push(node.clone());
    }
    current = node.parent();
  }
  chain
}

fn is_link_to_home(element: &NodeDataRef<ElementData>, base_url: &str) -> bool {
  let Some(anchor) = ancestor_chain(element).into_iter().find_map(|node| {
    let el = node.as_element()?;
    (tag_name_from_data(el) == "a").then(|| node.clone())
  }) else {
    return false;
  };
  let href = anchor.as_element().and_then(|el| {
    el.attributes
      .borrow()
      .get("href")
      .map(str::trim)
      .map(str::to_string)
  });
  let Some(href) = href.filter(|h| !h.is_empty()) else {
    return false;
  };
  if href == "/" {
    return true;
  }
  let Ok(base) = Url::parse(base_url) else {
    return false;
  };
  let Ok(resolved) = base.join(&href) else {
    return false;
  };
  resolved.origin() == base.origin() && (resolved.path() == "/" || resolved.path().is_empty())
}

fn tag_name_from_data(element: &ElementData) -> String {
  element.name.local.as_ref().to_ascii_lowercase()
}

fn build_context_hints(
  element: &NodeDataRef<ElementData>,
  url: &str,
  base_url: &str,
) -> ContextHints {
  let mut hints = build_url_context_hints(url);
  hints.class_name = attr_trimmed(element, "class");
  hints.id = attr_trimmed(element, "id");
  hints.role = attr_trimmed(element, "role");
  hints.aria_label = attr_trimmed(element, "aria-label");
  for node in ancestor_chain(element) {
    let Some(el) = node.as_element() else {
      continue;
    };
    let tag = tag_name_from_data(el);
    let role = el
      .attributes
      .borrow()
      .get("role")
      .map(str::trim)
      .unwrap_or_default()
      .to_string();
    if matches!(tag.as_str(), "header" | "nav") || matches!(role.as_str(), "banner" | "navigation")
    {
      hints.in_header_or_nav = true;
    }
    if tag == "footer" || role == "contentinfo" {
      hints.in_footer = true;
    }
  }
  hints.in_link_to_home = is_link_to_home(element, base_url);
  hints
}

fn first_descendant_named(node: &NodeRef, tag: &str) -> Option<NodeDataRef<ElementData>> {
  for child in node.children() {
    if let Some(element) = child.clone().into_element_ref()
      && tag_name(&element) == tag
    {
      return Some(element);
    }
    if let Some(found) = first_descendant_named(&child, tag) {
      return Some(found);
    }
  }
  None
}

struct Collector {
  items: Vec<ImageCandidate>,
  index: HashMap<String, usize>,
}

impl Collector {
  fn new() -> Self {
    Self {
      items: Vec::new(),
      index: HashMap::new(),
    }
  }

  fn upsert(&mut self, candidate: ImageCandidate) {
    if !is_valid_image_url(&candidate.url) {
      return;
    }
    if let Some(&existing_index) = self.index.get(&candidate.url) {
      if let Some(existing) = self.items.get_mut(existing_index) {
        if existing.alt.is_none() && candidate.alt.is_some() {
          existing.alt.clone_from(&candidate.alt);
        }
        if candidate.source == ImageSource::LinkIcon && existing.source != ImageSource::LinkIcon {
          existing.source = ImageSource::LinkIcon;
        }
        if existing.html_width.is_none() && candidate.html_width.is_some() {
          existing.html_width = candidate.html_width;
        }
        if existing.html_height.is_none() && candidate.html_height.is_some() {
          existing.html_height = candidate.html_height;
        }
        existing.context.merge(&candidate.context);
      }
      return;
    }
    let idx = self.items.len();
    self.index.insert(candidate.url.clone(), idx);
    self.items.push(candidate);
  }
}

fn meta_contents(root: &NodeRef, selector: &str) -> Vec<Option<String>> {
  let mut out = Vec::new();
  if let Ok(nodes) = root.select(selector) {
    for node in nodes {
      let attrs = node.attributes.borrow();
      out.push(normalize_alt(attrs.get("content")));
    }
  }
  out
}

fn meta_ints(root: &NodeRef, selector: &str) -> Vec<Option<u32>> {
  let mut out = Vec::new();
  if let Ok(nodes) = root.select(selector) {
    for node in nodes {
      let attrs = node.attributes.borrow();
      out.push(parse_positive_int(attrs.get("content")));
    }
  }
  out
}

fn pick<T: Clone>(values: &[Option<T>], index: usize) -> Option<T> {
  values
    .get(index)
    .and_then(|value| value.clone())
    .or_else(|| values.first().and_then(|value| value.clone()))
}

pub(crate) fn extract_image_candidates(html: &str, base_url: &str) -> Vec<ImageCandidate> {
  let root = parse_html().one(html).document_node;
  let base_href = root
    .select("base[href]")
    .ok()
    .and_then(|mut nodes| nodes.next())
    .and_then(|node| node.attributes.borrow().get("href").map(str::to_string))
    .unwrap_or_default();
  let mut collector = Collector::new();

  // <img>
  if let Ok(images) = root.select("img") {
    let images: Vec<_> = images.collect();
    for element in images {
      let alt = normalize_alt(
        element
          .attributes
          .borrow()
          .get("alt")
          .map(str::to_string)
          .as_deref(),
      );
      let style_dims = {
        let attrs = element.attributes.borrow();
        let style = attrs.get("style").map(str::to_string);
        parse_style_dimensions(style.as_deref())
      };
      let html_width = parse_positive_int(
        element
          .attributes
          .borrow()
          .get("width")
          .map(str::to_string)
          .as_deref(),
      )
      .or(style_dims.0);
      let html_height = parse_positive_int(
        element
          .attributes
          .borrow()
          .get("height")
          .map(str::to_string)
          .as_deref(),
      )
      .or(style_dims.1);
      let mut add = |raw: Option<String>, include_dims: bool| {
        let Some(trimmed) = raw.map(|value| value.trim().to_string()) else {
          return;
        };
        if trimmed.is_empty() {
          return;
        }
        let resolved = resolve_image_url(&trimmed, base_url, &base_href);
        if resolved.is_empty() {
          return;
        }
        collector.upsert(ImageCandidate {
          url: resolved.clone(),
          alt: alt.clone(),
          html_width: include_dims.then_some(html_width).flatten(),
          html_height: include_dims.then_some(html_height).flatten(),
          source: ImageSource::Img,
          context: build_context_hints(&element, &resolved, base_url),
        });
      };
      add(
        element.attributes.borrow().get("src").map(str::to_string),
        true,
      );
      add(
        element
          .attributes
          .borrow()
          .get("data-src")
          .map(str::to_string),
        true,
      );
      add(
        element
          .attributes
          .borrow()
          .get("data-lazy-src")
          .map(str::to_string),
        true,
      );
      let srcset = element
        .attributes
        .borrow()
        .get("srcset")
        .map(str::to_string);
      if let Some(srcset) = srcset {
        for raw_url in parse_srcset_urls(&srcset) {
          add(Some(raw_url), false);
        }
      }
    }
  }

  // <picture><source>
  if let Ok(sources) = root.select("picture source") {
    let sources: Vec<_> = sources.collect();
    for element in sources {
      let srcset = element
        .attributes
        .borrow()
        .get("srcset")
        .map(str::to_string);
      let Some(srcset) = srcset else {
        continue;
      };
      let picture_img = element
        .as_node()
        .parent()
        .filter(|parent| {
          parent
            .as_element()
            .is_some_and(|el| tag_name_from_data(el) == "picture")
        })
        .and_then(|parent| first_descendant_named(&parent, "img"));
      let alt = picture_img.as_ref().and_then(|img| {
        normalize_alt(
          img
            .attributes
            .borrow()
            .get("alt")
            .map(str::to_string)
            .as_deref(),
        )
      });
      let context_element = picture_img.as_ref().unwrap_or(&element);
      for raw_url in parse_srcset_urls(&srcset) {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
          continue;
        }
        let resolved = resolve_image_url(trimmed, base_url, &base_href);
        if resolved.is_empty() {
          continue;
        }
        collector.upsert(ImageCandidate {
          url: resolved.clone(),
          alt: alt.clone(),
          html_width: None,
          html_height: None,
          source: ImageSource::Picture,
          context: build_context_hints(context_element, &resolved, base_url),
        });
      }
    }
  }

  // Meta tags
  let og_alts = meta_contents(&root, r#"meta[property="og:image:alt"]"#);
  let og_widths = meta_ints(&root, r#"meta[property="og:image:width"]"#);
  let og_heights = meta_ints(&root, r#"meta[property="og:image:height"]"#);
  let twitter_alts = meta_contents(&root, r#"meta[name="twitter:image:alt"]"#);
  let meta_selectors = [
    r#"meta[property="og:image"]"#,
    r#"meta[property="og:image:url"]"#,
    r#"meta[property="og:image:secure_url"]"#,
    r#"meta[name="twitter:image"]"#,
    r#"meta[name="twitter:image:src"]"#,
    r#"meta[itemprop="image"]"#,
  ];
  for (selector_index, selector) in meta_selectors.iter().enumerate() {
    let Ok(nodes) = root.select(selector) else {
      continue;
    };
    let nodes: Vec<_> = nodes.collect();
    for (idx, element) in nodes.iter().enumerate() {
      let content = element
        .attributes
        .borrow()
        .get("content")
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
      if content.is_empty() {
        continue;
      }
      let resolved = resolve_image_url(&content, base_url, &base_href);
      if resolved.is_empty() {
        continue;
      }
      let (alt, width, height) = match selector_index {
        0..=2 => (
          pick(&og_alts, idx),
          pick(&og_widths, idx),
          pick(&og_heights, idx),
        ),
        3 | 4 => (
          pick(&twitter_alts, idx).or_else(|| pick(&og_alts, 0)),
          None,
          None,
        ),
        _ => (None, None, None),
      };
      collector.upsert(ImageCandidate {
        url: resolved.clone(),
        alt,
        html_width: width,
        html_height: height,
        source: ImageSource::Meta,
        context: build_url_context_hints(&resolved),
      });
    }
  }

  // Link tags
  if let Ok(links) =
    root.select(r#"link[rel*="icon"], link[rel*="apple-touch-icon"], link[rel*="image_src"]"#)
  {
    let links: Vec<_> = links.collect();
    for element in links {
      let href = element
        .attributes
        .borrow()
        .get("href")
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
      if href.is_empty() {
        continue;
      }
      let resolved = resolve_image_url(&href, base_url, &base_href);
      if resolved.is_empty() {
        continue;
      }
      let (width, height) = {
        let attrs = element.attributes.borrow();
        let sizes = attrs.get("sizes").map(str::to_string);
        parse_link_sizes(sizes.as_deref())
      };
      collector.upsert(ImageCandidate {
        url: resolved.clone(),
        alt: None,
        html_width: width,
        html_height: height,
        source: ImageSource::LinkIcon,
        context: build_url_context_hints(&resolved),
      });
    }
  }

  // Inline background-image styles
  if let Ok(styled) = root.select("[style*='background-image']") {
    let styled: Vec<_> = styled.collect();
    for element in styled {
      let style = element
        .attributes
        .borrow()
        .get("style")
        .map(str::to_string)
        .unwrap_or_default();
      let Some(re) = BACKGROUND_RE.as_ref() else {
        continue;
      };
      let matches: Vec<String> = re
        .captures_iter(&style)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().trim().to_string()))
        .filter(|raw| !raw.is_empty())
        .collect();
      for raw_url in matches {
        let resolved = resolve_image_url(&raw_url, base_url, &base_href);
        if resolved.is_empty() {
          continue;
        }
        let alt = normalize_alt(
          element
            .attributes
            .borrow()
            .get("aria-label")
            .map(str::to_string)
            .as_deref(),
        );
        collector.upsert(ImageCandidate {
          url: resolved.clone(),
          alt,
          html_width: None,
          html_height: None,
          source: ImageSource::Background,
          context: build_context_hints(&element, &resolved, base_url),
        });
      }
    }
  }

  // Video posters
  if let Ok(videos) = root.select("video[poster]") {
    let videos: Vec<_> = videos.collect();
    for element in videos {
      let poster = element
        .attributes
        .borrow()
        .get("poster")
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
      if poster.is_empty() {
        continue;
      }
      let resolved = resolve_image_url(&poster, base_url, &base_href);
      if resolved.is_empty() {
        continue;
      }
      let (style_w, style_h) = {
        let attrs = element.attributes.borrow();
        let style = attrs.get("style").map(str::to_string);
        parse_style_dimensions(style.as_deref())
      };
      let width = parse_positive_int(
        element
          .attributes
          .borrow()
          .get("width")
          .map(str::to_string)
          .as_deref(),
      )
      .or(style_w);
      let height = parse_positive_int(
        element
          .attributes
          .borrow()
          .get("height")
          .map(str::to_string)
          .as_deref(),
      )
      .or(style_h);
      let alt = normalize_alt(
        element
          .attributes
          .borrow()
          .get("aria-label")
          .map(str::to_string)
          .as_deref(),
      );
      collector.upsert(ImageCandidate {
        url: resolved.clone(),
        alt,
        html_width: width,
        html_height: height,
        source: ImageSource::VideoPoster,
        context: build_context_hints(&element, &resolved, base_url),
      });
    }
  }

  collector.items
}

pub(crate) fn extract_image_urls(html: &str, base_url: &str) -> Vec<String> {
  extract_image_candidates(html, base_url)
    .into_iter()
    .map(|candidate| candidate.url)
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  const BASE: &str = "https://example.com/page.html";

  #[test]
  fn extracts_sources_in_document_order_with_base_href_and_dedupe() {
    let html = r#"
      <html><head>
        <base href="https://different.com/base/">
        <meta property="og:image" content="/og.jpg">
        <link rel="icon" href="/favicon.ico">
      </head><body>
        <img src="image1.jpg" alt="One">
        <img data-src="lazy.webp">
        <img data-lazy-src="lazy2.webp">
        <img srcset="small.jpg 480w, https://cdn.example.com/w_800,q_auto/a.jpg 800w">
        <img src="duplicate.jpg"><img src="/base/duplicate.jpg">
        <picture><source srcset="pic.avif"><img src="pic.jpg" alt="Picture"></picture>
        <div style="background-image: url('bg.jpg');"></div>
        <video poster="poster.jpg"></video>
      </body></html>
    "#;
    let urls = extract_image_urls(html, BASE);
    assert_eq!(
      urls,
      vec![
        "https://different.com/base/image1.jpg",
        "https://different.com/base/lazy.webp",
        "https://different.com/base/lazy2.webp",
        "https://different.com/base/small.jpg",
        "https://cdn.example.com/w_800,q_auto/a.jpg",
        "https://different.com/base/duplicate.jpg",
        "https://different.com/base/pic.jpg",
        "https://different.com/base/pic.avif",
        "https://different.com/og.jpg",
        "https://different.com/favicon.ico",
        "https://different.com/base/bg.jpg",
        "https://different.com/base/poster.jpg",
      ]
    );
  }

  #[test]
  fn skips_javascript_and_empty_and_handles_protocol_relative_and_data() {
    let html = r#"
      <img src="valid.jpg">
      <img src="javascript:alert('xss')">
      <img src="">
      <img alt="No src">
      <img src="//cdn.example.com/image.jpg">
      <img src="data:image/png;base64,iVBORw0KGgoAAAANS...">
    "#;
    let urls = extract_image_urls(html, BASE);
    assert_eq!(
      urls,
      vec![
        "https://example.com/valid.jpg",
        "https://cdn.example.com/image.jpg",
        "data:image/png;base64,iVBORw0KGgoAAAANS...",
      ]
    );
  }

  #[test]
  fn merges_duplicate_candidates_and_builds_context_hints() {
    let html = r#"
      <header><a href="/"><img src="/assets/brand-logo.png" alt="Acme Logo"></a></header>
      <main>
        <img src="/photos/hero-small.png" alt="Mountain sunset" width="40" height="30">
        <img src="/photos/hero-small.png">
        <img src="/photos/hero-large.png">
      </main>
      <link rel="icon" href="/favicon.ico" sizes="16x16 32x32">
    "#;
    let candidates = extract_image_candidates(html, "https://example.com/page");
    let logo = candidates.first().expect("logo");
    assert_eq!(logo.url, "https://example.com/assets/brand-logo.png");
    assert!(logo.context.in_header_or_nav);
    assert!(logo.context.in_link_to_home);
    let small = candidates
      .iter()
      .find(|c| c.url.ends_with("hero-small.png"))
      .expect("small");
    assert_eq!(small.alt.as_deref(), Some("Mountain sunset"));
    assert_eq!(small.html_width, Some(40));
    assert_eq!(small.html_height, Some(30));
    let icon = candidates
      .iter()
      .find(|c| c.url.ends_with("favicon.ico"))
      .expect("icon");
    assert_eq!(icon.source, ImageSource::LinkIcon);
    assert_eq!(icon.html_width, Some(32));
    assert_eq!(icon.html_height, Some(32));
  }
}
