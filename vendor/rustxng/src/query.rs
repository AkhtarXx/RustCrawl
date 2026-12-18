//! Search query parsing, ported from `searx/query.py`.
//!
//! Supported syntax (all of it is upstream behaviour):
//!
//! * `!engine` / `!shortcut` — search a single engine,
//! * `!category` — search every engine of a category,
//! * `!!` — "feeling lucky": redirect to the first result,
//! * `!!bang` — hand the query over to an external service,
//! * `:<lang>` — force a language (`:ja`, `:japanese`, `:japan`),
//! * `<3` — force a timeout of 3 seconds (`<850` = 850 ms),
//! * everything else is kept as search terms.
//!
//! On top of the parsing, [`Query::understanding`] derives LLM-independent
//! query metadata (intent, freshness, normalized terms, entities) from the
//! search terms alone.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::categories;
use crate::engine::EngineRegistry;
use crate::external_bangs;
use crate::locales;

/// Time ranges understood by the `time_range` request parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeRange {
    Day,
    Week,
    Month,
    Year,
}

impl TimeRange {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "day" => Some(Self::Day),
            "week" => Some(Self::Week),
            "month" => Some(Self::Month),
            "year" => Some(Self::Year),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    /// The window length in seconds (engines with epoch based filters).
    pub fn seconds(range: Option<TimeRange>) -> Option<i64> {
        range.map(|range| match range {
            Self::Day => 86_400,
            Self::Week => 604_800,
            Self::Month => 2_592_000,
            Self::Year => 31_536_000,
        })
    }

    /// The oldest instant a date based filter may return.
    pub fn since(range: Option<TimeRange>) -> Option<chrono::DateTime<chrono::Utc>> {
        Self::seconds(range).map(|seconds| chrono::Utc::now() - chrono::Duration::seconds(seconds))
    }
}

/// A reference to an engine (optionally in the context of a category bang).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EngineRef {
    pub name: String,
    pub category: Option<String>,
}

/// Parsed raw text query.
#[derive(Debug, Clone)]
pub struct Query {
    /// The raw query as typed by the user.
    pub raw: String,
    /// Special parts (`!bang`, `:lang`, `<3`, `!!`).
    pub query_parts: Vec<String>,
    /// The search terms.
    pub user_query_parts: Vec<String>,
    /// Languages requested with `:lang` (normalised, e.g. `ja`, `en-US`).
    pub languages: Vec<String>,
    /// Timeout limit requested with `<n`, in seconds.
    pub timeout_limit: Option<f64>,
    /// External bang requested with `!!name`.
    pub external_bang: Option<String>,
    /// True when at least one `!engine` / `!category` bang was used.
    pub specific: bool,
    /// Engines selected with `!engine` bangs.
    pub engine_refs: Vec<EngineRef>,
    /// Autocompletion candidates collected while parsing.
    pub autocomplete_list: Vec<String>,
    /// `!!` was used: redirect to the first result.
    pub redirect_to_first_result: bool,
    /// Engines disabled in the user preferences.
    pub disabled_engines: Vec<String>,

    // ----- request parameters (filled by the web layer) -----
    /// UI locale, used for engine region/language selection.
    pub locale: String,
    /// 1-based page number.
    pub pageno: u32,
    /// Time range filter.
    pub time_range: Option<TimeRange>,
    /// Safe search level, 0-2.
    pub safesearch: u8,
    /// Categories selected in the UI.
    pub categories: Vec<String>,
    /// Engines selected in the UI.
    pub engines: Vec<String>,
    /// `search.max_page`.
    pub max_page: u32,
}

impl Query {
    /// Parse `raw` and return the query with default request parameters.
    pub fn parse(raw: &str, registry: &EngineRegistry, disabled_engines: &[String]) -> Query {
        let mut query = Query {
            raw: raw.to_string(),
            query_parts: Vec::new(),
            user_query_parts: Vec::new(),
            languages: Vec::new(),
            timeout_limit: None,
            external_bang: None,
            specific: false,
            engine_refs: Vec::new(),
            autocomplete_list: Vec::new(),
            redirect_to_first_result: false,
            disabled_engines: disabled_engines.to_vec(),
            locale: String::new(),
            pageno: 1,
            time_range: None,
            safesearch: 0,
            categories: Vec::new(),
            engines: Vec::new(),
            max_page: 0,
        };
        query.parse_query(raw, registry);
        query
    }

    fn parse_query(&mut self, raw: &str, registry: &EngineRegistry) {
        // Split on whitespace but keep empty parts out: upstream splits with a
        // capturing group to preserve the original spacing, which we only need
        // for `full_query`.
        let parts: Vec<&str> = raw.split_whitespace().collect();
        let last_index = parts.len().saturating_sub(1);

        for (index, part) in parts.iter().enumerate() {
            let enable_autocomplete = index == last_index;
            let special = self.parse_part(part, enable_autocomplete, registry);
            if special {
                self.query_parts.push((*part).to_string());
            } else {
                self.user_query_parts.push((*part).to_string());
            }
        }
    }

    fn parse_part(&mut self, part: &str, autocomplete: bool, registry: &EngineRegistry) -> bool {
        if part == "!!" {
            self.redirect_to_first_result = true;
            return true;
        }
        if let Some(rest) = part.strip_prefix("!!") {
            if !rest.is_empty() {
                let value = rest.to_lowercase();
                if external_bangs::lookup(&value).is_some() {
                    self.external_bang = Some(value);
                    return true;
                }
                if autocomplete {
                    for bang in external_bangs::autocomplete(&value) {
                        self.add_autocomplete(format!("!!{bang}"));
                    }
                }
            }
            return false;
        }
        if let Some(rest) = part.strip_prefix('<') {
            if self.parse_timeout(rest) {
                return true;
            }
            if autocomplete && rest.is_empty() {
                self.add_autocomplete("<3".to_string());
                self.add_autocomplete("<850".to_string());
            }
            return false;
        }
        if let Some(rest) = part.strip_prefix(':') {
            let value = rest.to_lowercase().replace('_', "-");
            if self.parse_language(&value) {
                return true;
            }
            if autocomplete {
                self.autocomplete_languages(&value);
            }
            return false;
        }
        if let Some(rest) = part.strip_prefix('!') {
            let value = rest.replace(['-', '_'], " ").to_lowercase();
            if self.parse_bang(&value, registry) {
                self.specific = true;
                return true;
            }
            if autocomplete {
                self.autocomplete_bangs(&value, registry);
            }
        }
        false
    }

    fn parse_timeout(&mut self, value: &str) -> bool {
        if value.is_empty() || !value.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        let raw: u64 = match value.parse() {
            Ok(raw) => raw,
            Err(_) => return false,
        };
        // below 100 the unit is seconds, 100 and above it is milliseconds
        self.timeout_limit = Some(if raw < 100 {
            raw as f64
        } else {
            raw as f64 / 1000.0
        });
        true
    }

    fn parse_bang(&mut self, value: &str, registry: &EngineRegistry) -> bool {
        if value.is_empty() {
            return false;
        }
        // !engine (name or shortcut)
        if let Some(engine) = registry.get(value).or_else(|| registry.by_shortcut(value)) {
            self.engine_refs.push(EngineRef {
                name: engine.name().to_string(),
                category: None,
            });
            return true;
        }
        if matches!(value, "local index" | "wikipedia index") {
            self.engine_refs.push(EngineRef {
                name: value.replace(' ', "_"),
                category: None,
            });
            return true;
        }
        // !category
        let category = categories::normalize(value);
        if registry.has_category(&category) {
            for name in registry.engines_in_category(&category) {
                if !self.disabled_engines.contains(&name) {
                    self.engine_refs.push(EngineRef {
                        name,
                        category: Some(category.clone()),
                    });
                }
            }
            return true;
        }
        false
    }

