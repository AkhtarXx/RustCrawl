//! Query-operator enforcement, ported from `apps/api/src/search/operators.ts`.
//!
//! Search providers apply `site:` combined with `inurl:`/`intitle:`
//! inconsistently, so the pipeline parses those operators out of the user's
//! query, sends `site:` plus the remaining terms to the provider, and filters
//! the returned results itself.
//!
//! The JavaScript original leans on lookaheads (`(?=[\s)(]|$)`,
//! `(?=\(*site:)`); the Rust regex crate does not support lookaheads, so
//! those two counting patterns are split into a consuming prefix plus a
//! manual check of the following characters, which counts the same
//! occurrences.

use std::sync::LazyLock;

use regex::Regex;
use url::Url;

/// Parsed operators from a query, from `QueryOperators`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryOperators {
  pub sites: Vec<String>,
  pub excluded_sites: Vec<String>,
  pub inurl: Vec<String>,
  pub intitle: Vec<String>,
  pub excluded_inurl: Vec<String>,
  pub excluded_intitle: Vec<String>,
}

/// The rewritten query plus the operators enforced on its results, from
/// `OperatorPlan`.
#[derive(Debug, Clone, PartialEq)]
pub struct OperatorPlan {
  /// The query sent to the provider.
  pub query: String,
  pub operators: QueryOperators,
  /// `inurl:`/`intitle:` were stripped from the query and are enforced on
  /// results instead.
  pub relaxed: bool,
}

// A quoted phrase matches first, so operator-like text inside it is skipped.
// Group layout mirrors the original exactly: 1 phrase, 2 lead, 3 negated,
// 4 name, 5 quoted value, 6 bare value, 7 closing parentheses.
static OPERATOR_TOKEN: LazyLock<Option<Regex>> = LazyLock::new(|| {
  Regex::new(r#"(?i)("[^"]*")|(^|[\s(])(-?)(site|inurl|intitle):(?:"([^"]*)"|([^\s()]+))(\)*)"#)
    .ok()
});

static PROTOCOL_PREFIX: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[a-z]+://").ok());

static QUOTED_PHRASE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r#""[^"]*""#).ok());

// `hasUnsupportedOr` counts `(?:^|[\s(])(?:OR|\|)(?=[\s)(]|$)` — the lead is
// consumed here and the lookahead is checked manually per match.
static OR_TOKEN: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)(?:^|[\s(])(?:OR|\|)").ok());

// The consuming prefix of `site:[^\s()]+\)*\s+(?:OR|\|)\s+(?=\(*site:)`.
static SITE_OR_JUNCTION: LazyLock<Option<Regex>> =
  LazyLock::new(|| Regex::new(r"(?i)site:[^\s()]+\)*\s+(?:OR|\|)\s+").ok());

static WHITESPACE_RUN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());

/// Strips an `^[a-z]+://` protocol prefix (case-sensitive, like the
/// original's unflagged regex).
fn strip_protocol(value: &str) -> String {
  match PROTOCOL_PREFIX.as_ref() {
    Some(re) => re.replace(value, "").into_owned(),
    None => value.to_string(),
  }
}

/// Ports `/^\.+(?=.)/`: leading dots are stripped only when something
/// follows them. When the value is all dots, the original's regex
/// backtracks to keep exactly one dot.
fn strip_leading_dots(value: &str) -> &str {
  let trimmed = value.trim_start_matches('.');
  if trimmed.is_empty() {
    value.get(value.len().saturating_sub(1)..).unwrap_or(value)
  } else {
    trimmed
  }
}

/// Ports `domainToASCII`: the punycode form of a host, or the host itself
/// when the conversion fails or yields nothing.
fn domain_to_ascii(host: &str) -> String {
  if host.is_empty() {
    return String::new();
  }
  match Url::parse(&format!("http://{host}")) {
    Ok(url) => url.host_str().unwrap_or(host).to_string(),
    Err(_) => host.to_string(),
  }
}

/// Ports `normalizeSite`: strip protocol, leading dots and trailing slashes,
/// split host from path, punycode the host.
fn normalize_site(value: &str) -> String {
  let without_protocol = strip_protocol(value);
  let without_suffix = without_protocol
    .split(['?', '#'])
    .next()
    .unwrap_or_default();
  let without_leading_dots = strip_leading_dots(without_suffix);
  let trimmed = without_leading_dots.trim_end_matches('/');
  match trimmed.split_once('/') {
    Some((host, rest)) => format!("{}/{rest}", domain_to_ascii(host)),
    None => domain_to_ascii(trimmed),
  }
}

