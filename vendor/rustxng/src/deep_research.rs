//! Deep research: plan sub-queries, search and fetch, then synthesise a
//! cited report.
//!
//! The flow mirrors the "deep research" agent pattern from the literature
//! (plan -> search -> fetch -> synthesise). RustXNG already owns the search
//! and fetch halves; this module adds the orchestration plus an optional LLM
//! for query planning and report synthesis.
//!
//! Without an LLM configured the endpoint still works: it runs a thorough
//! search, fetches the top pages and returns a structured evidence bundle the
//! caller (an agent) can synthesise itself.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::aggregator::{SearchRequest, Searcher};
use crate::query::Query;

/// One source gathered during research.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResearchSource {
    pub url: String,
    pub title: String,
    pub content: String,
    /// Which sub-query produced this source.
    pub query: String,
}

/// The result of a deep research run.
#[derive(Debug, Clone, Serialize)]
pub struct ResearchReport {
    pub question: String,
    /// Sub-queries that were searched.
    pub queries: Vec<String>,
    /// Deduplicated sources, best first.
    pub sources: Vec<ResearchSource>,
    /// Markdown report with [n] citations, `None` when no LLM is configured.
    pub report: Option<String>,
    /// Whether an LLM was used for planning / synthesis.
    pub llm_used: bool,
    pub elapsed_ms: u64,
}

/// Minimal OpenAI-compatible chat client.
pub struct LLMClient {
    base_url: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
}

impl LLMClient {
    pub fn new(
        base_url: &str,
        api_key: &str,
        model: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|error| format!("llm client: {error}"))?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            client,
        })
    }

    /// One chat completion, returning the assistant message text.
    pub async fn complete(&self, system: &str, user: &str) -> Result<String, String> {
        let body = serde_json::json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user}
            ],
            "temperature": 0.2
        });
        let mut response = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|error| format!("llm request: {error}"))?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("llm response: {error}"))?
        {
            if chunk.len() > 4 * 1024 * 1024 - bytes.len() {
                return Err("llm response too large".to_string());
            }
            bytes.extend_from_slice(&chunk);
        }
        let payload: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| format!("llm response: {error}"))?;
        if !status.is_success() {
            let message = payload
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(|value| value.as_str())
                .unwrap_or("unknown error");
            return Err(format!("llm http {}: {message}", status.as_u16()));
        }
        payload
            .get("choices")
            .and_then(|choices| choices.get(0))
            .and_then(|choice| choice.get("message"))
            .and_then(|message| message.get("content"))
            .and_then(|content| content.as_str())
            .map(str::to_string)
            .ok_or_else(|| "llm response missing content".to_string())
    }
}

/// Ask the LLM for a small set of diverse search sub-queries (JSON array).
async fn plan_queries(
    llm: &LLMClient,
    question: &str,
    max_queries: usize,
) -> Result<Vec<String>, String> {
    let system = "You plan web searches. Reply with ONLY a JSON array of short, diverse search queries that together cover the question. No prose, no markdown fence.";
    let user = format!(
        "Question: {question}\nReturn at most {max_queries} queries as a JSON array of strings."
    );
    let text = llm.complete(system, &user).await?;
    Ok(parse_string_array(&text, max_queries))
}

/// Ask the LLM for a markdown report with [n] citations into the sources.
async fn synthesise(
    llm: &LLMClient,
    question: &str,
    sources: &[ResearchSource],
) -> Result<String, String> {
    let mut context = String::new();
    for (index, source) in sources.iter().enumerate() {
        context.push_str(&format!(
            "[{}] {}\nURL: {}\n{}\n\n",
            index + 1,
            source.title,
            source.url,
            source.content.chars().take(2000).collect::<String>()
        ));
    }
    let system = "You are a research analyst. Write a clear, well structured markdown report that answers the question using ONLY the numbered sources. Cite sources inline as [1], [2]. Do not invent facts that are not in the sources. End with a '## Sources' list of [n] title - URL lines.";
    let user = format!("Question: {question}\n\nSources:\n\n{context}");
    llm.complete(system, &user).await
}

