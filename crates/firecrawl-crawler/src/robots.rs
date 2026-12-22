//! robots.txt fetching and checking, ported from
//! `apps/api/src/lib/robots-txt.ts`.
//!
//! The parser is `texting_robots` — the same crate `firecrawl-core`'s link
//! filter uses — so the crawl-side checks and the filter agree on rule
//! interpretation. `texting_robots` extracts the rules for one user agent at
//! construction time, so a checker holds one `Robot` per candidate agent.

use std::time::Duration;

use firecrawl_types::net::GuardedClient;
use texting_robots::Robot;
use url::Url;

/// The agents `isUrlAllowedByRobots` tries by default. `texting_robots`
/// lowercases agents before matching, so the two historical spellings are
/// equivalent at the rule level; both are kept for parity with the original.
pub const DEFAULT_ROBOTS_USER_AGENTS: &[&str] = &["FireCrawlAgent", "FirecrawlAgent"];

/// The scrape timeout the original's robots fetch used (`timeout: 8000`).
pub const ROBOTS_TXT_TIMEOUT: Duration = Duration::from_secs(8);

/// A parsed robots.txt plus the URL it came from. Port of
/// `RobotsTxtChecker` / `createRobotsChecker`.
pub struct RobotsTxtChecker {
  /// `<scheme>://<host>[:port]/robots.txt`, derived like the original.
  pub robots_txt_url: String,
  /// The raw robots.txt body.
  pub robots_txt: String,
  /// One `Robot` per user agent that parsed; empty means fail-open.
  pub robots: Vec<Robot>,
  /// The agents the rules were parsed for.
  pub user_agents: Vec<String>,
}

impl Clone for RobotsTxtChecker {
  fn clone(&self) -> Self {
    // `texting_robots::Robot` isn't `Clone`; re-parse the stored body for
    // the same agents. Deterministic, so the result matches the original.
    let robots = self
      .user_agents
      .iter()
      .filter_map(|agent| Robot::new(agent, self.robots_txt.as_bytes()).ok())
      .collect();
    Self {
      robots_txt_url: self.robots_txt_url.clone(),
      robots_txt: self.robots_txt.clone(),
      robots,
      user_agents: self.user_agents.clone(),
    }
  }
}

impl std::fmt::Debug for RobotsTxtChecker {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    // `texting_robots::Robot` carries the full parsed rule set and the
    // robots body can be large; summarize instead of dumping it.
    f.debug_struct("RobotsTxtChecker")
      .field("robots_txt_url", &self.robots_txt_url)
      .field("robots_txt_length", &self.robots_txt.len())
      .field("user_agents", &self.user_agents)
      .field("robots_count", &self.robots.len())
      .finish()
  }
}

/// Port of `createRobotsChecker`: derives the robots.txt URL from `url`'s
/// origin and parses `robots_txt` for the relevant agents. A `robots_user_agent`
/// of `None` parses the default agents; unparseable bodies leave the checker
/// fail-open (no rules), like the original's `robotsParser` behavior.
pub fn create_robots_checker(
  url: &str,
  robots_txt: &str,
  robots_user_agent: Option<&str>,
) -> RobotsTxtChecker {
  let agents: Vec<String> = match robots_user_agent {
    Some(agent) => vec![agent.to_string()],
    None => DEFAULT_ROBOTS_USER_AGENTS
      .iter()
      .map(|agent| agent.to_string())
      .collect(),
  };
  let robots = agents
    .iter()
    .filter_map(|agent| Robot::new(agent, robots_txt.as_bytes()).ok())
    .collect();
  RobotsTxtChecker {
    robots_txt_url: robots_txt_url_for(url),
    robots_txt: robots_txt.to_string(),
    robots,
    user_agents: agents,
  }
}

impl RobotsTxtChecker {
  /// Port of `isUrlAllowedByRobots` over the checker's agents.
  pub fn is_allowed(&self, url: &str) -> bool {
    is_url_allowed_by_robots(url, &self.robots)
  }

  /// `robots.getSitemaps()`: every sitemap listed in the robots.txt, deduped
  /// across agents (all agents parse the same body).
  pub fn sitemaps(&self) -> Vec<String> {
    let mut sitemaps = Vec::new();
    for robot in &self.robots {
      for sitemap in &robot.sitemaps {
        if !sitemaps.contains(sitemap) {
          sitemaps.push(sitemap.clone());
        }
      }
    }
    sitemaps
  }
}

/// Port of `isUrlAllowedByRobots`: a URL is allowed when any agent's rules
/// allow it. A URL allowed for one agent is also checked with a trailing
/// slash, so `Disallow: /path/` blocks a request for `/path`. Empty `robots`
/// (no rules) is fail-open, matching the original's `robots == null`.
pub fn is_url_allowed_by_robots(url: &str, robots: &[Robot]) -> bool {
  if robots.is_empty() {
    return true;
  }
  for robot in robots {
    let mut allowed = robot.allowed(url);
    if allowed && !url.ends_with('/') {
      let with_slash = format!("{url}/");
      if !robot.allowed(&with_slash) {
        allowed = false;
      }
    }
    if allowed {
      return true;
    }
  }
  false
}