    fn autocomplete_bangs(&mut self, value: &str, registry: &EngineRegistry) {
        if value.is_empty() {
            for suggestion in ["images", "wikipedia", "osm"] {
                if !self.disabled_engines.iter().any(|d| d == suggestion) {
                    self.add_autocomplete(format!("!{suggestion}"));
                }
            }
            return;
        }
        for category in registry.categories() {
            if category.starts_with(value) {
                self.add_autocomplete(format!("!{}", category.replace(' ', "_")));
            }
        }
        for engine in registry.names() {
            if engine.to_lowercase().starts_with(value) {
                self.add_autocomplete(format!("!{}", engine.replace(' ', "_")));
            }
        }
        for shortcut in registry.shortcuts() {
            if shortcut.starts_with(value) {
                self.add_autocomplete(format!("!{shortcut}"));
            }
        }
    }

    fn parse_language(&mut self, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        let mut found = false;
        for locale in locales::LOCALES {
            let id = locale.id.to_lowercase();
            let english = locale.english.to_lowercase();
            let native = locale.native.to_lowercase();
            let country = locale.country.to_lowercase();
            let matches = value == id
                || value == english
                || value == native
                || (!country.is_empty() && value.replace('-', " ") == country);
            if matches && !self.languages.contains(&normalise_locale(&id)) {
                self.languages.push(normalise_locale(&id));
                found = true;
                if value == id {
                    break;
                }
            }
        }
        // A valid, yet not selectable language code (upstream allows it too).
        if is_language_code(value) || value == "auto" {
            let normalised = if value == "auto" {
                "auto".to_string()
            } else {
                normalise_locale(value)
            };
            if !self.languages.contains(&normalised) {
                self.languages.push(normalised);
                found = true;
            }
        }
        found
    }

    fn autocomplete_languages(&mut self, value: &str) {
        if value.is_empty() {
            for tag in [":en", ":en_us", ":english", ":united_kingdom"] {
                self.add_autocomplete(tag.to_string());
            }
            return;
        }
        for locale in locales::LOCALES.iter().take(2000) {
            let id = locale.id.to_lowercase();
            let english = locale.english.to_lowercase();
            if id.starts_with(value) {
                let suggestion = if value.len() <= 2 {
                    id.split('-').next().unwrap_or(&id).to_string()
                } else {
                    id.clone()
                };
                self.add_autocomplete(format!(":{suggestion}"));
            }
            if english.starts_with(value) {
                self.add_autocomplete(format!(":{}", english.replace('-', "_")));
            }
            let country = locale.country.to_lowercase();
            if !country.is_empty() && country.starts_with(&value.replace('-', " ")) {
                self.add_autocomplete(format!(":{}", country.replace(' ', "_")));
            }
        }
    }

    fn add_autocomplete(&mut self, value: String) {
        if !self.autocomplete_list.contains(&value) {
            self.autocomplete_list.push(value);
        }
    }

    /// The search terms, without the special parts.
    pub fn query_text(&self) -> String {
        self.user_query_parts.join(" ")
    }

    /// The full query, special parts first (upstream `getFullQuery`).
    pub fn full_query(&self) -> String {
        format!("{} {}", self.query_parts.join(" "), self.query_text())
            .trim()
            .to_string()
    }

    /// A copy of this query with different search terms, keeping the bangs.
    pub fn with_query(&self, text: &str) -> Query {
        let mut clone = self.clone();
        clone.user_query_parts = text.split_whitespace().map(str::to_string).collect();
        clone.raw = clone.full_query();
        clone.autocomplete_list.clear();
        clone
    }

    /// Engines referenced by `!engine` bangs.
    pub fn engine_ref_names(&self) -> Vec<String> {
        self.engine_refs
            .iter()
            .map(|reference| reference.name.clone())
            .collect()
    }

    /// The language sent to the engines: the first requested language, or the
    /// UI locale when nothing was requested.
    pub fn engine_language(&self) -> String {
        // "all" asks for no language filter; where one language is needed
        // (which Wikipedia to ask, a translation target) it behaves like "auto".
        let automatic = self
            .languages
            .first()
            .is_some_and(|language| language == "auto" || language == "all");
        if let Some(language) = self
            .languages
            .first()
            .filter(|language| language.as_str() != "auto" && language.as_str() != "all")
        {
            return language.clone();
        }
        if !automatic && !self.locale.is_empty() {
            return self.locale.clone();
        }
        // Neither the UI nor the request chose a language: follow the query.
        // Japanese and Korean engines answer queries in their own language
        // far better than "all" does.
        query_language(&self.query_text()).to_string()
    }

    /// With no language chosen ("auto"), a Japanese query searches in
    /// Japanese even when the locale only came from the UI language: the UI
    /// locale says how to show the page, not what the query is written in.
    /// `explicit_locale` is true when the request itself named a locale.
    pub fn follow_query_script(&mut self, explicit_locale: bool) {
        if explicit_locale || !self.languages.iter().all(|language| language == "auto") {
            return;
        }
        let ui_locale = std::mem::take(&mut self.locale);
        let detected = self.engine_language();
        self.locale = if matches!(detected.as_str(), "ja" | "ko") {
            detected
        } else {
            ui_locale
        };
    }

    /// Apply the `language` request parameter, following upstream's
    /// `parse_lang` (`searx/webadapter.py`): a `:lang` bang in the query
    /// wins over the parameter, and a value that is neither a language
    /// code nor `auto` is an error (upstream answers 400).
    pub fn apply_language_param(&mut self, value: &str) -> Result<(), String> {
        let value = value.trim();
        if value.is_empty() || !self.languages.is_empty() {
            return Ok(());
        }
        match language_code_value(value) {
            Some(language) => {
                self.languages.push(language);
                Ok(())
            }
            None => Err(format!("invalid language code: {value}")),
        }
    }

    /// Fill the language from the preferences when neither a bang nor the
    /// `language` parameter chose one (upstream's last resort in
    /// `parse_lang`). Invalid values and `auto` are ignored: `auto` is
    /// the seeded default, and honouring it here would suppress the
    /// locale / query-language fallback in [`Query::engine_language`].
    pub fn apply_language_preference(&mut self, value: &str) {
        if !self.languages.is_empty() {
            return;
        }
        if let Some(language) = language_code_value(value) {
            if language != "auto" && language != "all" {
                self.languages.push(language);
            }
        }
    }

    /// The categories used for this search (UI selection or bang categories).
    pub fn selected_categories(&self) -> Vec<String> {
        if !self.categories.is_empty() {
            return self.categories.clone();
        }
        let bang_categories: BTreeSet<String> = self
            .engine_refs
            .iter()
            .filter_map(|reference| reference.category.clone())
            .collect();
        if !bang_categories.is_empty() {
            return bang_categories.into_iter().collect();
        }
        vec![categories::GENERAL.to_string()]
    }

    /// LLM-independent understanding of the search terms (roadmap 5.2):
    /// intent, freshness requirement, normalized terms and entity-like
    /// tokens. Bangs, `:lang` and `<n` parts are not search terms, so they
    /// never reach the analysis. Routing (5.1) and ranking (5.3) consume this
    /// instead of re-parsing the raw text.
    pub fn understanding(&self) -> QueryUnderstanding {
        QueryUnderstanding::analyze(&self.query_text())
    }
}