/// Extract a JSON string array from an LLM reply (tolerates prose/fences).
fn parse_string_array(text: &str, max: usize) -> Vec<String> {
    let start = text.find('[');
    let end = text.rfind(']');
    let Some(start) = start else {
        return Vec::new();
    };
    let Some(end) = end.filter(|end| *end > start) else {
        return Vec::new();
    };
    // The reply may wrap the array in prose or a markdown fence; the slice
    // between the outermost brackets is the array itself. Parse it as JSON
    // instead of splitting on commas, which corrupts entries that contain
    // commas or escaped quotes.
    serde_json::from_str::<Vec<String>>(&text[start..=end])
        .unwrap_or_default()
        .into_iter()
        .filter(|item| !item.trim().is_empty())
        .take(max)
        .collect()
}

/// No-LLM plan: derive a few query variants from the question itself.
fn fallback_queries(question: &str, max: usize) -> Vec<String> {
    let base = question.trim().to_string();
    let mut queries = vec![base.clone()];
    let suffixes = if question
        .chars()
        .any(|ch| matches!(ch, '\u{AC00}'..='\u{D7A3}' | '\u{3130}'..='\u{318F}'))
    {
        ["개요", "모범 사례", "예시"]
    } else if question
        .chars()
        .any(|ch| matches!(ch, '\u{3040}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}'))
    {
        ["概要", "ベストプラクティス", "例"]
    } else {
        ["overview", "best practices", "examples"]
    };
    for suffix in suffixes {
        if queries.len() >= max {
            break;
        }
        queries.push(format!("{base} {suffix}"));
    }
    queries
}