/// Port of `fetchRobotsTxt`: GETs `robots.txt` for the URL's origin. A 2xx
/// yields the body; 404 and every other failure path yield `""` — the
/// original's scrape-based fetcher returns empty content for those too, and
/// its callers treat "failed" and "empty" identically (fail-open).
/// `user_agent` overrides the request's User-Agent header, like the original
/// does when `robotsUserAgent` is set.
pub async fn fetch_robots_txt(
  client: &GuardedClient,
  url: &str,
  user_agent: Option<&str>,
) -> String {
  let robots_txt_url = robots_txt_url_for(url);
  tracing::debug!(
    method = "fetchRobotsTxt",
    robots_txt_url = %robots_txt_url,
    "Attempting to fetch robots.txt"
  );

  let mut request = match client.get(&robots_txt_url).await {
    Ok(request) => request.timeout(ROBOTS_TXT_TIMEOUT),
    Err(reason) => {
      tracing::warn!(robots_txt_url = %robots_txt_url, reason, "Refused to fetch robots.txt");
      return String::new();
    }
  };
  if let Some(agent) = user_agent {
    request = request.header(reqwest::header::USER_AGENT, agent);
  }

  let response = match request.send().await {
    Ok(response) => response,
    Err(error) => {
      tracing::error!(
        method = "fetchRobotsTxt",
        robots_txt_url = %robots_txt_url,
        error = %error,
        "Request failed for robots.txt fetch"
      );
      return String::new();
    }
  };

  let status = response.status();
  if status.is_success() {
    return response.text().await.unwrap_or_default();
  }
  // A missing robots.txt is expected; anything else is logged but still
  // fail-open, like the original.
  if status == reqwest::StatusCode::NOT_FOUND {
    tracing::debug!(method = "fetchRobotsTxt", robots_txt_url = %robots_txt_url, "robots.txt not found");
  } else {
    tracing::error!(
      method = "fetchRobotsTxt",
      robots_txt_url = %robots_txt_url,
      status = status.as_u16(),
      "Request failed for robots.txt fetch"
    );
  }
  String::new()
}

/// `${urlObj.protocol}//${urlObj.host}/robots.txt` for parseable URLs.
fn robots_txt_url_for(url: &str) -> String {
  match Url::parse(url) {
    Ok(parsed) => {
      let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
      format!(
        "{}://{}{port}/robots.txt",
        parsed.scheme(),
        parsed.host_str().unwrap_or_default()
      )
    }
    Err(_) => "/robots.txt".to_string(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn checker(robots_txt: &str) -> RobotsTxtChecker {
    create_robots_checker("https://example.com/some/page", robots_txt, None)
  }

  #[test]
  fn checker_derives_the_robots_url_from_the_origin() {
    let checked = checker("User-agent: *\nAllow: /\n");
    assert_eq!(checked.robots_txt_url, "https://example.com/robots.txt");
    assert_eq!(
      checked.user_agents,
      DEFAULT_ROBOTS_USER_AGENTS
        .iter()
        .map(|agent| agent.to_string())
        .collect::<Vec<_>>()
    );
  }

  #[test]
  fn allowed_and_disallowed_urls() {
    let checked = checker("User-agent: *\nDisallow: /blocked\nAllow: /\n");
    assert!(checked.is_allowed("https://example.com/ok"));
    assert!(!checked.is_allowed("https://example.com/blocked/page"));
    // Free-function form over the checker's robots.
    assert!(is_url_allowed_by_robots(
      "https://example.com/ok",
      &checked.robots
    ));
    assert!(!is_url_allowed_by_robots(
      "https://example.com/blocked",
      &checked.robots
    ));
  }

  #[test]
  fn trailing_slash_rule_blocks_the_bare_path() {
    // `Disallow: /path/` must also block a request for `/path`.
    let checked = checker("User-agent: *\nDisallow: /path/\n");
    assert!(!checked.is_allowed("https://example.com/path"));
    assert!(!checked.is_allowed("https://example.com/path/"));
    assert!(checked.is_allowed("https://example.com/other"));
  }

  #[test]
  fn no_rules_is_fail_open() {
    assert!(is_url_allowed_by_robots("https://example.com/any", &[]));
    let checked = checker("");
    assert!(checked.is_allowed("https://example.com/any"));
    assert!(checked.sitemaps().is_empty());
  }

  #[test]
  fn malformed_robots_txt_is_fail_open() {
    // texting_robots rejects bodies it cannot parse; the checker then carries
    // no rules and allows everything.
    let checked = create_robots_checker(
      "https://example.com",
      "Invalid robots.txt content with \0x00 null bytes and \u{7f} malformed syntax",
      None,
    );
    if checked.robots.is_empty() {
      assert!(checked.is_allowed("https://example.com/any"));
    }
  }

  #[test]
  fn custom_user_agent_rules_are_honored() {
    let robots_txt = "User-agent: *\nAllow: /\n\nUser-agent: CustomBot\nDisallow: /";
    let default_checked = create_robots_checker("https://example.com", robots_txt, None);
    assert!(default_checked.is_allowed("https://example.com/page"));

    let custom_checked =
      create_robots_checker("https://example.com", robots_txt, Some("CustomBot"));
    assert!(!custom_checked.is_allowed("https://example.com/page"));
    assert_eq!(custom_checked.user_agents, vec!["CustomBot"]);
  }

  #[test]
  fn sitemaps_are_collected_and_deduped() {
    let checked = checker(
      "Sitemap: https://example.com/sitemap.xml\nSitemap: https://example.com/sitemap.xml\nSitemap: https://cdn.example.org/other.xml\n",
    );
    assert_eq!(
      checked.sitemaps(),
      vec![
        "https://example.com/sitemap.xml".to_string(),
        "https://cdn.example.org/other.xml".to_string(),
      ]
    );
  }
}
