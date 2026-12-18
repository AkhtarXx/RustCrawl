//! Paired offline release measurement through the production staged search path.
use std::sync::{Arc, Mutex};

use rustxng::categories::{CODE, GENERAL, NEWS, SCIENCE};
use rustxng::engine::{
    Engine, EngineDefaults, EngineError, EngineItem, EngineMeta, EngineRequest, EngineResponse,
};
use rustxng::results::SearchResult;
use rustxng::settings::{EngineConfig, SearchStrategy};
use rustxng::{EngineRegistry, Query, SearchRequest, Searcher, Settings};

// Each group has one gold source per category and one query per language.
// Gold labels describe the fixture's coverage and never consult the classifier.
const GROUPS: [(&str, [(&str, &str); 3]); 3] = [
    (
        "neutral",
        [
            ("rust ownership", CODE),
            ("選挙結果", NEWS),
            ("달의 위상", SCIENCE),
        ],
    ),
    (
        "matching",
        [
            ("コンパイルエラー", CODE),
            ("오늘 속보", NEWS),
            ("what is gravity", SCIENCE),
        ],
    ),
    (
        "misleading",
        [
            ("latest rust release", CODE),
            ("이번 선거 결과는 뭐야", NEWS),
            ("遺伝コード", SCIENCE),
        ],
    ),
];

const ORDERS: [[&str; 3]; 6] = [
    [CODE, NEWS, SCIENCE],
    [CODE, SCIENCE, NEWS],
    [NEWS, CODE, SCIENCE],
    [NEWS, SCIENCE, CODE],
    [SCIENCE, CODE, NEWS],
    [SCIENCE, NEWS, CODE],
];

struct Source {
    meta: EngineMeta,
    calls: Arc<Mutex<Vec<String>>>,
    has_result: bool,
}

impl Engine for Source {
    fn meta(&self) -> &EngineMeta {
        &self.meta
    }
    fn is_offline(&self) -> bool {
        true
    }

    fn search_offline(&self, query: &Query, _: u32) -> Result<Vec<EngineItem>, EngineError> {
        self.calls.lock().unwrap().push(self.meta.name.clone());
        if !self.has_result {
            return Ok(vec![]);
        }
        Ok(vec![EngineItem::Result(SearchResult::new(
            format!("https://{}.invalid/item", self.meta.name),
            query.query_text(),
        ))])
    }

    fn build_request(&self, _: &Query, _: u32) -> Result<EngineRequest, EngineError> {
        unreachable!("offline engines only")
    }

    fn parse(&self, _: &EngineResponse, _: &Query) -> Result<Vec<EngineItem>, EngineError> {
        unreachable!("offline engines only")
    }
}

async fn trial(text: &str, gold: &str, order: [&str; 3], dense: bool) -> (usize, bool) {
    let mut settings = Settings::defaults();
    settings.engines.clear();
    settings.server.secret_key = "test".into();
    settings.search.local_index_path.clear();
    settings.search.wikipedia_index_path.clear();
    settings.search.official_sites = false;
    settings.search.site_scoped_retry = false;
    settings.search.staged_tier = 1;
    settings.search.staged_min_results = 1;
    let mut searcher = Searcher::new(settings).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut registry = EngineRegistry::default();
    for name in order {
        let config = EngineConfig::new(name, name, name, &[GENERAL, name]);
        registry.push(Arc::new(Source {
            meta: EngineMeta::from_config(&config, EngineDefaults::default()),
            calls: calls.clone(),
            has_result: dense || name == gold,
        }));
    }
    searcher.registry = Arc::new(registry);
    let mut request = SearchRequest::new(Query::parse(text, &searcher.registry, &[]));
    request.strategy = SearchStrategy::Staged;
    assert_eq!(searcher.select_engines(&request).len(), 3);
    let response = searcher.search(request).await;
    let calls = calls.lock().unwrap();
    assert!(
        response.unresponsive_engines.is_empty(),
        "{text}: {calls:?}"
    );
    assert_eq!(response.results.len(), 1, "{text}: {calls:?}");
    assert!((1..=3).contains(&calls.len()));
    for (i, name) in calls.iter().enumerate() {
        assert!(!calls[..i].contains(name));
    }
    let top = &response.results[0].url;
    assert_eq!(
        top,
        &format!("https://{}.invalid/item", calls.last().unwrap())
    );
    (calls.len(), *top == format!("https://{gold}.invalid/item"))
}

#[tokio::test]
async fn routing_efficiency() {
    for (group, cases) in GROUPS {
        let mut sparse_calls = 0;
        let mut dense_calls = 0;
        let mut sparse_hits = 0;
        let mut dense_hits = 0;
        for (text, gold) in cases {
            for order in ORDERS {
                let (calls, hit) = trial(text, gold, order, false).await;
                let (busy_calls, busy_hit) = trial(text, gold, order, true).await;
                assert!(hit);
                assert_eq!(busy_calls, 1);
                assert_eq!(busy_hit, calls == 1, "{text}: {order:?}");
                sparse_calls += calls;
                dense_calls += busy_calls;
                sparse_hits += usize::from(hit);
                dense_hits += usize::from(busy_hit);
            }
        }
        let n = cases.len() * ORDERS.len();
        println!(
            "{group} n={n} sparse requests={sparse_calls} hits@1={sparse_hits} dense requests={dense_calls} hits@1={dense_hits}"
        );
        if group == "neutral" {
            assert_eq!((sparse_calls, dense_hits), (2 * n, n / 3));
        }
    }
}