// ---------------------------------------------------------------------------
// Query understanding (roadmap 5.2). Everything here is lexical: no model,
// no network, and the only external input is the clock for relative years
// ("last year"). Analysis always runs on the search terms alone, never on the
// bang / `:lang` / `<n` syntax, so existing query parsing is untouched.
// ---------------------------------------------------------------------------

/// The estimated search intent of a query, derived from lexical signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchIntent {
    /// Broad topic exploration ("rust async runtime").
    Informational,
    /// The user wants a specific site or page ("example.com", "github ログイン").
    Navigational,
    /// A direct question or fact lookup ("what is ownership", "富士山とは").
    Factual,
    /// Code and technical problem solving ("rust エラー 解決", "tokio::runtime").
    CodeTechnical,
    /// News and current events ("breaking news", "最新ニュース").
    News,
}

impl SearchIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Informational => "informational",
            Self::Navigational => "navigational",
            Self::Factual => "factual",
            Self::CodeTechnical => "code_technical",
            Self::News => "news",
        }
    }
}

/// The freshness / recency requirement detected in a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    /// No recency signal: results of any age are acceptable.
    Any,
    /// Recency words ("latest", "today", "最新", "今日", ...): prefer very recent results.
    Recent,
    /// An explicit or relative year: prefer results from that year or later.
    Year(u16),
}

impl Freshness {
    /// The oldest acceptable publication year, when the query names one.
    pub fn min_year(self) -> Option<u16> {
        match self {
            Self::Year(year) => Some(year),
            _ => None,
        }
    }

    /// True when the query carries any freshness signal at all.
    pub fn is_time_sensitive(self) -> bool {
        !matches!(self, Self::Any)
    }

    /// An advisory window for recency. Never apply this as a provider filter
    /// without an explicit user selection.
    pub fn suggested_time_range(self) -> Option<TimeRange> {
        match self {
            Self::Recent => Some(TimeRange::Week),
            _ => None,
        }
    }
}

/// One search term with its estimated importance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryTerm {
    /// Lowercased, edge-punctuation-trimmed token (quoted phrases keep their words).
    pub text: String,
    /// Importance in 0.0..=1.0: stopwords low, quoted phrases / entities high.
    pub weight: f64,
    /// Entity-like token (proper noun, identifier, domain, number, quoted phrase).
    pub is_entity: bool,
}

/// Structured, LLM-independent understanding of a query's search terms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryUnderstanding {
    /// The search terms with whitespace collapsed (bangs excluded by the caller).
    pub normalized: String,
    /// Script-based language of the terms: `ja`, `ko` or `en`.
    pub language: String,
    /// The dominant estimated intent.
    pub intent: SearchIntent,
    /// The detected freshness / recency requirement.
    pub freshness: Freshness,
    /// The terms in order of appearance, with importance weights.
    pub terms: Vec<QueryTerm>,
    /// Entity-like tokens, deduplicated, in order of appearance.
    pub entities: Vec<String>,
}

impl QueryUnderstanding {
    /// Analyze raw search terms in one pass: normalization, language, intent,
    /// freshness and term importance.
    pub fn analyze(text: &str) -> Self {
        let normalized = normalize_query(text);
        let lower = normalized.to_lowercase();
        let mut terms = Vec::new();
        let mut lower_tokens = Vec::new();
        let mut has_code = false;
        let mut parts = normalized.split('"').enumerate().peekable();
        while let Some((index, part)) = parts.next() {
            // A final unmatched quote leaves its contents as ordinary text.
            if index % 2 == 1 && parts.peek().is_some() {
                let phrase = part.trim();
                if !phrase.is_empty() {
                    has_code |= phrase
                        .split_whitespace()
                        .any(|word| is_code_token(word, &word.to_lowercase()));
                    terms.push(QueryTerm {
                        text: phrase.to_lowercase(),
                        weight: 0.9,
                        is_entity: true,
                    });
                }
                continue;
            }
            for original in part.split_whitespace().filter_map(clean_token) {
                let text = original.to_lowercase();
                has_code |= is_code_token(&original, &text);
                let (weight, is_entity) = term_weight(&original, &text);
                lower_tokens.push(text.clone());
                terms.push(QueryTerm {
                    text,
                    weight,
                    is_entity,
                });
            }
        }
        let mut entities = Vec::new();
        for term in &terms {
            if term.is_entity && !entities.contains(&term.text) {
                entities.push(term.text.clone());
            }
        }
        let freshness = detect_freshness(&lower, &lower_tokens);
        let intent = classify_intent(&lower, &lower_tokens, has_code, freshness);

        Self {
            language: query_language(&normalized).to_string(),
            normalized,
            intent,
            freshness,
            terms,
            entities,
        }
    }

    /// Terms at or above `min_weight`, most important first (stable for ties).
    pub fn important_terms(&self, min_weight: f64) -> Vec<&str> {
        let mut kept: Vec<&QueryTerm> = self
            .terms
            .iter()
            .filter(|term| term.weight >= min_weight)
            .collect();
        kept.sort_by(|a, b| b.weight.total_cmp(&a.weight));
        kept.into_iter().map(|term| term.text.as_str()).collect()
    }
}

/// Local ranking hints only. Never substitute these terms into an engine request.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct RankingHints {
    pub aliases: Vec<&'static [&'static str]>,
    pub questions: Vec<Vec<String>>,
}

// One vote per concept, regardless of the number of translations on a page.
const CONCEPTS: &[&[&str]] = &[
    &["ai", "artificial intelligence", "人工知能", "인공지능"],
    &["ml", "machine learning", "機械学習", "머신러닝"],
    &[
        "llm",
        "large language model",
        "大規模言語モデル",
        "대규모 언어 모델",
    ],
    &[
        "gpu",
        "graphics processing unit",
        "画像処理装置",
        "그래픽 처리 장치",
    ],
    &[
        "cpu",
        "central processing unit",
        "中央処理装置",
        "중앙 처리 장치",
    ],
    &["database", "databases", "データベース", "데이터베이스"],
    &["documentation", "docs", "ドキュメント", "문서화"],
    &["installation", "install", "インストール", "설치"],
    &["configuration", "configure", "設定", "설정"],
    &["price", "pricing", "価格", "가격"],
];

/// Do not match short Latin aliases inside words such as "email" or "html".
pub(crate) fn contains_concept(text: &str, term: &str) -> bool {
    if !term.is_ascii() {
        return text.contains(term);
    }
    let boundary = |c: char| !c.is_alphanumeric() && c != '_';
    text.match_indices(term).any(|(start, _)| {
        text[..start].chars().next_back().is_none_or(boundary)
            && text[start + term.len()..]
                .chars()
                .next()
                .is_none_or(boundary)
    })
}

impl QueryUnderstanding {
    pub(crate) fn ranking_hints(&self) -> RankingHints {
        // Decline the entire rewrite for literal, negated, structured or code
        // queries. Dropping just the operator could reintroduce excluded terms.
        if self.normalized.len() > 512
            || self
                .normalized
                .chars()
                .any(|c| !c.is_alphanumeric() && !matches!(c, ' ' | '?' | '？' | ',' | '、'))
        {
            return RankingHints::default();
        }
        let text = self.normalized.to_lowercase();
        if text
            .split_whitespace()
            .any(|word| matches!(word, "not" | "or" | "without" | "except"))
            || self.normalized.split_whitespace().any(|word| word == "AND")
        {
            return RankingHints::default();
        }
        let aliases = CONCEPTS
            .iter()
            .copied()
            .filter(|group| group.iter().any(|term| contains_concept(&text, term)))
            .take(4)
            .collect();
        RankingHints {
            aliases,
            questions: subquestions(&text),
        }
    }
}

