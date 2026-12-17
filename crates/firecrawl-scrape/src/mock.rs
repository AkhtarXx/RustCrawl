//! The mock recording/playback system, ported from
//! `apps/api/src/scraper/scrapeURL/lib/mock.ts` (`MockState`, `loadMock`,
//! `saveMock` and the `mockRequestSchema` fixture shape) plus the fetch
//! engine's playback branch in
//! `apps/api/src/scraper/scrapeURL/engines/fetch/index.ts`.
//!
//! The original loads mocks from `__tests__/snips/mocks` and saves
//! recordings into `scrapeURL/mocks`, both relative to the source tree; this
//! port keeps both sides under one `mocks/` directory resolved relative to
//! the process working directory. Recordings are single `{time, options,
//! result}` objects (one file per save, like the original), while loadable
//! fixtures are arrays of those objects — the original's `loadMock` parses
//! the file as `mockRequestSchema.array()` exactly the same way.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// The mocks directory every default resolves against, relative to the
/// process working directory — the port's stand-in for the original's
/// `loadMocksDirPath`/`saveMocksDirPath`.
pub const MOCKS_DIR: &str = "mocks";

/// One recorded request/response pair, the `mockRequestSchema` entry shape
/// of the fixtures at `apps/api/src/__tests__/snips/mocks/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockedRequest {
  /// `Date.now()` when the request was recorded.
  pub time: i64,
  pub options: MockedRequestOptions,
  pub result: MockedResult,
}

/// The recorded request descriptor: `options: z.object({ url, method, ... })`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockedRequestOptions {
  pub url: String,
  pub method: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub body: Option<Value>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ignore_response: Option<bool>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ignore_failure: Option<bool>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub try_count: Option<i64>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub try_cooldown: Option<i64>,
}

/// The recorded response: `result: z.object({ url?, body, status, headers })`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockedResult {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub url: Option<String>,
  pub body: String,
  pub status: i64,
  pub headers: MockHeaders,
}

impl MockHeaders {
  /// The first `content-type` header value, matching the fetch engine's
  /// `response.headers.find(x => x[0].toLowerCase() === "content-type")`.
  pub fn content_type(&self) -> Option<String> {
    let pair = |(name, value): &(String, String)| {
      name
        .eq_ignore_ascii_case("content-type")
        .then(|| value.clone())
    };
    match self {
      Self::Pairs(pairs) => pairs.iter().find_map(pair),
      Self::Map(map) => map
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone()),
    }
  }
}

/// `headers: z.union([z.array(z.tuple([z.string(), z.string()])),
/// z.record(z.string(), z.string())])` — the fixtures use both forms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MockHeaders {
  Pairs(Vec<(String, String)>),
  Map(BTreeMap<String, String>),
}

/// Port of `MockState`: the loaded recordings plus the per-request-type
/// tracker that advances through repeated recordings of the same request.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MockState {
  pub requests: Vec<MockedRequest>,
  pub tracker: BTreeMap<String, usize>,
}

impl<'de> Deserialize<'de> for MockState {
  /// The fixture files are bare arrays of [`MockedRequest`] — `loadMock`'s
  /// `mockRequestSchema.array().parse(raw)` — so a state deserializes from
  /// that array with a fresh tracker.
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: serde::Deserializer<'de>,
  {
    Ok(Self {
      requests: Vec::<MockedRequest>::deserialize(deserializer)?,
      tracker: BTreeMap::new(),
    })
  }
}

/// `makeRequestTypeId` from the fetch engine: `url + ";" + method`.
pub fn make_request_type_id(url: &str, method: &str) -> String {
  format!("{url};{method}")
}

/// Port of `loadMock`: reads `{base_dir}/{name}.json`, parses it as the
/// fixture request array and returns a fresh-tracked [`MockState`]. Missing
/// files, rejected traversals and parse failures all return `None` — the
/// original logs a warning and returns `null`, leaving the scrape to run
/// live.
pub fn load_mock(name: &str, base_dir: &Path) -> Option<MockState> {
  // The original's `path.relative` guard ("directory moving"): a mock name
  // may point inside the mocks directory only.
  let scoped = Path::new(name);
  if scoped.is_absolute()
    || scoped
      .components()
      .any(|c| matches!(c, Component::ParentDir))
  {
    tracing::warn!(name, "Rejected mock file outside the mocks directory");
    return None;
  }
  let path = base_dir.join(format!("{name}.json"));
  let raw = match std::fs::read_to_string(&path) {
    Ok(raw) => raw,
    Err(error) => {
      tracing::warn!(name, %error, "Failed to load mock file!");
      return None;
    }
  };
  match serde_json::from_str::<MockState>(&raw) {
    Ok(state) => Some(state),
    Err(error) => {
      tracing::warn!(name, %error, "Failed to load mock file!");
      None
    }
  }
}

/// `config.FIRECRAWL_SAVE_MOCKS !== true`: recording is off unless the
/// environment variable is exactly `true`.
fn save_mocks_enabled() -> bool {
  matches!(std::env::var("FIRECRAWL_SAVE_MOCKS").as_deref(), Ok("true"))
}