/// Whether the character after `end` in `s` is a separator of `[\s)(]`, or
/// `end` is the end of the string. Ports the `(?=[\s)(]|$)` lookahead.
fn trail_is_separator_or_end(s: &str, end: usize) -> bool {
  match s.get(end..).and_then(|rest| rest.chars().next()) {
    None => true,
    Some(c) => matches!(c, '(' | ')') || c.is_whitespace(),
  }
}

/// Whether the text from `start` on is `\(*site:` (case-insensitive),
/// porting the `(?=\(*site:)` lookahead.
fn followed_by_open_parens_and_site(s: &str, start: usize) -> bool {
  let mut index = start;
  while matches!(
    s.get(index..).and_then(|rest| rest.chars().next()),
    Some('(')
  ) {
    index = index.saturating_add(1);
  }
  s.get(index..).is_some_and(|rest| {
    rest
      .get(..5)
      .is_some_and(|prefix| prefix.eq_ignore_ascii_case("site:"))
  })
}

fn count_or_tokens(s: &str) -> usize {
  match OR_TOKEN.as_ref() {
    Some(re) => re
      .find_iter(s)
      .filter(|m| trail_is_separator_or_end(s, m.end()))
      .count(),
    None => 0,
  }
}

fn count_site_or_junctions(s: &str) -> usize {
  match SITE_OR_JUNCTION.as_ref() {
    Some(re) => re
      .find_iter(s)
      .filter(|m| followed_by_open_parens_and_site(s, m.end()))
      .count(),
    None => 0,
  }
}

/// True when OR joins anything other than site: operators, which the matcher
/// cannot represent. Ports `hasUnsupportedOr`.
fn has_unsupported_or(query: &str) -> bool {
  let Some(phrase) = QUOTED_PHRASE.as_ref() else {
    return false;
  };
  let unquoted = phrase.replace_all(query, " ").into_owned();
  count_or_tokens(&unquoted) > count_site_or_junctions(&unquoted)
}

/// Parses `site:`, `inurl:` and `intitle:` operators out of a query,
/// ported from `parseQueryOperators`.
pub fn parse_query_operators(query: &str) -> QueryOperators {
  let mut operators = QueryOperators::default();
  let Some(re) = OPERATOR_TOKEN.as_ref() else {
    return operators;
  };
  for caps in re.captures_iter(query) {
    if caps.get(1).is_some() {
      // A quoted phrase was consumed; operator-like text inside it is skipped.
      continue;
    }
    let value = caps
      .get(5)
      .or_else(|| caps.get(6))
      .map(|m| m.as_str().trim().to_lowercase())
      .unwrap_or_default();
    if value.is_empty() {
      continue;
    }
    let negated = caps.get(3).is_some_and(|m| m.as_str() == "-");
    let name = caps
      .get(4)
      .map(|m| m.as_str().to_lowercase())
      .unwrap_or_default();
    match name.as_str() {
      "site" => {
        let site = normalize_site(&value);
        if !site.is_empty() {
          if negated {
            operators.excluded_sites.push(site);
          } else {
            operators.sites.push(site);
          }
        }
      }
      "inurl" => {
        if negated {
          operators.excluded_inurl.push(value);
        } else {
          operators.inurl.push(value);
        }
      }
      "intitle" => {
        if negated {
          operators.excluded_intitle.push(value);
        } else {
          operators.intitle.push(value);
        }
      }
      _ => {}
    }
  }
  operators
}