/// Only split explicit questions or coordinated interrogatives. Shared subjects
/// cannot by themselves prove that both parts of a question were answered.
fn subquestions(text: &str) -> Vec<Vec<String>> {
    let text = text.trim_end_matches(['?', '？']);
    let parts: Vec<_> = if text.contains(['?', '？']) {
        text.split(['?', '？']).take(5).collect()
    } else {
        text.split(" and ").take(5).collect()
    };
    if !(2..=4).contains(&parts.len()) {
        return vec![];
    }
    let mut questions = Vec::new();
    for part in parts {
        let part = part.trim().trim_start_matches("and ");
        let first = part.split_whitespace().next().unwrap_or_default();
        let interrogative = matches!(
            first,
            "how" | "what" | "where" | "when" | "why" | "which" | "who"
        );
        let mut terms = Vec::new();
        if interrogative {
            for word in part.split([' ', ',']) {
                if word.len() >= 3 && !is_stopword(word) && !terms.iter().any(|t| t == word) {
                    terms.push(word.to_owned());
                }
            }
        } else if text.contains(['?', '？']) && part.chars().any(is_cjk) {
            // Keep the head of short Japanese and Korean topic questions.
            let topic = ["とは", "は", "ですか", "인가요", "은", "는"]
                .iter()
                .find_map(|suffix| part.strip_suffix(suffix))
                .unwrap_or(part);
            if topic.chars().count() >= 2 {
                terms.push(topic.to_owned());
            }
        }
        if terms.is_empty() || terms.len() > 8 {
            return vec![];
        }
        questions.push(terms);
    }
    let mut distinct = questions.clone();
    for (index, terms) in distinct.iter_mut().enumerate() {
        terms.retain(|term| {
            !questions
                .iter()
                .enumerate()
                .any(|(i, other)| i != index && other.contains(term))
        });
        if terms.is_empty() {
            return vec![];
        }
    }
    distinct
}

/// Collapse every whitespace run into a single space.
fn normalize_query(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Trim punctuation from the edges of a whitespace token; `None` when nothing
/// alphanumeric remains. Inner punctuation (`tokio::runtime`, `site:...`,
/// `node.js`) is kept on purpose: it carries the code / domain signals.
fn clean_token(token: &str) -> Option<String> {
    let trimmed = token.trim_matches(|c: char| !c.is_alphanumeric());
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30ff | 0x3400..=0x9fff | 0xf900..=0xfaff | 0xac00..=0xd7af
    )
}

fn is_stopword(lower: &str) -> bool {
    const EN: &[&str] = &[
        "a", "an", "the", "and", "or", "but", "of", "to", "in", "on", "for", "with", "at", "by",
        "from", "as", "is", "are", "was", "were", "be", "been", "it", "its", "this", "that",
        "these", "those", "there", "here", "what", "why", "how", "who", "whom", "whose", "when",
        "where", "which", "do", "does", "did", "not", "no", "if", "then", "than", "so", "can",
        "could", "will", "would", "should", "may", "might", "must", "also", "into", "about",
        "over", "under", "you", "your", "we", "our", "they", "their", "he", "she", "i", "me", "my",
        "him", "us", "them", "all", "any", "both", "each", "more", "most", "other", "some", "only",
        "own", "same", "too", "very", "just", "up", "down", "out", "off", "per", "via",
    ];
    const JA: &[&str] = &[
        "の", "に", "は", "を", "が", "で", "と", "も", "から", "まで", "より", "や", "か", "ね",
        "よ", "わ", "ぞ", "さ", "て", "し", "た",
    ];
    const KO: &[&str] = &[
        "의", "에", "에서", "가", "이", "은", "는", "을", "를", "과", "와", "도", "로", "으로",
        "부터", "까지", "만",
    ];
    EN.contains(&lower) || JA.contains(&lower) || KO.contains(&lower)
}

/// Code / technical shape of a token: `::` paths, `fn()` calls, source-file
/// extensions, snake_case and camelCase identifiers.
fn is_code_token(original: &str, lower: &str) -> bool {
    if original.contains("::") || lower.ends_with("()") || file_extension(lower) {
        return true;
    }
    let letters = lower.chars().filter(|c| c.is_alphabetic()).count();
    if letters >= 3 && lower.contains('_') {
        return true;
    }
    let mut prev_lowercase = false;
    for c in original.chars() {
        if c.is_uppercase() && prev_lowercase {
            return true;
        }
        prev_lowercase = c.is_lowercase();
    }
    false
}

fn file_extension(lower: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "rs", "py", "js", "ts", "jsx", "tsx", "go", "c", "h", "cpp", "hpp", "java", "rb", "php",
        "swift", "kt", "toml", "yaml", "yml", "json", "xml", "html", "htm", "css", "sh", "sql",
        "md",
    ];
    match lower.rsplit_once('.') {
        Some((_, ext)) => EXTENSIONS.contains(&ext),
        None => false,
    }
}

/// Domain-like token: a bare host (`docs.rs`), a URL, or a `site:` target.
fn is_domain_like(lower_token: &str) -> bool {
    let bare = lower_token.strip_prefix("site:").unwrap_or(lower_token);
    static DOMAIN_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[a-z0-9][a-z0-9_-]*(\.[a-z0-9_-]+)+$").expect("valid domain regex")
    });
    lower_token.contains("://") || lower_token.starts_with("www.") || DOMAIN_RE.is_match(bare)
}

/// Entity-like token: a capitalized word (proper noun), a number, a domain,
/// or a code identifier.
fn is_entity_token(original: &str, lower: &str) -> bool {
    if let Some(first) = original.chars().next() {
        if first.is_ascii_uppercase() && original.chars().count() > 1 {
            return true;
        }
    }
    if !lower.is_empty() && lower.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    is_domain_like(lower) || is_code_token(original, lower)
}

/// Importance of one term in 0.0..=1.0 plus whether it is entity-like.
fn term_weight(original: &str, lower: &str) -> (f64, bool) {
    if is_stopword(lower) {
        return (0.1, false);
    }
    let mut weight = 0.5f64;
    if is_code_token(original, lower) {
        weight += 0.2;
    }
    let entity = is_entity_token(original, lower);
    if entity {
        weight += 0.25;
    }
    let chars = lower.chars().count();
    if lower.chars().any(is_cjk) {
        if chars >= 2 {
            weight += 0.1;
        }
    } else if chars >= 4 {
        weight += 0.05;
    } else if chars == 1 {
        weight -= 0.2;
    }
    (weight.clamp(0.0, 1.0), entity)
}

/// Explicit Gregorian years (1900..=2100) and relative years resolved against
/// the clock; recency words; otherwise no freshness requirement.
/// Every standalone 4-digit run in 1900..=2100 ("2026", "2026年"), ignoring
/// digit runs glued to other digits ("covid19", "12026").
fn explicit_years(text: &str) -> Vec<u16> {
    let mut years = Vec::new();
    let mut run = String::new();
    let flush = |run: &mut String, years: &mut Vec<u16>| {
        if run.len() == 4 {
            if let Ok(year) = run.parse::<u32>() {
                if (1900..=2100).contains(&year) {
                    years.push(year as u16);
                }
            }
        }
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else {
            flush(&mut run, &mut years);
        }
    }
    flush(&mut run, &mut years);
    years
}