impl Searcher {
    /// Run a deep research pass for one question.
    ///
    /// With an LLM configured this plans sub-queries and synthesises a cited
    /// report; without one it still gathers a thorough evidence bundle.
    pub async fn research(
        &self,
        question: &str,
        max_queries: usize,
        max_sources: usize,
    ) -> ResearchReport {
        let started = Instant::now();
        let settings = self.settings.research.clone();
        let llm = if settings.enabled && !settings.api_key.is_empty() {
            LLMClient::new(
                &settings.base_url,
                &settings.api_key,
                &settings.model,
                Duration::from_secs(settings.timeout),
            )
            .ok()
        } else {
            None
        };

        // 1. plan sub-queries
        let mut planned_with_llm = false;
        let queries = match &llm {
            Some(client) => match plan_queries(client, question, max_queries).await {
                Ok(queries) if !queries.is_empty() => {
                    planned_with_llm = true;
                    queries
                }
                _ => fallback_queries(question, max_queries),
            },
            None => fallback_queries(question, max_queries),
        };

        // 2. search each sub-query, keep the top results with their content
        let mut sources: Vec<ResearchSource> = Vec::new();
        let searches = queries.iter().map(|query| {
            let parsed = Query::parse(query, &self.registry, &[]);
            let request = SearchRequest {
                max_results: Some(5),
                include_raw_content: true,
                ..SearchRequest::new(parsed)
            };
            self.search(request)
        });
        let responses = futures::future::join_all(searches).await;
        for (query, response) in queries.iter().zip(responses) {
            for result in response.results {
                sources.push(ResearchSource {
                    url: result.url.clone(),
                    title: result.title.clone(),
                    content: result.raw_content.clone().unwrap_or(result.content.clone()),
                    query: query.clone(),
                });
            }
        }

        // 3. deduplicate by URL, preserving search relevance order, then cap
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        sources.retain(|source| seen.insert(source.url.clone()));
        sources.truncate(max_sources.max(1));

        // 4. synthesise a report when an LLM is available
        let report = match &llm {
            Some(client) => synthesise(client, question, &sources).await.ok(),
            None => None,
        };

        let llm_used = planned_with_llm || report.is_some();
        ResearchReport {
            question: question.to_string(),
            queries,
            sources,
            report,
            llm_used,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_array_from_llm_reply() {
        let items = parse_string_array("[\"rust async\", \"tokio runtime\"]", 5);
        assert_eq!(
            items,
            vec!["rust async".to_string(), "tokio runtime".to_string()]
        );
    }

    #[test]
    fn parses_array_wrapped_in_prose_and_fences() {
        let text = "Here you go:\n```json\n[\"a\", \"b\"]\n```";
        let items = parse_string_array(text, 5);
        assert_eq!(items, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn parses_entries_containing_commas() {
        let items = parse_string_array(
            "[\"Paris, Texas population\", \"Austin, Texas weather\"]",
            5,
        );
        assert_eq!(
            items,
            vec![
                "Paris, Texas population".to_string(),
                "Austin, Texas weather".to_string()
            ]
        );
    }

    #[test]
    fn parses_escaped_quotes_in_entries() {
        let items = parse_string_array("[\"Paris, Texas population\", \"a\\\"b\"]", 5);
        assert_eq!(
            items,
            vec!["Paris, Texas population".to_string(), "a\"b".to_string()]
        );
    }

    #[test]
    fn rejects_invalid_json() {
        let items = parse_string_array("[rust async, tokio runtime]", 3);
        assert!(items.is_empty());
    }

    #[test]
    fn rejects_a_reply_without_an_array() {
        let items = parse_string_array("just some prose", 3);
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn invalid_plans_fall_back_to_the_original_question() {
        use crate::settings::Settings;
        use axum::{Json, Router, routing::post};

        for reply in [
            "[rust async, tokio runtime]",
            "just some prose",
            "[]",
            r#"["", "  "]"#,
        ] {
            let app = Router::new().route(
                "/chat/completions",
                post(move || async move {
                    Json(serde_json::json!({
                        "choices": [{"message": {"content": reply}}]
                    }))
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut settings = Settings::defaults();
            settings.engines.clear();
            settings.search.local_index_path.clear();
            settings.search.wikipedia_index_path.clear();
            settings.research.enabled = true;
            settings.research.base_url = base_url;
            settings.research.api_key = "test-key".into();
            let searcher = Searcher::new(settings).unwrap();

            let report = searcher.research("Rust ownership", 3, 5).await;
            server.abort();

            assert_eq!(
                report.queries,
                [
                    "Rust ownership",
                    "Rust ownership overview",
                    "Rust ownership best practices"
                ],
                "{reply}"
            );
            assert_eq!(report.report.as_deref(), Some(reply));
            assert!(report.llm_used);
        }
    }

    #[tokio::test]
    async fn failed_llm_calls_do_not_count_as_used() {
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error": {"message": "failed"}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut settings = crate::settings::Settings::defaults();
        settings.engines.clear();
        settings.search.local_index_path.clear();
        settings.search.wikipedia_index_path.clear();
        settings.research.enabled = true;
        settings.research.base_url = base_url;
        settings.research.api_key = "test-key".into();
        let report = Searcher::new(settings)
            .unwrap()
            .research("Rust", 2, 5)
            .await;
        server.abort();
        assert!(!report.llm_used);
        assert!(report.report.is_none());
    }

    #[test]
    fn fallback_queries_use_the_question_script() {
        assert_eq!(
            fallback_queries("검색", 4),
            ["검색", "검색 개요", "검색 모범 사례", "검색 예시"]
        );
        assert_eq!(
            fallback_queries("検索", 4),
            ["検索", "検索 概要", "検索 ベストプラクティス", "検索 例"]
        );
        assert_eq!(fallback_queries("かな", 2), ["かな", "かな 概要"]);
    }

    #[test]
    fn fallback_queries_expand_the_question() {
        let queries = fallback_queries("rust async", 5);
        assert!(queries.len() >= 2);
        assert_eq!(queries[0], "rust async");
        assert!(queries.iter().any(|q| q.contains("overview")));
    }

    #[test]
    fn fallback_queries_respect_max() {
        let queries = fallback_queries("q", 2);
        assert!(queries.len() <= 2);
    }
}