/// Rewrites the query for relaxed enforcement, porting the `replaceAll` in
/// `planOperatorQuery`: `inurl:`/`intitle:` become plain terms (dropped when
/// negated), `site:` stays, then whitespace runs collapse to single spaces.
fn rewrite_relaxed_query(query: &str) -> String {
  let Some(re) = OPERATOR_TOKEN.as_ref() else {
    return query.to_string();
  };
  let replaced = re.replace_all(query, |caps: &regex::Captures<'_>| {
    let whole = || {
      caps
        .get(0)
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
    };
    if caps.get(1).is_some() || caps.get(4).is_none() {
      return whole();
    }
    if caps
      .get(4)
      .is_some_and(|m| m.as_str().eq_ignore_ascii_case("site"))
    {
      return whole();
    }
    let prefix = caps
      .get(2)
      .map(|m| m.as_str().to_string())
      .unwrap_or_default();
    let suffix = caps
      .get(7)
      .map(|m| m.as_str().to_string())
      .unwrap_or_default();
    if caps.get(3).is_some_and(|m| m.as_str() == "-") {
      return format!("{prefix}{suffix}");
    }
    match caps.get(5) {
      Some(quoted) => format!("{prefix}\"{}\"{suffix}", quoted.as_str()),
      None => {
        let bare = caps
          .get(6)
          .map(|m| m.as_str().to_string())
          .unwrap_or_default();
        format!("{prefix}{bare}{suffix}")
      }
    }
  });
  let collapsed = match WHITESPACE_RUN.as_ref() {
    Some(re) => re.replace_all(&replaced, " "),
    None => replaced,
  };
  collapsed.trim().to_string()
}

/// Plans how a query's operators are enforced, ported from
/// `planOperatorQuery`. When `site:` combines with `inurl:`/`intitle:`, the
/// latter are relaxed: sent as plain terms and enforced on the results.
pub fn plan_operator_query(query: &str) -> OperatorPlan {
  if has_unsupported_or(query) {
    return OperatorPlan {
      query: query.to_string(),
      operators: QueryOperators::default(),
      relaxed: false,
    };
  }
  let operators = parse_query_operators(query);
  let relaxed_marker = operators
    .inurl
    .len()
    .saturating_add(operators.intitle.len())
    .saturating_add(operators.excluded_inurl.len())
    .saturating_add(operators.excluded_intitle.len());
  let relaxed = !operators.sites.is_empty() && relaxed_marker > 0;
  if !relaxed {
    return OperatorPlan {
      query: query.to_string(),
      operators,
      relaxed: false,
    };
  }
  OperatorPlan {
    query: rewrite_relaxed_query(query),
    operators,
    relaxed: true,
  }
}

/// Hostnames from `site:` operators, for the provider-side domain filter.
/// Ports `siteHostnames` (drops paths and duplicates, keeps first-seen
/// order like a `Set`).
pub fn site_hostnames(sites: &[String]) -> Vec<String> {
  let mut hosts: Vec<String> = Vec::new();
  for site in sites {
    let host = site.split('/').next().unwrap_or_default();
    if !host.is_empty() && !hosts.iter().any(|seen| seen == host) {
      hosts.push(host.to_string());
    }
  }
  hosts
}

/// Ports `matchesSite`: the hostname equals the site's host or is a
/// subdomain of it, and the path starts with the site's path when given.
fn matches_site(url: &Url, site: &str) -> bool {
  let (host, path) = match site.split_once('/') {
    Some((host, rest)) => (host, format!("/{rest}")),
    None => (site, String::new()),
  };
  let hostname = url.host_str().unwrap_or_default().to_lowercase();
  if hostname != host && !hostname.ends_with(&format!(".{host}")) {
    return false;
  }
  path.is_empty() || url.path().to_lowercase().starts_with(&path)
}

/// True when the URL's host is, or is under, an included domain and no
/// excluded one. Ports `matchesDomains` (used by the provider wrapper to
/// re-enforce `site:` operators the backend may not honor).
pub fn matches_domains(
  url: Option<&str>,
  include_domains: &[String],
  exclude_domains: &[String],
) -> bool {
  if include_domains.is_empty() && exclude_domains.is_empty() {
    return true;
  }
  let Some(raw) = url else {
    return false;
  };
  let Ok(parsed) = Url::parse(raw) else {
    return false;
  };
  !exclude_domains
    .iter()
    .any(|domain| matches_site(&parsed, domain))
    && (include_domains.is_empty()
      || include_domains
        .iter()
        .any(|domain| matches_site(&parsed, domain)))
}