/// Port of `saveMock`: appends one `{time, options, result}` recording to
/// `{MOCKS_DIR}/{time}-{uuid}.json`, creating the directory when needed, in
/// the original's 4-space `JSON.stringify(..., 4)` layout. No-op unless
/// `FIRECRAWL_SAVE_MOCKS` is exactly `true`.
pub fn save_mock(options: &Value, result: &Value) {
  if !save_mocks_enabled() {
    return;
  }
  let time = now_ms();
  let dir = Path::new(MOCKS_DIR);
  if let Err(error) = std::fs::create_dir_all(dir) {
    tracing::warn!(%error, "Failed to create the mocks directory");
    return;
  }
  let file_name = format!("{time}-{}.json", Uuid::new_v4());
  let path = dir.join(file_name);
  tracing::debug!(path = %path.display(), module = "scrapeURL:mock", "Saved mock file");
  let body = json!({ "time": time, "options": options, "result": result });
  if let Err(error) = write_json_indent4(&path, &body) {
    tracing::warn!(%error, "Failed to write the mock file");
  }
}

/// `Date.now()`.
fn now_ms() -> i64 {
  i64::try_from(
    SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map(|since| since.as_millis())
      .unwrap_or(0),
  )
  .unwrap_or(0)
}

/// `JSON.stringify(value, undefined, 4)`: serde's pretty printer indents
/// with two spaces, so the formatter is configured for four.
fn write_json_indent4(path: &Path, value: &Value) -> std::io::Result<()> {
  let mut buffer = Vec::new();
  let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
  let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, formatter);
  value
    .serialize(&mut serializer)
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
  let mut file = std::fs::File::create(path)?;
  file.write_all(&buffer)
}

