//! Per-scrape robots.txt enforcement, ported from
//! `apps/api/src/scraper/scrapeURL/shouldCheckRobots.ts` and the
//! `shouldCheckRobots` block of `apps/api/src/scraper/scrapeURL/index.ts`
//! (the `checkRobots` span, lines ~1542-1645).
//!
//! The robots helpers mirror `firecrawl-crawler/src/robots.rs` (itself
//! ported from `lib/robots-txt.ts`) as a small local implementation, so the
//! scrape crate needs no dependency on the crawler crate and both sides
//! agree on rule interpretation (same `texting_robots` parser, same
//! trailing-slash check, same fail-open posture).
//!
//! Deviation from the original: the scrape crate holds no crawl store, so
//! the `internalOptions.crawlId → getCrawl → crawl.robots` cache is not
//! consulted — an enabled check always fetches robots.txt from the origin.
//! The original also consults a request-context `lockdown` flag (cloud-only
//! safe mode), which does not exist in this port.

use std::time::Duration;

use texting_robots::Robot;
use url::Url;

use crate::internal::InternalOptions;
use crate::meta::ScrapeMeta;
use firecrawl_types::ScrapeFailure;
use firecrawl_types::net::GuardedClient;

/// The agents `isUrlAllowedByRobots` tries by default, like the crawler's
/// copy of `lib/robots-txt.ts` (both historical spellings, equivalent at the
/// rule level).
pub const DEFAULT_ROBOTS_USER_AGENTS: &[&str] = &["FireCrawlAgent", "FirecrawlAgent"];

/// The scrape timeout the original's robots fetch used (`timeout: 8000`).
pub const ROBOTS_TXT_TIMEOUT: Duration = Duration::from_secs(8);

/// Port of `shouldCheckRobots(options, ctx)`. The original's lockdown guard
/// (the `options.lockdown || ctx?.lockdown` early return) has no equivalent
/// in the self-host port, so only the context's `checkRobotsOnScrape`
/// signal decides — [`InternalOptions::check_robots`], mapped from
/// `ctx.checkRobotsOnScrape === true || ctx.flags?.checkRobotsOnScrape ===
/// true`.
pub fn should_check_robots(internal: &InternalOptions) -> bool {
  matches!(internal.check_robots, Some(true))
}

/// The parsed rules for the relevant agents — the scrape-side mirror of the
/// crawler's `createRobotsChecker`.
#[derive(Debug)]
pub struct RobotsTxtChecker {
  /// One `Robot` per agent that parsed; empty means fail-open.
  pub robots: Vec<Robot>,
}

/// Parses `robots_txt` for `robots_user_agent` (the default agents when
/// `None`), mirroring `createRobotsChecker`: unparseable bodies leave no
/// rules — fail-open.
pub fn create_robots_checker(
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
  RobotsTxtChecker { robots }
}