/// Ports `decodeURI` (not `decodeURIComponent`): percent escapes are decoded
/// unless the decoded byte is one of the reserved characters `;/?:@&=+$,#`,
/// and a malformed escape or invalid UTF-8 sequence fails like a `URIError`.
fn decode_uri(s: &str) -> Option<String> {
  let bytes = s.as_bytes();
  let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
  let mut index = 0;
  while let Some(&byte) = bytes.get(index) {
    if byte == b'%' {
      let high = bytes
        .get(index.saturating_add(1))
        .copied()
        .and_then(hex_val);
      let low = bytes
        .get(index.saturating_add(2))
        .copied()
        .and_then(hex_val);
      let (Some(high), Some(low)) = (high, low) else {
        return None;
      };
      let decoded = high.checked_shl(4).and_then(|v| v.checked_add(low))?;
      if matches!(
        decoded,
        b';' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b',' | b'#'
      ) {
        out.push(b'%');
        let &first = bytes.get(index.saturating_add(1))?;
        let &second = bytes.get(index.saturating_add(2))?;
        out.push(first);
        out.push(second);
      } else {
        out.push(decoded);
      }
      index = index.saturating_add(3);
    } else {
      out.push(byte);
      index = index.saturating_add(1);
    }
  }
  String::from_utf8(out).ok()
}

fn hex_val(byte: u8) -> Option<u8> {
  match byte {
    b'0'..=b'9' => byte.checked_sub(b'0'),
    b'a'..=b'f' => byte.checked_sub(b'a').and_then(|v| v.checked_add(10)),
    b'A'..=b'F' => byte.checked_sub(b'A').and_then(|v| v.checked_add(10)),
    _ => None,
  }
}

/// Ports `decodedUrl`: `decodeURI(url).toLowerCase()`, falling back to the
/// raw URL lowercased when decoding fails.
fn decoded_url(url: &str) -> String {
  match decode_uri(url) {
    Some(decoded) => decoded.to_lowercase(),
    None => url.to_lowercase(),
  }
}

/// Ports `inUrl`: every whitespace-separated word of the term must occur in
/// the URL.
fn in_url(url: &str, term: &str) -> bool {
  term.split_whitespace().all(|word| url.contains(word))
}

/// Whether a result satisfies the query's operators, ported from
/// `matchesQueryOperators`.
pub fn matches_query_operators(
  url: Option<&str>,
  title: Option<&str>,
  plan: &OperatorPlan,
) -> bool {
  matches_query_operators_with_path(url, title, plan, true)
}