fn detect_freshness(lower: &str, lower_tokens: &[String]) -> Freshness {
    let current_year = chrono::Datelike::year(&chrono::Utc::now()) as u16;
    let mut years = explicit_years(lower);
    const THIS_YEAR: &[&str] = &["this year", "今年", "올해"];
    const LAST_YEAR: &[&str] = &["last year", "昨年", "작년"];
    const NEXT_YEAR: &[&str] = &["next year", "来年", "내년"];
    if THIS_YEAR.iter().any(|p| lower.contains(p)) {
        years.push(current_year);
    }
    if LAST_YEAR.iter().any(|p| lower.contains(p)) {
        years.push(current_year.saturating_sub(1));
    }
    if NEXT_YEAR.iter().any(|p| lower.contains(p)) {
        years.push(current_year.saturating_add(1));
    }
    // Several years ("2024 vs 2026"): the largest one is the freshest floor.
    if let Some(year) = years.iter().max() {
        return Freshness::Year(*year);
    }
    const RECENT_TOKENS: &[&str] = &[
        "latest",
        "recent",
        "recently",
        "today",
        "tonight",
        "breaking",
        "now",
        "current",
        "currently",
    ];
    const RECENT_PHRASES: &[&str] = &[
        "this week",
        "this month",
        "just now",
        "right now",
        "今週",
        "今月",
        "最近",
        "新着",
        "最新",
        "現在",
        "今日",
        "昨日",
        "이번 주",
        "최근",
        "속보",
        "오늘",
        "어제",
    ];
    if lower_tokens
        .iter()
        .any(|token| RECENT_TOKENS.contains(&token.as_str()))
        || RECENT_PHRASES.iter().any(|p| lower.contains(p))
    {
        return Freshness::Recent;
    }
    Freshness::Any
}

/// Score each intent from lexical signals and pick the winner; ties resolve in
/// the declaration order below, informational is the zero-score default.
fn classify_intent(
    lower: &str,
    lower_tokens: &[String],
    has_code: bool,
    freshness: Freshness,
) -> SearchIntent {
    const NEWS_TOKENS: &[&str] = &[
        "news",
        "breaking",
        "headline",
        "headlines",
        "bulletin",
        "press",
    ];
    const NEWS_SUBSTRINGS: &[&str] = &["ニュース", "速報", "報道", "뉴스", "속보"];
    const CODE_TOKENS_EN: &[&str] = &[
        "error",
        "errors",
        "exception",
        "exceptions",
        "traceback",
        "bug",
        "bugs",
        "fix",
        "fixes",
        "patch",
        "debug",
        "debugging",
        "compile",
        "compiler",
        "compiling",
        "implementation",
        "implement",
        "source",
        "code",
        "api",
        "sdk",
        "crate",
        "library",
        "module",
        "function",
        "method",
        "panic",
        "segfault",
        "crash",
        "syntax",
        "lint",
    ];
    const CODE_SUBSTRINGS_JA_KO: &[&str] = &[
        "エラー",
        "例外",
        "バグ",
        "コンパイル",
        "トレースバック",
        "ソースコード",
        "コード",
        "実装",
        "関数",
        "クラス",
        "버그",
        "에러",
        "코드",
        "구현",
        "예외",
        "컴파일",
        "함수",
    ];
    const QUESTION_STARTERS: &[&str] = &[
        "what",
        "why",
        "how",
        "who",
        "whom",
        "whose",
        "when",
        "where",
        "which",
        "define",
        "explain",
        "meaning",
        "difference",
    ];
    const QUESTION_SUBSTRINGS: &[&str] = &[
        "とは",
        "って何",
        "ってなに",
        "何ですか",
        "무엇인가",
        "뭐야",
        "정의",
        "meaning of",
        "difference between",
    ];
    const NAV_TOKENS: &[&str] = &[
        "login",
        "homepage",
        "website",
        "official",
        "download",
        "ダウンロード",
        "公式サイト",
        "ホームページ",
        "ログイン",
        "로그인",
        "다운로드",
    ];

    let token_in = |list: &[&str]| lower_tokens.iter().any(|t| list.contains(&t.as_str()));
    let contains = |list: &[&str]| list.iter().any(|p| lower.contains(p));

    let mut news = 0u32;
    if token_in(NEWS_TOKENS) || contains(NEWS_SUBSTRINGS) {
        news += 2;
    }
    // Recency words alone nudge towards news ("latest rust release").
    if freshness == Freshness::Recent {
        news += 1;
    }

    let mut code = 0u32;
    // Count English code words (capped): "fix a borrow error" beats a lone "how".
    let code_hits = lower_tokens
        .iter()
        .filter(|t| CODE_TOKENS_EN.contains(&t.as_str()))
        .count();
    code += 2 * code_hits.min(2) as u32;
    if contains(CODE_SUBSTRINGS_JA_KO) {
        code += 2;
    }
    if has_code {
        code += 2;
    }

    let mut factual = 0u32;
    if lower_tokens
        .first()
        .is_some_and(|t| QUESTION_STARTERS.contains(&t.as_str()))
    {
        factual += 3;
    }
    if lower.contains('?') || lower.contains('？') {
        factual += 1;
    }
    if contains(QUESTION_SUBSTRINGS) {
        factual += 3;
    }

    let mut navigational = 0u32;
    if lower_tokens.iter().any(|t| is_domain_like(t)) {
        navigational += 2;
    }
    if token_in(NAV_TOKENS) {
        navigational += 2;
    }
    if lower_tokens.first().is_some_and(|t| t.starts_with("site:")) {
        navigational += 2;
    }

    let scored = [
        (SearchIntent::News, news),
        (SearchIntent::CodeTechnical, code),
        (SearchIntent::Factual, factual),
        (SearchIntent::Navigational, navigational),
    ];
    let mut best = SearchIntent::Informational;
    let mut best_score = 0u32;
    for (intent, score) in scored {
        if score > best_score {
            best = intent;
            best_score = score;
        }
    }
    best
}

/// The language a query's script implies: Japanese kana/CJK, Korean hangul,
/// or English for everything else. Used when neither the request nor the UI
/// chose a language.
pub(crate) fn query_language(query: &str) -> &'static str {
    if query.chars().any(|c| {
        matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff)
    }) {
        "ja"
    } else if query.chars().any(|c| {
        matches!(
            c as u32,
            0x1100..=0x11ff | 0x3130..=0x318f | 0xa960..=0xa97f | 0xac00..=0xd7af | 0xd7b0..=0xd7ff
        )
    }) {
        "ko"
    } else {
        "en"
    }
}

/// A request language value normalised like a `:lang` code, or `None`
/// when the value is not a language code (and not `auto` or `all`; upstream
/// accepts `all` as "every language").
fn language_code_value(value: &str) -> Option<String> {
    let lowered = value.trim().to_lowercase().replace('_', "-");
    if lowered == "auto" || lowered == "all" {
        return Some(lowered);
    }
    let normalized = normalise_locale(&lowered);
    if locales::LOCALES
        .iter()
        .any(|locale| locale.id.eq_ignore_ascii_case(&normalized))
    {
        return Some(normalized);
    }
    None
}