impl RobotsTxtChecker {
  /// Port of `isUrlAllowedByRobots`: allowed when any agent's rules allow
  /// it, with the trailing-slash check so `Disallow: /path/` also blocks a
  /// request for `/path`. Empty rules are fail-open.
  pub fn is_allowed(&self, url: &str) -> bool {
    if self.robots.is_empty() {
      return true;
    }
    for robot in &self.robots {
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
}

/// Port of the scrapeURL robots block: when the URL being scraped is not
/// `/robots.txt` itself, fetch the origin's robots.txt (fail-open on every
/// error, like the original's catch-and-debug-log) and deny with
/// `CrawlDenialError` when the rules disallow the URL.
pub async fn enforce_robots(meta: &ScrapeMeta) -> Result<(), ScrapeFailure> {
  let url_to_check = meta.rewritten_url_or_url();
  let is_robots_txt_path = Url::parse(url_to_check)
    .map(|parsed| parsed.path() == "/robots.txt")
    .unwrap_or(false);
  if is_robots_txt_path {
    return Ok(());
  }

  tracing::info!(url = url_to_check, "Checking robots.txt");
  let robots_txt = fetch_robots_txt(
    meta.http_client(),
    url_to_check,
    meta.internal.robots_user_agent.as_deref(),
  )
  .await;
  if let Err(failure) = check_url_against_robots(
    url_to_check,
    &robots_txt,
    meta.internal.robots_user_agent.as_deref(),
  ) {
    tracing::info!(url = url_to_check, "URL blocked by robots.txt");
    return Err(failure);
  }
  Ok(())
}

/// The fetch + parse + check sequence of the original's try block, split out
/// so the denial itself is unit-testable without the network. The fetch
/// above already fails open (it yields `""` on any error), and an empty or
/// unparseable body parses to no rules, which allows everything.
pub fn check_url_against_robots(
  url_to_check: &str,
  robots_txt: &str,
  robots_user_agent: Option<&str>,
) -> Result<(), ScrapeFailure> {
  let checker = create_robots_checker(robots_txt, robots_user_agent);
  if checker.is_allowed(url_to_check) {
    Ok(())
  } else {
    Err(ScrapeFailure::CrawlDenial {
      reason: "URL blocked by robots.txt".to_string(),
      robots_blocked_url: Some(url_to_check.to_string()),
    })
  }
}

/// Port of `fetchRobotsTxt`: GETs `robots.txt` for the URL's origin with an
/// 8-second timeout. 2xx yields the body; 404 and every other failure yield
/// `""` — the callers treat "failed" and "empty" identically (fail-open).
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
        %error,
        "Request failed for robots.txt fetch"
      );
      return String::new();
    }
  };

  let status = response.status();
  if status.is_success() {
    return response.text().await.unwrap_or_default();
  }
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

/// `${urlObj.protocol}//${urlObj.host}/robots.txt` for parseable URLs, the
/// crawler's derivation.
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

  fn internal(check_robots: Option<bool>) -> InternalOptions {
    InternalOptions {
      check_robots,
      ..InternalOptions::default()
    }
  }

  #[test]
  fn should_check_robots_reads_the_context_signal() {
    assert!(!should_check_robots(&InternalOptions::default()));
    assert!(!should_check_robots(&internal(Some(false))));
    assert!(should_check_robots(&internal(Some(true))));
  }

  #[test]
  fn disallowed_url_denies_with_the_original_reason() {
    let failure = check_url_against_robots(
      "https://example.com/blocked/page",
      "User-agent: *\nDisallow: /blocked\nAllow: /\n",
      None,
    );
    assert!(matches!(
      failure,
      Err(ScrapeFailure::CrawlDenial {
        reason,
        robots_blocked_url,
      }) if reason == "URL blocked by robots.txt"
        && robots_blocked_url.as_deref() == Some("https://example.com/blocked/page")
    ));
  }

  #[test]
  fn allowed_urls_pass() {
    assert!(
      check_url_against_robots(
        "https://example.com/ok",
        "User-agent: *\nDisallow: /blocked\n",
        None
      )
      .is_ok()
    );
  }

  #[test]
  fn trailing_slash_rules_block_the_bare_path() {
    // `Disallow: /path/` must also block a request for `/path`.
    assert!(
      check_url_against_robots(
        "https://example.com/path",
        "User-agent: *\nDisallow: /path/\n",
        None
      )
      .is_err()
    );
  }

  #[test]
  fn empty_and_unparseable_robots_fail_open() {
    assert!(check_url_against_robots("https://example.com/any", "", None).is_ok());
    assert!(
      check_url_against_robots(
        "https://example.com/any",
        "Invalid robots.txt content with \u{7f} malformed syntax",
        None
      )
      .is_ok()
    );
  }

  #[test]
  fn custom_user_agent_rules_apply() {
    let robots_txt = "User-agent: *\nAllow: /\n\nUser-agent: CustomBot\nDisallow: /";
    assert!(check_url_against_robots("https://example.com/page", robots_txt, None).is_ok());
    assert!(
      check_url_against_robots("https://example.com/page", robots_txt, Some("CustomBot")).is_err()
    );
  }

  #[test]
  fn robots_txt_url_derives_from_the_origin() {
    assert_eq!(
      robots_txt_url_for("https://example.com:8443/some/page?q=1"),
      "https://example.com:8443/robots.txt"
    );
    assert_eq!(
      robots_txt_url_for("https://example.com"),
      "https://example.com/robots.txt"
    );
    assert_eq!(robots_txt_url_for("not a url"), "/robots.txt");
  }
}
