//! Document and response-envelope types, ported from
//! `apps/api/src/controllers/v2/types.ts` and `lib/entities.ts`.
//!
//! Wire format rules that matter: every absent field is omitted (the TS types
//! declare them optional), field names are camelCase, and the response
//! envelopes are discriminated by a literal `success` boolean.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Serializes as the JSON literal `true`.
#[derive(Debug)]
pub struct True;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkResponse {
  pub url: String,
  pub status: i32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub content_type: Option<String>,
  pub body: String,
  pub encoding: String,
}

impl Serialize for True {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(true)
  }
}

/// Serializes as the JSON literal `false`.
#[derive(Debug)]
pub struct False;

impl Serialize for False {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(false)
  }
}

/// `DocumentMetadata`, field-for-field from the original interface.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DocumentMetadata {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub description: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub language: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub keywords: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub robots: Option<serde_json::Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub canonical_url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub author: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub alternates: Option<Vec<DocumentAlternateLink>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub headings: Option<Vec<DocumentHeading>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub json_ld: Option<Vec<serde_json::Value>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub markdown_source: Option<crate::options::MarkdownSource>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_description: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_image: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_audio: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_determiner: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_locale: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_locale_alternate: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_site_name: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub og_video: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub favicon: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_terms_created: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_date_created: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_date: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_terms_type: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_type: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_terms_audience: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_terms_subject: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_subject: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_description: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub dc_terms_keywords: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub modified_time: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub published_time: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub article_tag: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub article_section: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub url: Option<String>,
  #[serde(rename = "sourceURL", skip_serializing_if = "Option::is_none")]
  pub source_url: Option<String>,
  pub status_code: i32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub scrape_id: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub num_pages: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub total_pages: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub content_type: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub etag: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub timezone: Option<String>,
  pub proxy_used: ProxyUsed,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub cache_state: Option<CacheState>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub cached_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub credits_used: Option<f64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub postprocessors_used: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub index_id: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub concurrency_limited: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub concurrency_queue_duration_ms: Option<u64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub partial: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub timed_out_formats: Option<Vec<String>>,
  /// Every other `<meta>` tag of the page (`viewport`, `twitter:card`, …),
  /// which the original spreads into the metadata as is.
  #[serde(flatten)]
  pub custom: BTreeMap<String, serde_json::Value>,
}

/// `DocumentAlternateLink` from `controllers/v2/types.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentAlternateLink {
  pub href: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub hreflang: Option<String>,
  #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
  pub link_type: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub title: Option<String>,
}

/// `DocumentHeading` from `controllers/v2/types.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocumentHeading {
  pub level: u8,
  pub text: String,
}

impl DocumentMetadata {
  /// `{ ...extracted, ...document.metadata }`: adds what the page says about
  /// itself under the facts the engine already reported.
  pub fn merge_extracted(
    &mut self,
    extracted: impl IntoIterator<Item = (String, serde_json::Value)>,
  ) {
    let Ok(serde_json::Value::Object(existing)) = serde_json::to_value(&*self) else {
      return;
    };
    let mut merged: serde_json::Map<String, serde_json::Value> = extracted
      .into_iter()
      .filter_map(|(key, value)| Some((key.clone(), Self::fit_field(&key, value)?)))
      .collect();
    merged.extend(existing);
    match serde_json::from_value(serde_json::Value::Object(merged)) {
      Ok(metadata) => *self = metadata,
      Err(error) => tracing::warn!(%error, "Failed to merge the page's metadata"),
    }
  }

  /// Pages repeat tags, which turns a text field into a list; the list is
  /// joined so one odd tag cannot cost the page all of its metadata.
  fn fit_field(key: &str, value: serde_json::Value) -> Option<serde_json::Value> {
    let fits = |value: &serde_json::Value| {
      serde_json::from_value::<Self>(serde_json::json!({ key: value })).is_ok()
    };
    if fits(&value) {
      return Some(value);
    }
    let other = match value {
      serde_json::Value::Array(items) => {
        let items: Vec<&str> = items.iter().filter_map(serde_json::Value::as_str).collect();
        serde_json::Value::String(items.join(", "))
      }
      single => serde_json::Value::Array(vec![single]),
    };
    fits(&other).then_some(other)
  }

  /// Fields set by the engine layer before transformers run, from
  /// `scrapeURL`'s metadata assembly.
  pub fn from_engine(source_url: &str, url: &str, status_code: i32) -> Self {
    Self {
      source_url: Some(source_url.to_string()),
      url: Some(url.to_string()),
      status_code,
      proxy_used: ProxyUsed::Basic,
      ..Self::default()
    }
  }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyUsed {
  #[default]
  Basic,
  Stealth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheState {
  Hit,
  Miss,
}

/// `ScrapeActionContent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScrapeActionContent {
  pub url: String,
  pub html: String,
}

/// `Document.actions`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ActionsResult {
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub outcomes: Vec<serde_json::Value>,
  pub screenshots: Vec<String>,
  pub scrapes: Vec<ScrapeActionContent>,
  pub javascript_returns: Vec<JavaScriptReturn>,
  pub pdfs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaScriptReturn {
  #[serde(rename = "type")]
  pub kind: String,
  pub value: serde_json::Value,
}

/// `Document.attributes` entries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractedAttribute {
  pub selector: String,
  pub attribute: String,
  pub values: Vec<String>,
}