/// The fetch engine's mock branch: among the recordings whose
/// `makeRequestTypeId` matches `request_id`, time-sorted, serve the one the
/// tracker points at and advance the tracker — repeated recordings of the
/// same request replay in recording order. Exhausted indexes answer the
/// original's error.
pub fn take_mock_response(state: &mut MockState, request_id: &str) -> Result<MockedResult, String> {
  let mut matching: Vec<&MockedRequest> = state
    .requests
    .iter()
    .filter(|request| {
      make_request_type_id(&request.options.url, &request.options.method) == request_id
    })
    .collect();
  matching.sort_by_key(|request| request.time);
  let next_i = state.tracker.get(request_id).copied().unwrap_or(0);
  state
    .tracker
    .insert(request_id.to_string(), next_i.saturating_add(1));
  match matching.get(next_i) {
    Some(request) => Ok(request.result.clone()),
    None => Err("Failed to mock request -- no mock targets found.".to_string()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A fresh per-test directory under the system temp dir, so no test
  /// touches the working directory or the network.
  fn temp_base(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("firecrawl-mock-{name}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).ok();
    dir
  }

  /// The fixture shape of `__tests__/snips/mocks/*.json`: an array of
  /// `{time, options, result}` entries, headers as pairs and as a record.
  const FIXTURE: &str = r#"[
    {
      "time": 1782145898999,
      "options": {
        "url": "http://firecrawl.com",
        "method": "HEAD",
        "ignoreResponse": true,
        "ignoreFailure": false,
        "tryCount": 1
      },
      "result": {
        "url": "https://www.firecrawl.dev/",
        "body": "",
        "status": 200,
        "headers": []
      }
    },
    {
      "time": 1782145899000,
      "options": {
        "url": "https://www.firecrawl.dev/sitemap.xml",
        "method": "GET",
        "ignoreResponse": false,
        "ignoreFailure": false,
        "tryCount": 1
      },
      "result": {
        "body": "<urlset></urlset>",
        "status": 200,
        "headers": { "content-type": "application/xml" }
      }
    }
  ]"#;

  #[test]
  fn load_mock_parses_the_fixture_shape() {
    let base = temp_base("load");
    std::fs::write(base.join("fixture.json"), FIXTURE).ok();
    let state = load_mock("fixture", &base);
    let state = match state {
      Some(state) => state,
      None => {
        let _ = std::fs::remove_dir_all(&base);
        panic!("fixture must load");
      }
    };
    assert_eq!(state.requests.len(), 2);
    assert!(state.tracker.is_empty());
    let first = state.requests.first();
    assert!(matches!(
      first,
      Some(request) if request.time == 1_782_145_898_999
        && request.options.method == "HEAD"
        && request.options.ignore_response == Some(true)
        && request.result.url.as_deref() == Some("https://www.firecrawl.dev/")
    ));
    let second = state.requests.get(1);
    assert!(matches!(
      second,
      Some(request) if request.result.url.is_none()
        && request.result.status == 200
    ));
    assert_eq!(
      second
        .and_then(|request| request.result.headers.content_type())
        .as_deref(),
      Some("application/xml")
    );
    let _ = std::fs::remove_dir_all(&base);
  }

  #[test]
  fn load_mock_returns_none_for_missing_and_invalid() {
    let base = temp_base("missing");
    assert!(load_mock("nope", &base).is_none());
    std::fs::write(base.join("bad.json"), "{ not json").ok();
    assert!(load_mock("bad", &base).is_none());
    // A name escaping the mocks directory is rejected ("directory moving").
    assert!(load_mock("../secrets", &base).is_none());
    assert!(load_mock(r"..\secrets", &base).is_none());
    let _ = std::fs::remove_dir_all(&base);
  }

  #[test]
  fn take_mock_response_sorts_by_time_and_advances_the_tracker() {
    let mut state = MockState {
      requests: vec![
        // Later time recorded first: playback must still serve in time
        // order.
        mocked("https://example.com", "GET", 300, "third", 300),
        mocked("https://example.com", "GET", 100, "first", 100),
        mocked("https://example.com", "GET", 200, "second", 200),
        mocked("https://example.com", "POST", 150, "other method", 150),
      ],
      tracker: BTreeMap::new(),
    };
    let id = make_request_type_id("https://example.com", "GET");
    assert!(matches!(
      take_mock_response(&mut state, &id),
      Ok(result) if result.body == "first" && result.status == 100
    ));
    assert!(matches!(
      take_mock_response(&mut state, &id),
      Ok(result) if result.body == "second"
    ));
    assert!(matches!(
      take_mock_response(&mut state, &id),
      Ok(result) if result.body == "third"
    ));
    assert_eq!(state.tracker.get(&id), Some(&3));
    // Exhausted: the original's "Failed to mock request" error.
    assert_eq!(
      take_mock_response(&mut state, &id),
      Err("Failed to mock request -- no mock targets found.".to_string())
    );
    // A fresh id starts at its own index.
    let post_id = make_request_type_id("https://example.com", "POST");
    assert!(matches!(
      take_mock_response(&mut state, &post_id),
      Ok(result) if result.body == "other method"
    ));
  }

  fn mocked(url: &str, method: &str, time: i64, body: &str, status: i64) -> MockedRequest {
    MockedRequest {
      time,
      options: MockedRequestOptions {
        url: url.to_string(),
        method: method.to_string(),
        body: None,
        ignore_response: None,
        ignore_failure: None,
        try_count: None,
        try_cooldown: None,
      },
      result: MockedResult {
        url: None,
        body: body.to_string(),
        status,
        headers: MockHeaders::Pairs(Vec::new()),
      },
    }
  }

  #[test]
  fn request_type_ids_match_by_url_and_method() {
    assert_eq!(
      make_request_type_id("https://example.com", "GET"),
      "https://example.com;GET"
    );
  }

  #[test]
  fn header_forms_both_carry_content_type() {
    let pairs = MockHeaders::Pairs(vec![("Content-Type".to_string(), "text/html".to_string())]);
    assert_eq!(pairs.content_type().as_deref(), Some("text/html"));
    let mut map = BTreeMap::new();
    map.insert("content-type".to_string(), "application/pdf".to_string());
    let record = MockHeaders::Map(map);
    assert_eq!(record.content_type().as_deref(), Some("application/pdf"));
    assert!(MockHeaders::Pairs(Vec::new()).content_type().is_none());
  }

  #[test]
  fn recording_body_matches_save_mocks_layout() {
    // The saved recording is a single `{time, options, result}` object in
    // 4-space indentation, the original's JSON.stringify(..., 4).
    let options = json!({
      "url": "https://example.com",
      "method": "GET",
      "ignoreResponse": false,
      "ignoreFailure": false,
      "tryCount": 1,
    });
    let result = json!({
      "url": "https://example.com/",
      "body": "<html></html>",
      "status": 200,
      "headers": [["content-type", "text/html"]],
    });
    let time = 1_782_145_898_999_i64;
    let body = json!({ "time": time, "options": options, "result": result });
    let base = temp_base("save");
    let path = base.join("recording.json");
    assert!(write_json_indent4(&path, &body).is_ok());
    let written = match std::fs::read_to_string(&path) {
      Ok(written) => written,
      Err(error) => {
        let _ = std::fs::remove_dir_all(&base);
        panic!("failed to read the recording: {error}");
      }
    };
    assert!(written.starts_with("{\n    \"time\": 1782145898999"));
    assert!(written.contains("\n    \"options\":"));
    assert!(written.contains("\n    \"result\":"));
    // `headers` is nested under `result`, so JSON.stringify(..., 4) indents
    // the pair array at 12 and its members at 16 spaces.
    assert!(written.contains("\"headers\": [\n            [\n                \"content-type\","));
    // Round-trips through the fixture parser once wrapped in an array.
    let wrapped = format!("[{written}]");
    let parsed: Vec<MockedRequest> = match serde_json::from_str(&wrapped) {
      Ok(parsed) => parsed,
      Err(error) => {
        let _ = std::fs::remove_dir_all(&base);
        panic!("recording must parse: {error}");
      }
    };
    assert_eq!(parsed.len(), 1);
    assert_eq!(
      parsed
        .first()
        .and_then(|request| request.result.headers.content_type())
        .as_deref(),
      Some("text/html")
    );
    let _ = std::fs::remove_dir_all(&base);
  }
}