pub(crate) fn matches_query_operators_with_path(
  url: Option<&str>,
  title: Option<&str>,
  plan: &OperatorPlan,
  match_site_path: bool,
) -> bool {
  let operators = &plan.operators;
  let filters_sites = !operators.sites.is_empty() || !operators.excluded_sites.is_empty();
  if !filters_sites && !plan.relaxed {
    return true;
  }
  let Some(raw_url) = url.filter(|u| !u.is_empty()) else {
    return false;
  };
  let Ok(parsed) = Url::parse(raw_url) else {
    return false;
  };
  if operators
    .excluded_sites
    .iter()
    .any(|site| matches_site(&parsed, site))
  {
    return false;
  }
  if !operators.sites.is_empty()
    && !operators.sites.iter().any(|site| {
      let site = if match_site_path {
        site.as_str()
      } else {
        site.split('/').next().unwrap_or_default()
      };
      matches_site(&parsed, site)
    })
  {
    return false;
  }
  if !plan.relaxed {
    return true;
  }

  let url = decoded_url(raw_url);
  let title = title.unwrap_or_default().to_lowercase();
  operators.inurl.iter().all(|term| in_url(&url, term))
    && !operators
      .excluded_inurl
      .iter()
      .any(|term| in_url(&url, term))
    && operators
      .intitle
      .iter()
      .all(|term| title.contains(term.as_str()))
    && !operators
      .excluded_intitle
      .iter()
      .any(|term| title.contains(term.as_str()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn all_regexes_compile() {
    assert!(OPERATOR_TOKEN.is_some(), "OPERATOR_TOKEN failed to compile");
    assert!(
      PROTOCOL_PREFIX.is_some(),
      "PROTOCOL_PREFIX failed to compile"
    );
    assert!(QUOTED_PHRASE.is_some(), "QUOTED_PHRASE failed to compile");
    assert!(OR_TOKEN.is_some(), "OR_TOKEN failed to compile");
    assert!(
      SITE_OR_JUNCTION.is_some(),
      "SITE_OR_JUNCTION failed to compile"
    );
    assert!(WHITESPACE_RUN.is_some(), "WHITESPACE_RUN failed to compile");
  }

  #[test]
  fn reads_site_inurl_intitle_and_quoted_values() {
    let parsed = parse_query_operators(
      "\"Acme\" intitle:\"Acme Corp\" inurl:earnings -inurl:video site:news.example -site:jobs.news.example",
    );
    let expected = QueryOperators {
      sites: vec!["news.example".to_string()],
      excluded_sites: vec!["jobs.news.example".to_string()],
      inurl: vec!["earnings".to_string()],
      intitle: vec!["acme corp".to_string()],
      excluded_inurl: vec!["video".to_string()],
      excluded_intitle: vec![],
    };
    assert_eq!(parsed, expected);
  }

  #[test]
  fn reads_site_inside_an_or_group_and_ignores_allintitle() {
    let operators =
      parse_query_operators("(site:a.com OR site:https://b.com/docs/) allintitle:foo");
    assert_eq!(
      operators.sites,
      vec!["a.com".to_string(), "b.com/docs".to_string()]
    );
    assert!(operators.intitle.is_empty());
  }

  #[test]
  fn reads_a_leading_dot_site_as_a_domain_suffix() {
    let plan = plan_operator_query("site:.es -site:.com.mx bicicletas");
    assert_eq!(plan.operators.sites, vec!["es".to_string()]);
    assert_eq!(plan.operators.excluded_sites, vec!["com.mx".to_string()]);
    assert!(matches_query_operators(
      Some("https://www.shop.es/a"),
      None,
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://www.shop.com.mx/a"),
      None,
      &plan
    ));
  }

  #[test]
  fn ignores_operator_like_text_inside_quoted_phrases() {
    let plan = plan_operator_query("\"Acme inurl:earnings\" site:news.example");
    assert!(plan.operators.inurl.is_empty());
    assert!(!plan.relaxed);
    assert_eq!(plan.query, "\"Acme inurl:earnings\" site:news.example");
  }

  #[test]
  fn enforces_nothing_when_or_joins_anything_but_site_operators() {
    for query in [
      "(site:news.example OR intitle:Acme)",
      "Acme site:news.example OR earnings",
    ] {
      let plan = plan_operator_query(query);
      assert_eq!(plan.query, query);
      assert!(!plan.relaxed);
      assert!(plan.operators.sites.is_empty());
      assert!(matches_query_operators(
        Some("https://other.example/"),
        None,
        &plan
      ));
    }
  }

  #[test]
  fn keeps_an_or_chain_of_site_operators() {
    let plan = plan_operator_query("Acme (site:a.example OR site:b.example OR site:c.example)");
    assert_eq!(
      plan.operators.sites,
      vec![
        "a.example".to_string(),
        "b.example".to_string(),
        "c.example".to_string()
      ]
    );
  }

  #[test]
  fn keeps_the_closing_parenthesis_of_a_dropped_negated_operator() {
    let plan = plan_operator_query("site:news.example (Acme -inurl:video)");
    assert_eq!(plan.query, "site:news.example (Acme )");
  }

  #[test]
  fn normalizes_unicode_site_hosts_to_ascii() {
    let plan = plan_operator_query("Acme site:bücher.example");
    assert_eq!(
      plan.operators.sites,
      vec!["xn--bcher-kva.example".to_string()]
    );
    assert!(matches_query_operators(
      Some("https://www.bücher.example/a"),
      None,
      &plan
    ));
  }

  #[test]
  fn keeps_a_query_without_the_site_plus_inurl_intitle_combination() {
    for query in [
      "earnings Contoso site:finance.example",
      "inurl:earnings Contoso",
      "intitle:Acme",
    ] {
      let plan = plan_operator_query(query);
      assert_eq!(plan.query, query);
      assert!(!plan.relaxed);
    }
  }

  #[test]
  fn sends_inurl_with_site_as_a_plain_term() {
    let plan = plan_operator_query("inurl:earnings Contoso site:finance.example");
    assert!(plan.relaxed);
    assert_eq!(plan.query, "earnings Contoso site:finance.example");
  }

  #[test]
  fn sends_intitle_with_site_as_a_plain_term_and_enforces_negated_filters() {
    let plan = plan_operator_query("\"Acme\" intitle:Acme -intitle:Stadium site:news.example");
    assert_eq!(plan.query, "\"Acme\" Acme site:news.example");
    assert!(matches_query_operators(
      Some("https://www.news.example/a"),
      Some("Acme results"),
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://www.news.example/b"),
      Some("Acme Stadium opens"),
      &plan
    ));
  }

  #[test]
  fn site_hostnames_drops_paths_and_duplicates() {
    let sites = [
      "a.com/blog".to_string(),
      "a.com".to_string(),
      "b.com".to_string(),
    ];
    assert_eq!(
      site_hostnames(&sites),
      vec!["a.com".to_string(), "b.com".to_string()]
    );
  }

  #[test]
  fn enforces_site_and_the_relaxed_inurl_on_the_returned_url() {
    let plan = plan_operator_query("inurl:earnings Contoso site:finance.example");
    assert!(matches_query_operators(
      Some("https://www.finance.example/2026/07/29/contoso-ctso-q4-earnings-report-2026.html"),
      None,
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://www.finance.example/quotes/CTSO"),
      None,
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://www.stocks.example/stocks/xnas/ctso/earnings"),
      None,
      &plan
    ));
  }

  #[test]
  fn enforces_the_relaxed_intitle_on_the_title() {
    let plan = plan_operator_query("\"Acme\" intitle:Acme site:news.example");
    assert!(matches_query_operators(
      Some("https://www.news.example/aktuell/wirtschaft/a.html"),
      Some("Acme: Quarterly results - News"),
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://www.news.example/aktuell/sport/b.html"),
      Some("Local team wins again - News"),
      &plan
    ));
  }

  #[test]
  fn enforces_site_alone_including_paths_and_negated_sites() {
    let plan = plan_operator_query("Acme site:news.example/aktuell -site:blogs.news.example");
    assert!(!plan.relaxed);
    assert!(matches_query_operators(
      Some("https://www.news.example/aktuell/x.html"),
      None,
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://www.news.example/agenturmeldungen/x.html"),
      None,
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://blogs.news.example/aktuell/x.html"),
      None,
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://forum.example/r/x"),
      None,
      &plan
    ));
    assert!(!matches_query_operators(
      Some("https://notnews.example/aktuell/x"),
      None,
      &plan
    ));
  }

  #[test]
  fn leaves_results_alone_when_the_query_has_no_site_operator() {
    let plan = plan_operator_query("inurl:earnings Contoso");
    assert!(matches_query_operators(
      Some("https://quotes.example/quote/CTSO/"),
      None,
      &plan
    ));
  }

  // Domain-filter cases ported from search/v2/index.test.ts ("domain filters
  // on the SearXNG and DuckDuckGo results").
  #[test]
  fn keeps_only_results_on_an_included_domain_or_its_subdomains() {
    let include = ["firecrawl.dev".to_string()];
    for (url, expected) in [
      ("https://www.firecrawl.dev/pricing", true),
      ("http:///go/v1/AbC123", false),
      ("https://firecrawl.dev/", true),
      ("https://notfirecrawl.dev/", false),
      ("https://example.com/firecrawl.dev", false),
    ] {
      assert_eq!(
        matches_domains(Some(url), &include, &[]),
        expected,
        "unexpected verdict for {url}"
      );
    }
  }

  #[test]
  fn drops_results_on_an_excluded_domain_or_its_subdomains() {
    let exclude = ["example.com".to_string()];
    for (url, expected) in [
      ("https://docs.example.com/a", false),
      ("https://firecrawl.dev/", true),
      ("https://example.com/b", false),
    ] {
      assert_eq!(
        matches_domains(Some(url), &[], &exclude),
        expected,
        "unexpected verdict for {url}"
      );
    }
  }

  #[test]
  fn passes_every_result_through_when_no_domain_filter_is_set() {
    for url in ["https://example.com/", "https://firecrawl.dev/"] {
      assert!(matches_domains(Some(url), &[], &[]));
    }
  }

  #[test]
  fn decodes_like_decode_uri_and_keeps_reserved_escapes() {
    assert_eq!(
      decode_uri("https://example.com/a%20b").as_deref(),
      Some("https://example.com/a b")
    );
    assert_eq!(
      decode_uri("https://example.com/a%2Fb").as_deref(),
      Some("https://example.com/a%2Fb")
    );
    assert_eq!(
      decode_uri("https://example.com/a%C3%A9").as_deref(),
      Some("https://example.com/aé")
    );
    assert!(decode_uri("https://example.com/a%2").is_none());
    assert_eq!(
      decoded_url("https://EXAMPLE.com/A%20B"),
      "https://example.com/a b"
    );
  }
}