/// `Document`, field-for-field from the original interface.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Document {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub description: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub markdown: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub html: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub raw_html: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub raw_base64: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub links: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub links_with_text: Option<Vec<serde_json::Value>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub emails: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub phone_numbers: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub parsed: Option<serde_json::Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub images: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub image_details: Option<Vec<serde_json::Value>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub network: Option<Vec<NetworkResponse>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub screenshot: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub extract: Option<serde_json::Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub json: Option<serde_json::Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub summary: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub answer: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub warning: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub attributes: Option<Vec<ExtractedAttribute>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub actions: Option<ActionsResult>,
  pub metadata: DocumentMetadata,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub serp_results: Option<SerpResults>,
}

/// `Document.serpResults`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerpResults {
  pub title: String,
  pub description: String,
  pub url: String,
}

/// NUL is never meaningful text and PostgreSQL text columns reject it.
/// Ported from the `stripNulCharacters` transformer.
pub fn strip_nul_characters(document: &mut Document) {
  if let Some(markdown) = document.markdown.as_mut() {
    *markdown = markdown.replace('\u{0}', "");
  }
  if let Some(html) = document.html.as_mut() {
    *html = html.replace('\u{0}', "");
  }
  if let Some(raw_html) = document.raw_html.as_mut() {
    *raw_html = raw_html.replace('\u{0}', "");
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn document_omits_absent_fields() {
    let document = Document {
      markdown: Some("# Hello".to_string()),
      metadata: DocumentMetadata::from_engine("https://example.com", "https://example.com", 200),
      ..Document::default()
    };
    let json = serde_json::to_value(&document).expect("serialize document");
    let object = json.as_object().expect("document object");
    assert!(object.contains_key("markdown"));
    assert!(object.contains_key("metadata"));
    assert!(!object.contains_key("html"));
    assert!(!object.contains_key("screenshot"));
  }

  #[test]
  fn metadata_uses_camel_case() {
    let document = Document {
      metadata: DocumentMetadata::from_engine("https://example.com", "https://example.com", 200),
      ..Document::default()
    };
    let json = serde_json::to_value(&document).expect("serialize document");
    let metadata = json
      .get("metadata")
      .and_then(|value| value.as_object())
      .expect("metadata object");
    assert!(metadata.contains_key("sourceURL"));
    assert!(metadata.contains_key("statusCode"));
    assert!(metadata.contains_key("proxyUsed"));
  }
}

#[cfg(test)]
mod metadata_tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn merging_keeps_custom_tags_and_survives_repeated_ones() {
    let mut metadata = DocumentMetadata::from_engine("https://a.example", "https://a.example", 200);
    metadata.merge_extracted([
      ("title".to_string(), json!("Page")),
      ("robots".to_string(), json!(["index", "follow"])),
      ("viewport".to_string(), json!("width=device-width")),
      ("og:image".to_string(), json!(["a.png", "b.png"])),
      ("statusCode".to_string(), json!("not a number")),
    ]);
    assert_eq!(metadata.title.as_deref(), Some("Page"));
    assert_eq!(metadata.robots, Some(json!(["index", "follow"])));
    assert_eq!(metadata.status_code, 200);
    let value = serde_json::to_value(&metadata).expect("serialize");
    assert_eq!(value.get("viewport"), Some(&json!("width=device-width")));
    assert_eq!(value.get("og:image"), Some(&json!(["a.png", "b.png"])));
    assert_eq!(
      serde_json::from_value::<DocumentMetadata>(value).expect("parse"),
      metadata
    );
  }

  #[test]
  fn metadata_covers_the_pinned_response_schema_fields() {
    let metadata = DocumentMetadata {
      canonical_url: Some("https://a.example/canonical".to_string()),
      author: Some("Ada".to_string()),
      alternates: Some(vec![DocumentAlternateLink {
        href: "https://a.example/fr".to_string(),
        hreflang: Some("fr".to_string()),
        link_type: Some("text/html".to_string()),
        title: None,
      }]),
      headings: Some(vec![DocumentHeading {
        level: 1,
        text: "Hello".to_string(),
      }]),
      json_ld: Some(vec![json!({"@type": "Article"})]),
      markdown_source: Some(crate::options::MarkdownSource::HtmlConversion),
      etag: Some("\"abc\"".to_string()),
      partial: Some(true),
      timed_out_formats: Some(vec!["json".to_string()]),
      ..DocumentMetadata::from_engine("https://a.example", "https://a.example", 200)
    };
    let value = serde_json::to_value(&metadata).expect("serialize metadata");
    let object = value.as_object().expect("metadata object");
    for key in [
      "canonicalUrl",
      "author",
      "alternates",
      "headings",
      "jsonLd",
      "markdownSource",
      "etag",
      "partial",
      "timedOutFormats",
    ] {
      assert!(
        object.contains_key(key),
        "missing pinned metadata field {key}"
      );
    }
    assert_eq!(value["markdownSource"], json!("html-conversion"));
    assert_eq!(
      value["alternates"][0]["href"],
      json!("https://a.example/fr")
    );
    assert_eq!(value["alternates"][0]["type"], json!("text/html"));
    assert_eq!(value["headings"][0], json!({"level": 1, "text": "Hello"}));
    assert_eq!(value["jsonLd"][0]["@type"], json!("Article"));
    assert_eq!(
      serde_json::from_value::<DocumentMetadata>(value).expect("parse metadata"),
      metadata
    );
  }
}