fn normalise_locale(value: &str) -> String {
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() == 2 {
        format!("{}-{}", parts[0].to_lowercase(), parts[1].to_uppercase())
    } else {
        value.to_lowercase()
    }
}

fn is_language_code(value: &str) -> bool {
    let mut parts = value.split('-');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(language), None, None) => {
            (2..=3).contains(&language.len()) && language.chars().all(|c| c.is_ascii_alphabetic())
        }
        (Some(language), Some(region), None) => {
            (2..=3).contains(&language.len())
                && language.chars().all(|c| c.is_ascii_alphabetic())
                && (2..=4).contains(&region.len())
                && region.chars().all(|c| c.is_ascii_alphabetic())
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_index_bangs_are_explicit_sources_without_remote_engines() {
        for source in ["local_index", "wikipedia_index"] {
            let query = super::Query::parse(
                &format!("!{source} rust ownership"),
                &crate::engine::EngineRegistry::default(),
                &[],
            );
            assert!(query.specific);
            assert_eq!(query.engine_ref_names(), [source]);
            assert_eq!(query.query_text(), "rust ownership");
        }
    }

    #[test]
    fn a_japanese_query_searches_in_japanese_unless_a_locale_was_asked_for() {
        let mut query = Query::parse("気象庁 天気予報", &registry(), &[]);
        query.locale = "en".into();
        query.follow_query_script(false);
        assert_eq!(query.locale, "ja");

        let mut query = Query::parse("weather forecast", &registry(), &[]);
        query.locale = "en".into();
        query.follow_query_script(false);
        assert_eq!(query.locale, "en");

        let mut query = Query::parse("気象庁", &registry(), &[]);
        query.locale = "en-US".into();
        query.follow_query_script(true);
        assert_eq!(query.locale, "en-US");
    }

    #[test]
    fn a_korean_query_searches_in_korean() {
        let mut query = Query::parse("서울 날씨 예보", &registry(), &[]);
        query.locale = "en".into();
        query.follow_query_script(false);
        assert_eq!(query.locale, "ko");
        assert_eq!(query.engine_language(), "ko");

        // Hangul jamo and compatibility jamo count too, not only syllables.
        assert_eq!(query_language("한글"), "ko");
        assert_eq!(query_language("한국어"), "ko");
        assert_eq!(query_language("rust async"), "en");
        assert_eq!(query_language("気象庁"), "ja");
    }

    use super::*;
    use crate::engine::EngineRegistry;
    use crate::settings::Settings;

    fn registry() -> EngineRegistry {
        EngineRegistry::from_settings(&Settings::defaults()).expect("default registry")
    }

    #[test]
    fn plain_query_has_no_special_parts() {
        let query = Query::parse("rust async runtime", &registry(), &[]);
        assert_eq!(query.query_text(), "rust async runtime");
        assert!(query.query_parts.is_empty());
        assert!(!query.specific);
        assert_eq!(query.full_query(), "rust async runtime");
    }

    #[test]
    fn engine_bang_selects_engine() {
        let query = Query::parse("!wikipedia rust", &registry(), &[]);
        assert_eq!(query.query_text(), "rust");
        assert_eq!(query.engine_ref_names(), vec!["wikipedia".to_string()]);
        assert!(query.specific);
    }

    #[test]
    fn shortcut_bang_selects_engine() {
        let query = Query::parse("!wp async rust", &registry(), &[]);
        assert_eq!(query.engine_ref_names(), vec!["wikipedia".to_string()]);
    }

    #[test]
    fn category_bang_expands_to_engines() {
        let query = Query::parse("!images cats", &registry(), &[]);
        assert!(query.engine_refs.len() > 1);
        assert!(
            query
                .engine_refs
                .iter()
                .all(|reference| reference.category.as_deref() == Some("images"))
        );
        assert_eq!(query.selected_categories(), vec!["images".to_string()]);
    }

    #[test]
    fn disabled_engines_are_skipped_in_category_bangs() {
        let disabled = vec!["bing images".to_string()];
        let query = Query::parse("!images cats", &registry(), &disabled);
        assert!(
            !query
                .engine_ref_names()
                .contains(&"bing images".to_string())
        );
    }

    #[test]
    fn language_bang_accepts_code_and_name() {
        let query = Query::parse(":ja 猫", &registry(), &[]);
        assert_eq!(query.languages, vec!["ja".to_string()]);
        // A language name matches the language and its region variant, exactly
        // like upstream's LanguageParser.
        let query = Query::parse(":japanese 猫", &registry(), &[]);
        assert_eq!(query.languages[0], "ja");
        assert!(query.languages.contains(&"ja-JP".to_string()));
        let query = Query::parse(":en-us test", &registry(), &[]);
        assert_eq!(query.languages, vec!["en-US".to_string()]);
    }

    #[test]
    fn language_parameter_sets_the_engine_language() {
        let mut query = Query::parse("rust async", &registry(), &[]);
        query.apply_language_param("fr").expect("valid code");
        assert_eq!(query.languages, vec!["fr".to_string()]);
        assert_eq!(query.engine_language(), "fr");
    }

    #[test]
    fn language_all_means_every_language() {
        let mut query = Query::parse("rust", &EngineRegistry::default(), &[]);
        assert!(query.apply_language_param("all").is_ok());
        assert_eq!(query.languages, vec!["all".to_string()]);
        // Where one language is needed, it follows the query like "auto".
        assert_eq!(query.engine_language(), "en");
        let mut japanese = Query::parse("富士山", &EngineRegistry::default(), &[]);
        japanese.apply_language_param("ALL").unwrap();
        assert_eq!(japanese.engine_language(), "ja");
        assert!(query.apply_language_param("nonsense").is_ok()); // already chosen
        let mut fresh = Query::parse("rust", &EngineRegistry::default(), &[]);
        assert!(fresh.apply_language_param("nonsense").is_err());
    }

    #[test]
    fn language_parameter_is_normalised() {
        let mut query = Query::parse("rust", &registry(), &[]);
        query.apply_language_param("en-us").expect("valid code");
        assert_eq!(query.languages, vec!["en-US".to_string()]);
        let mut query = Query::parse("rust", &registry(), &[]);
        query.apply_language_param(" auto ").expect("auto is valid");
        assert_eq!(query.languages, vec!["auto".to_string()]);
    }

    #[test]
    fn auto_language_keeps_query_detection_and_overrides_preferences() {
        let mut query = Query::parse("日本語のエラー", &registry(), &[]);
        query.locale = "en".into();
        query.apply_language_param("auto").unwrap();
        query.apply_language_preference("fr");
        assert_eq!(query.engine_language(), "ja");
        let mut query = Query::parse(":auto 日本語", &registry(), &[]);
        query.locale = "en".into();
        assert_eq!(query.engine_language(), "ja");
    }

    #[test]
    fn language_bang_wins_over_the_parameter() {
        let mut query = Query::parse(":ja 猫", &registry(), &[]);
        query
            .apply_language_param("fr")
            .expect("bang wins, no error");
        assert_eq!(query.languages, vec!["ja".to_string()]);
    }

    #[test]
    fn invalid_language_parameter_is_rejected() {
        let mut query = Query::parse("rust", &registry(), &[]);
        assert!(query.apply_language_param("not-a-language").is_err());
        assert!(query.apply_language_param("xyz").is_err());
        assert!(query.apply_language_param("zz-ZZ").is_err());
        assert!(query.languages.is_empty());
        // An empty parameter counts as absent.
        query.apply_language_param("").expect("empty is ignored");
        assert!(query.languages.is_empty());
    }

    #[test]
    fn language_preference_is_the_last_resort() {
        let mut query = Query::parse("rust", &registry(), &[]);
        query.apply_language_preference("ja");
        assert_eq!(query.languages, vec!["ja".to_string()]);
        // A bang already chose: the preference changes nothing.
        let mut query = Query::parse(":fr chat", &registry(), &[]);
        query.apply_language_preference("ja");
        assert_eq!(query.languages, vec!["fr".to_string()]);
        // `auto` and junk never enter the language list.
        let mut query = Query::parse("rust", &registry(), &[]);
        query.apply_language_preference("auto");
        query.apply_language_preference("not-a-language");
        assert!(query.languages.is_empty());
    }

    #[test]
    fn time_ranges_are_convertible() {
        assert_eq!(TimeRange::seconds(Some(TimeRange::Day)), Some(86_400));
        assert_eq!(TimeRange::seconds(None), None);
        let since = TimeRange::since(Some(TimeRange::Week)).expect("a date");
        assert!(since < chrono::Utc::now());
        assert!((chrono::Utc::now() - since).num_days() >= 6);
    }

    #[test]
    fn timeout_bang_uses_seconds_below_100() {
        let query = Query::parse("rust <3", &registry(), &[]);
        assert_eq!(query.timeout_limit, Some(3.0));
        let query = Query::parse("rust <850", &registry(), &[]);
        assert_eq!(query.timeout_limit, Some(0.85));
    }

    #[test]
    fn double_bang_redirects_to_first_result() {
        let query = Query::parse("!! rust", &registry(), &[]);
        assert!(query.redirect_to_first_result);
    }

    #[test]
    fn external_bang_is_recognised() {
        let query = Query::parse("!!w cats", &registry(), &[]);
        assert_eq!(query.external_bang.as_deref(), Some("w"));
    }

    #[test]
    fn autocomplete_lists_bangs_and_languages() {
        let query = Query::parse("!wikip", &registry(), &[]);
        assert!(query.autocomplete_list.contains(&"!wikipedia".to_string()));
        // ":jap" is a valid language code, so it is parsed instead of being
        // autocompleted; ":engl" is not.
        let query = Query::parse(":engl", &registry(), &[]);
        assert!(query.autocomplete_list.contains(&":english".to_string()));
    }

    #[test]
    fn unknown_bang_stays_a_search_term() {
        let query = Query::parse("!nosuchengine rust", &registry(), &[]);
        assert!(query.engine_refs.is_empty());
        assert_eq!(query.query_text(), "!nosuchengine rust");
    }

    // ----- query understanding (roadmap 5.2) -----

    fn understand(text: &str) -> QueryUnderstanding {
        QueryUnderstanding::analyze(text)
    }

    #[test]
    fn multilingual_concepts_are_bounded_and_do_not_rewrite_literals() {
        for text in [
            "AI",
            "Artificial intelligence",
            "人工知能とは？",
            "인공지능은",
        ] {
            let query = understand(text);
            assert_eq!(query.ranking_hints().aliases, [CONCEPTS[0]]);
            assert_eq!(query.normalized, text);
        }
        for text in [
            "email html",
            r#""artificial intelligence""#,
            "「人工知能」",
            "install -configuration",
            "docs NOT install",
            "docs OR install",
            "site:docs.example install",
            "!wiki AI",
            "AI::install()",
            "install_config",
        ] {
            assert_eq!(
                understand(text).ranking_hints(),
                RankingHints::default(),
                "{text}"
            );
        }
        let query = understand("AI ai ML llm GPU CPU installation");
        assert_eq!(query.ranking_hints().aliases, &CONCEPTS[..4]);
        assert_eq!(query.ranking_hints(), query.ranking_hints());
        assert_eq!(
            understand(&"ai ".repeat(200)).ranking_hints(),
            RankingHints::default()
        );
    }

    #[test]
    fn decomposition_requires_distinct_questions_and_drops_shared_subjects() {
        for (text, left, right) in [
            (
                "How to install Rust and how to update Rust?",
                "install",
                "update",
            ),
            (
                "What is latency? What is bandwidth?",
                "latency",
                "bandwidth",
            ),
            ("価格は？発売日は？", "価格", "発売日"),
            ("가격은? 출시일은?", "가격", "출시일"),
        ] {
            assert_eq!(
                understand(text).ranking_hints().questions,
                [vec![left], vec![right]],
                "{text}"
            );
        }
        for text in [
            "rock and roll",
            "How to buy bread and butter?",
            "What is Rust and why?",
            "What is latency? What is latency?",
            "https://example.org/?x=y",
            r#""What is latency? What is bandwidth?""#,
            "What is Rust? -what is cargo?",
            "価格と発売日は？",
            "What one? What two? What three? What four? What five?",
        ] {
            assert!(
                understand(text).ranking_hints().questions.is_empty(),
                "{text}"
            );
        }
    }

    fn weight_of(understanding: &QueryUnderstanding, term: &str) -> f64 {
        understanding
            .terms
            .iter()
            .find(|t| t.text == term)
            .unwrap_or_else(|| panic!("term {term} missing"))
            .weight
    }

    #[test]
    fn intent_defaults_to_informational() {
        let u = understand("rust async runtime");
        assert_eq!(u.intent, SearchIntent::Informational);
        assert_eq!(u.intent.as_str(), "informational");
        assert_eq!(u.language, "en");
    }

    #[test]
    fn intent_navigational_for_domains_and_site_words() {
        assert_eq!(understand("example.com").intent, SearchIntent::Navigational);
        assert_eq!(
            understand("www.rust-lang.org").intent,
            SearchIntent::Navigational
        );
        assert_eq!(
            understand("github ログイン").intent,
            SearchIntent::Navigational
        );
        assert_eq!(
            understand("site:doc.rust-lang.org async traits").intent,
            SearchIntent::Navigational
        );
    }

    #[test]
    fn intent_factual_for_questions() {
        assert_eq!(
            understand("what is ownership in rust").intent,
            SearchIntent::Factual
        );
        assert_eq!(understand("富士山とは").intent, SearchIntent::Factual);
        assert_eq!(
            understand("2026年に何があった？").intent,
            SearchIntent::Factual
        );
        assert_eq!(
            understand("price of bitcoin?").intent,
            SearchIntent::Factual
        );
    }

    #[test]
    fn intent_code_technical_for_code_signals() {
        assert_eq!(
            understand("rust コンパイルエラー の 直し方").intent,
            SearchIntent::CodeTechnical
        );
        assert_eq!(
            understand("tokio::runtime panics on drop").intent,
            SearchIntent::CodeTechnical
        );
        assert_eq!(
            understand("parseJson is not a function").intent,
            SearchIntent::CodeTechnical
        );
        // A how-to question with code words stays technical, not factual.
        assert_eq!(
            understand("how to fix a borrow error in rust").intent,
            SearchIntent::CodeTechnical
        );
        assert_eq!(
            understand("main.rs does not compile").intent,
            SearchIntent::CodeTechnical
        );
    }

    #[test]
    fn intent_news_for_news_and_recency_signals() {
        assert_eq!(
            understand("breaking news about rust").intent,
            SearchIntent::News
        );
        assert_eq!(understand("最新ニュース").intent, SearchIntent::News);
        // No news word, but a recency word nudges towards news.
        assert_eq!(understand("latest rust release").intent, SearchIntent::News);
        assert_eq!(understand("오늘 속보").intent, SearchIntent::News);
    }

    #[test]
    fn ambiguous_new_does_not_imply_recency() {
        for text in ["new york hotels", "New Zealand flights"] {
            let u = understand(text);
            assert_eq!(u.freshness, Freshness::Any);
            assert_eq!(u.intent, SearchIntent::Informational);
        }
        assert_eq!(
            understand("new york hotels today").freshness,
            Freshness::Recent
        );
    }

    #[test]
    fn freshness_any_without_signals() {
        let u = understand("rust async runtime");
        assert_eq!(u.freshness, Freshness::Any);
        assert!(!u.freshness.is_time_sensitive());
        assert_eq!(u.freshness.min_year(), None);
        assert_eq!(u.freshness.suggested_time_range(), None);
    }

    #[test]
    fn freshness_explicit_year_wins_and_uses_the_largest() {
        let u = understand("rust 2026");
        assert_eq!(u.freshness, Freshness::Year(2026));
        assert_eq!(u.freshness.min_year(), Some(2026));
        assert!(u.freshness.is_time_sensitive());
        // An explicit year has no fixed window; filtering stays engine-side.
        assert_eq!(u.freshness.suggested_time_range(), None);
        assert_eq!(
            understand("2024年と2026年の比較").freshness,
            Freshness::Year(2026)
        );
        // Years inside words are not years.
        assert_eq!(understand("covid19 pandemic").freshness, Freshness::Any);
    }

    #[test]
    fn freshness_recency_words_in_three_languages() {
        for text in [
            "latest rust release",
            "rust today",
            "recently published papers",
            "今日の天気",
            "最新情報",
            "이번 주 소식",
        ] {
            assert_eq!(
                understand(text).freshness,
                Freshness::Recent,
                "text: {text}"
            );
        }
        let u = understand("latest news");
        assert_eq!(u.freshness.suggested_time_range(), Some(TimeRange::Week));
        assert!(u.freshness.is_time_sensitive());
        assert_eq!(u.freshness.min_year(), None);
    }

    #[test]
    fn freshness_relative_years_resolve_against_the_clock() {
        let year = chrono::Datelike::year(&chrono::Utc::now()) as u16;
        assert_eq!(
            understand("this year in rust").freshness,
            Freshness::Year(year)
        );
        assert_eq!(
            understand("last year in review").freshness,
            Freshness::Year(year - 1)
        );
        assert_eq!(understand("今年の出来事").freshness, Freshness::Year(year));
        assert_eq!(understand("작년 회고").freshness, Freshness::Year(year - 1));
    }

    #[test]
    fn normalization_collapses_whitespace_and_terms_are_lowercased() {
        let u = understand("  Rust   Async\tRuntime  ");
        assert_eq!(u.normalized, "Rust Async Runtime");
        let texts: Vec<&str> = u.terms.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["rust", "async", "runtime"]);
    }

    #[test]
    fn stopwords_rank_below_content_terms() {
        let u = understand("the what of rust");
        assert!((weight_of(&u, "the") - 0.1).abs() < 1e-9);
        assert!(weight_of(&u, "the") < weight_of(&u, "rust"));
        assert!(weight_of(&u, "what") < weight_of(&u, "rust"));
        assert!(!u.terms.iter().any(|t| t.is_entity && t.text == "the"));
    }

    #[test]
    fn quoted_code_preserves_intent_and_entity_order() {
        let u = understand(r#"Tokio "std::io" example.com "Tokio""#);
        assert_eq!(u.intent, SearchIntent::CodeTechnical);
        assert_eq!(u.entities, ["tokio", "std::io", "example.com"]);
        assert_eq!(
            u.terms.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
            ["tokio", "std::io", "example.com", "tokio"]
        );
        assert_eq!(
            understand(r#""parseJson()""#).intent,
            SearchIntent::CodeTechnical
        );
    }

    #[test]
    fn quoted_phrases_are_top_weight_entities() {
        let u = understand("rust \"borrow checker\" rules");
        let phrase = u
            .terms
            .iter()
            .find(|t| t.text == "borrow checker")
            .expect("phrase term");
        assert!(phrase.is_entity);
        assert!((phrase.weight - 0.9).abs() < 1e-9);
        assert!(u.entities.contains(&"borrow checker".to_string()));
        // An unterminated quote stays ordinary text.
        let u = understand("rust \"borrow checker");
        assert!(!u.entities.contains(&"borrow checker".to_string()));
    }

    #[test]
    fn entity_like_tokens_are_extracted_in_order() {
        let u = understand("Tokio parse_json example.com 404 released");
        assert_eq!(u.entities, ["tokio", "parse_json", "example.com", "404"]);
        assert!(weight_of(&u, "tokio") > weight_of(&u, "released"));
        assert!(weight_of(&u, "parse_json") > weight_of(&u, "released"));
        assert!(weight_of(&u, "404") > weight_of(&u, "released"));
        assert!(u.terms.iter().all(|t| (0.0..=1.0).contains(&t.weight)));
    }

    #[test]
    fn cjk_terms_get_a_bonus_and_the_script_language_is_detected() {
        let u = understand("気象庁 の 天気予報");
        assert_eq!(u.language, "ja");
        assert!(weight_of(&u, "天気予報") > weight_of(&u, "の"));
        assert_eq!(understand("서울 날씨 예보").language, "ko");
        assert_eq!(understand("rust async").language, "en");
    }

    #[test]
    fn important_terms_are_sorted_by_weight_descending() {
        let u = understand("the rust \"tokio runtime\" error");
        let top = u.important_terms(0.5);
        assert_eq!(top[0], "tokio runtime");
        assert!(top.contains(&"error"));
        assert!(top.contains(&"rust"));
        assert!(!top.contains(&"the"));
    }

    #[test]
    fn understanding_ignores_bangs_languages_and_timeouts() {
        let query = Query::parse("!wikipedia :ja rust エラー <3", &registry(), &[]);
        // Existing parsing is untouched.
        assert_eq!(query.query_text(), "rust エラー");
        assert_eq!(query.languages, vec!["ja".to_string()]);
        assert_eq!(query.timeout_limit, Some(3.0));
        assert_eq!(query.engine_ref_names(), vec!["wikipedia".to_string()]);
        // The understanding only ever sees the search terms.
        let u = query.understanding();
        assert_eq!(u.normalized, "rust エラー");
        assert_eq!(u.intent, SearchIntent::CodeTechnical);
        assert_eq!(u.language, "ja");
        let texts: Vec<&str> = u.terms.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["rust", "エラー"]);

        let query = Query::parse("!!w cats", &registry(), &[]);
        assert_eq!(query.understanding().normalized, "cats");
        let query = Query::parse("!nosuchengine rust", &registry(), &[]);
        assert_eq!(query.understanding().normalized, "!nosuchengine rust");
        let query = Query::parse("rust async", &registry(), &[]).with_query("tokio");
        assert_eq!(query.understanding().normalized, "tokio");
    }

    #[test]
    fn understanding_of_an_empty_query_is_inert() {
        let query = Query::parse("", &EngineRegistry::default(), &[]);
        let u = query.understanding();
        assert_eq!(u.normalized, "");
        assert!(u.terms.is_empty());
        assert!(u.entities.is_empty());
        assert_eq!(u.intent, SearchIntent::Informational);
        assert_eq!(u.freshness, Freshness::Any);
        assert_eq!(u.language, "en");
    }
}
