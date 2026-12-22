//! Search result and response types, ported from the search interfaces in
//! `apps/api/src/lib/entities.ts`: `WebSearchResult`, `NewsSearchResult`,
//! `ImageSearchResult` and `SearchV2Response`.
//!
//! Wire-format rules that matter: every absent field is omitted (the TS
//! interfaces declare them optional) and field names are camelCase. The
//! scraped-content fields (`markdown`, `html`, ...) are only populated when
//! the request carried `scrapeOptions` and per-result scraping runs — this
//! port returns the plain result list (see `crate` docs for the deviation).

use firecrawl_types::DocumentMetadata;
use serde::{Deserialize, Serialize};

/// `WebSearchResult`: one web search hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchResult {
  pub url: String,
  pub title: String,
  pub description: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub position: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub category: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub markdown: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub html: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub raw_html: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub links: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub screenshot: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub metadata: Option<DocumentMetadata>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub answer: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub highlights: Option<String>,
}

impl WebSearchResult {
  /// A bare result exactly as the SearXNG backend produces it
  /// (`url`/`title`/`content`, no position, no category).
  pub fn new(url: String, title: String, description: String) -> Self {
    Self {
      url,
      title,
      description,
      position: None,
      category: None,
      markdown: None,
      html: None,
      raw_html: None,
      links: None,
      screenshot: None,
      metadata: None,
      answer: None,
      highlights: None,
    }
  }
}

/// `NewsSearchResult`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewsSearchResult {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub snippet: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub date: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub image_url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub position: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub category: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub markdown: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub html: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub raw_html: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub links: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub screenshot: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub metadata: Option<DocumentMetadata>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub answer: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub highlights: Option<String>,
}

/// `ImageSearchResult`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSearchResult {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub title: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub image_url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub image_width: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub image_height: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub url: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub position: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub answer: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub highlights: Option<String>,
}

/// `PaperSearchResult` from `lib/entities.ts`: one paper search hit. The
/// upstream interface is produced by the hosted paper search hook, so the
/// contributed-provider path carries the same shape here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaperSearchResult {
  pub paper_id: String,
  pub primary_id: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub ids: Option<serde_json::Map<String, serde_json::Value>>,
  pub title: String,
  #[serde(rename = "abstract")]
  pub abstract_text: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub authors: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub created_date: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub update_date: Option<String>,
  pub score: f64,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub signals: Option<serde_json::Map<String, serde_json::Value>>,
}

/// `SearchV2Response`: the `data` payload of a v2 search response. `tools` and
/// `skills` are only produced by extension-service hooks, never on the
/// self-hosted SearXNG path, so they are kept as raw JSON values here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub tools: Option<Vec<serde_json::Value>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub skills: Option<Vec<serde_json::Value>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub papers: Option<Vec<PaperSearchResult>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub web: Option<Vec<WebSearchResult>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub images: Option<Vec<ImageSearchResult>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub news: Option<Vec<NewsSearchResult>>,
}

impl SearchResponse {
  /// A response carrying only a `web` group, the shape the SearXNG provider
  /// returns (`{ web: [...] }`).
  pub fn with_web(web: Vec<WebSearchResult>) -> Self {
    Self {
      web: Some(web),
      ..Self::default()
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn web_result_omits_absent_fields() -> Result<(), serde_json::Error> {
    let result = WebSearchResult::new(
      "https://example.com".to_string(),
      "Example".to_string(),
      "An example page.".to_string(),
    );
    let json = serde_json::to_value(&result)?;
    assert!(json.as_object().is_some_and(|object| {
      object.contains_key("url")
        && object.contains_key("title")
        && object.contains_key("description")
        && !object.contains_key("position")
        && !object.contains_key("category")
        && !object.contains_key("markdown")
    }));
    Ok(())
  }

  #[test]
  fn response_serializes_only_present_groups() -> Result<(), serde_json::Error> {
    let response = SearchResponse::with_web(vec![WebSearchResult::new(
      "https://example.com".to_string(),
      "Example".to_string(),
      String::new(),
    )]);
    let json = serde_json::to_value(&response)?;
    assert!(json.as_object().is_some_and(|object| {
      !object.contains_key("tools")
        && !object.contains_key("skills")
        && !object.contains_key("images")
        && !object.contains_key("news")
        && object
          .get("web")
          .is_some_and(|value| value.as_array().is_some_and(|results| results.len() == 1))
    }));
    Ok(())
  }

  #[test]
  fn empty_web_group_stays_present() -> Result<(), serde_json::Error> {
    let response = SearchResponse::with_web(Vec::new());
    let json = serde_json::to_value(&response)?;
    assert!(
      json
        .get("web")
        .is_some_and(|value| value.as_array().is_some_and(|results| results.is_empty()))
    );
    Ok(())
  }

  #[test]
  fn paper_results_use_upstream_field_names_and_omit_absent_fields()
  -> Result<(), Box<dyn std::error::Error>> {
    let paper = PaperSearchResult {
      paper_id: "1".into(),
      primary_id: "arxiv:2105.05233".into(),
      ids: None,
      title: "Paper".into(),
      abstract_text: "Abstract".into(),
      authors: Some(vec!["Ada".into()]),
      created_date: Some("2024-02-29".into()),
      update_date: None,
      score: 0.9,
      signals: None,
    };
    let response = SearchResponse {
      papers: Some(vec![paper]),
      ..SearchResponse::default()
    };
    let json = serde_json::to_value(&response)?;
    let papers = json
      .get("papers")
      .and_then(serde_json::Value::as_array)
      .ok_or("papers group")?;
    let row = papers.first().ok_or("paper row")?;
    assert_eq!(
      row.get("paperId").and_then(serde_json::Value::as_str),
      Some("1")
    );
    assert_eq!(
      row.get("primaryId").and_then(serde_json::Value::as_str),
      Some("arxiv:2105.05233")
    );
    assert_eq!(
      row.get("abstract").and_then(serde_json::Value::as_str),
      Some("Abstract")
    );
    assert_eq!(
      row.get("createdDate").and_then(serde_json::Value::as_str),
      Some("2024-02-29")
    );
    assert!(!row.as_object().is_some_and(|object| {
      object.contains_key("ids")
        || object.contains_key("updateDate")
        || object.contains_key("signals")
        || object.contains_key("abstractText")
    }));
    Ok(())
  }
}
