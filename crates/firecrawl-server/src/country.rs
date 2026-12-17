//! `RESTRICTED_COUNTRIES`, ported from `restrictedOptionsCountryCheck` in
//! `routes/shared.ts`: callers in those countries may scrape, but not with
//! custom headers or browser actions. The country comes from a local MMDB
//! file (`GEOIP_COUNTRY_DB`), so no address leaves the server.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::StatusCode;
use axum::http::request::Parts;
use firecrawl_types::Config;
use serde::Deserialize;
use serde_json::Value;

use crate::middleware::ApiError;
use crate::state::AppState;

/// The country database, loaded when `RESTRICTED_COUNTRIES` is set.
pub type CountryDb = maxminddb::Reader<Vec<u8>>;

/// Loads the database the restriction needs. A missing or broken file is an
/// error: the server must not start with a restriction it cannot enforce.
pub fn load_country_db(config: &Config) -> Result<Option<CountryDb>, String> {
  if config.restricted_countries.is_empty() {
    return Ok(None);
  }
  let path = config
    .geoip_country_db
    .as_deref()
    .ok_or("RESTRICTED_COUNTRIES needs GEOIP_COUNTRY_DB, the path of a country MMDB file")?;
  let bytes = std::fs::read(path).map_err(|error| format!("GEOIP_COUNTRY_DB {path}: {error}"))?;
  maxminddb::Reader::from_source(bytes)
    .map(Some)
    .map_err(|error| format!("GEOIP_COUNTRY_DB {path}: {error}"))
}

/// `req.ip`: the caller's address. `EXPRESS_TRUST_PROXY` says how many
/// proxies in front of the server to believe about it.
#[derive(Debug)]
pub struct ClientIp(Option<IpAddr>);

impl FromRequestParts<Arc<AppState>> for ClientIp {
  type Rejection = std::convert::Infallible;

  async fn from_request_parts(
    parts: &mut Parts,
    state: &Arc<AppState>,
  ) -> Result<Self, Self::Rejection> {
    let peer = parts
      .extensions
      .get::<ConnectInfo<SocketAddr>>()
      .map(|ConnectInfo(address)| address.ip());
    let forwarded: Vec<&str> = parts
      .headers
      .get_all("x-forwarded-for")
      .iter()
      .filter_map(|value| value.to_str().ok())
      .flat_map(|value| value.split(','))
      .map(str::trim)
      .collect();
    Ok(Self(client_ip(
      peer,
      &forwarded,
      state.config.express_trust_proxy,
    )))
  }
}

/// Walks from the connection back through `X-Forwarded-For`, one step per
/// trusted proxy. Anything further left may be made up by the caller.
fn client_ip(peer: Option<IpAddr>, forwarded: &[&str], trusted_proxies: usize) -> Option<IpAddr> {
  let mut ip = peer?;
  for hop in forwarded.iter().rev().take(trusted_proxies) {
    match hop.parse() {
      Ok(address) => ip = address,
      Err(_) => break,
    }
  }
  Some(ip.to_canonical())
}

/// Refuses restricted options from a restricted country. An address the
/// database does not know is let through, like the original.
pub fn check_country(state: &AppState, ip: &ClientIp, body: &Value) -> Result<(), ApiError> {
  let (Some(db), Some(ip)) = (state.country_db.as_ref(), ip.0) else {
    return Ok(());
  };
  if !has_restricted_options(body) {
    return Ok(());
  }
  let Some(country) = country_of(db, ip) else {
    tracing::warn!(%ip, "IP address country data not found");
    return Ok(());
  };
  if !state.config.restricted_countries.contains(&country) {
    return Ok(());
  }
  tracing::warn!(%ip, country, "Denied access to restricted country");
  Err(ApiError::Plain {
    status: StatusCode::FORBIDDEN,
    message: "Use of headers, actions, the agent, and browser/interact sessions is not allowed by default in your country. Please check your server configuration.".to_string(),
  })
}

/// `hasRestrictedBodyOptions`: actions or non-empty headers, at the top level
/// or under `scrapeOptions`.
fn has_restricted_options(body: &Value) -> bool {
  let restricted = |options: &Value| {
    let actions = options
      .get("actions")
      .is_some_and(|actions| !actions.is_null());
    let headers = options.get("headers").and_then(Value::as_object);
    actions || headers.is_some_and(|headers| !headers.is_empty())
  };
  restricted(body) || body.get("scrapeOptions").is_some_and(restricted)
}

/// Reads both common layouts: MaxMind's `country.iso_code` and the flat
/// `country_code` of ip-location-db.
fn country_of(db: &CountryDb, ip: IpAddr) -> Option<String> {
  #[derive(Deserialize)]
  struct Country {
    iso_code: Option<String>,
  }
  #[derive(Deserialize)]
  struct Record {
    country_code: Option<String>,
    country: Option<Country>,
  }
  let record: Record = db.lookup(ip).ok()?.decode().ok()??;
  record.country_code.or_else(|| record.country?.iso_code)
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn only_headers_and_actions_are_restricted() {
    assert!(has_restricted_options(&json!({ "headers": { "a": "b" } })));
    assert!(has_restricted_options(
      &json!({ "scrapeOptions": { "actions": [] } })
    ));
    assert!(!has_restricted_options(
      &json!({ "url": "x", "headers": {} })
    ));
    assert!(!has_restricted_options(
      &json!({ "scrapeOptions": { "waitFor": 1 } })
    ));
  }

  #[test]
  fn forwarded_addresses_count_only_behind_trusted_proxies() {
    let peer = "10.0.0.1".parse().ok();
    let forwarded = ["6.6.6.6", "203.0.113.7", "10.0.0.2"];
    let ip = |trusted| client_ip(peer, &forwarded, trusted).map(|ip| ip.to_string());
    assert_eq!(ip(0).as_deref(), Some("10.0.0.1"));
    assert_eq!(ip(1).as_deref(), Some("10.0.0.2"));
    assert_eq!(ip(2).as_deref(), Some("203.0.113.7"));
    assert_eq!(client_ip(None, &forwarded, 2), None);
  }

  #[test]
  fn a_restriction_without_a_database_is_an_error() {
    let mut config = Config::from_env();
    config.restricted_countries = Vec::new();
    assert!(load_country_db(&config).is_ok_and(|db| db.is_none()));
    config.restricted_countries = vec!["XX".to_string()];
    config.geoip_country_db = None;
    assert!(load_country_db(&config).is_err());
    config.geoip_country_db = Some("no-such-file.mmdb".to_string());
    assert!(load_country_db(&config).is_err());
  }
}
