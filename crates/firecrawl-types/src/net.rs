//! Outbound HTTP safety: the SSRF guard and proxy wiring every client that
//! fetches caller-supplied URLs shares. Ported from
//! `scraper/scrapeURL/engines/utils/safeFetch.ts`; the address tables come
//! from `apps/local/src/guard.rs`.
//!
//! [`GuardedClient`] checks a URL before dispatch (the only place an IP
//! literal is seen), on every redirect hop, and at DNS resolution, so a
//! hostname cannot point at a private address.

use std::error::Error as StdError;
use std::net::SocketAddr;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rustls_platform_verifier::BuilderVerifierExt;
use url::{Host, Url};

use crate::Config;

/// `InsecureConnectionError`'s message, which guard refusals start with.
pub const INSECURE_CONNECTION: &str = "Connection violated security rules.";

/// `metadata.google.internal` and friends, from guard.rs's `hostname_is_local`.
fn hostname_is_local(host: &str) -> bool {
  let host = host.trim_end_matches('.').to_ascii_lowercase();
  host == "localhost"
    || host.ends_with(".localhost")
    || host.ends_with(".local")
    || host.ends_with(".internal")
    || host == "metadata"
    || host == "metadata.google.internal"
}

/// The `100.100.100.200` Alibaba metadata address, from guard.rs.
fn v4_is_metadata_or_link_local(ip: std::net::Ipv4Addr) -> bool {
  ip.is_link_local() || ip.octets() == [100, 100, 100, 200]
}

/// The private-range table of guard.rs's `v4_is_private`.
fn v4_is_private(ip: std::net::Ipv4Addr) -> bool {
  let [a, b, c, _] = ip.octets();
  ip.is_loopback()
    || ip.is_private()
    || ip.is_unspecified()
    || ip.is_broadcast()
    || ip.is_multicast()
    || ip.is_documentation()
    // 100.64.0.0/10 carrier-grade NAT
    || (a == 100 && (b & 0b1100_0000) == 64)
    // 192.0.0.0/24 IETF protocol assignments
    || (a == 192 && b == 0 && c == 0)
    // 198.18.0.0/15 benchmarking
    || (a == 198 && (b & 0b1111_1110) == 18)
    // 240.0.0.0/4 reserved and 0.0.0.0/8
    || a >= 240
    || a == 0
}

/// guard.rs's `v6_embedded_v4`: NAT64, IPv4-mapped and -compatible forms.
fn v6_embedded_v4(ip: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
  if let Some(v4) = ip.to_ipv4_mapped() {
    return Some(v4);
  }
  let [a, b, c, d, e, f, g, h] = ip.segments();
  let nat64 = a == 0x64 && b == 0xff9b && [c, d, e, f].iter().all(|x| *x == 0);
  let compatible = [a, b, c, d, e, f].iter().all(|x| *x == 0) && (g != 0 || h > 1);
  if nat64 || compatible {
    let [g_hi, g_lo] = g.to_be_bytes();
    let [h_hi, h_lo] = h.to_be_bytes();
    return Some(std::net::Ipv4Addr::new(g_hi, g_lo, h_hi, h_lo));
  }
  None
}

fn v6_is_link_local(ip: std::net::Ipv6Addr) -> bool {
  let [first, ..] = ip.segments();
  (first & 0xffc0) == 0xfe80
}

/// The private-range table of guard.rs's `v6_is_private`.
fn v6_is_private(ip: std::net::Ipv6Addr) -> bool {
  let [a, b, ..] = ip.segments();
  ip.is_loopback()
    || ip.is_unspecified()
    || ip.is_multicast()
    // fc00::/7 unique local
    || (a & 0xfe00) == 0xfc00
    // fec0::/10 site-local (deprecated)
    || (a & 0xffc0) == 0xfec0
    // 2001:db8::/32 documentation
    || (a == 0x2001 && b == 0x0db8)
    || (a == 0x64 && b == 0xff9b && ip.segments().get(2) == Some(&1))
}

/// Addresses nobody may reach, whatever the policy (guard.rs).
fn ip_always_blocked(ip: std::net::IpAddr) -> bool {
  match ip {
    std::net::IpAddr::V4(v4) => v4_is_metadata_or_link_local(v4),
    std::net::IpAddr::V6(v6) => match v6_embedded_v4(v6) {
      Some(v4) => v4_is_metadata_or_link_local(v4),
      None => v6_is_link_local(v6),
    },
  }
}

/// Addresses that are not on the public internet (guard.rs).
fn ip_is_private(ip: std::net::IpAddr) -> bool {
  match ip {
    std::net::IpAddr::V4(v4) => v4_is_private(v4) || v4_is_metadata_or_link_local(v4),
    std::net::IpAddr::V6(v6) => match v6_embedded_v4(v6) {
      Some(v4) => v4_is_private(v4) || v4_is_metadata_or_link_local(v4),
      None => v6_is_private(v6) || v6_is_link_local(v6),
    },
  }
}

/// guard.rs's `check_ip` under the always-public policy:
/// `allow_local` is the service's `ALLOW_LOCAL_WEBHOOKS` opt-in.
pub fn check_ip(ip: std::net::IpAddr, allow_local: bool) -> Result<(), String> {
  if ip_always_blocked(ip) {
    return Err(format!(
      "{ip} is a link-local or metadata address and is never reachable"
    ));
  }
  if !allow_local && ip_is_private(ip) {
    return Err(format!(
      "{ip} is a private address; private targets are off"
    ));
  }
  Ok(())
}

/// The URL half of guard.rs's `check_url`: scheme, embedded credentials, IP
/// literals and local hostnames.
pub fn check_url_target(url: &Url, allow_local: bool) -> Result<(), String> {
  if !matches!(url.scheme(), "http" | "https") {
    return Err(format!(
      "unsupported URL scheme '{}': only http and https are fetched",
      url.scheme()
    ));
  }
  if !url.username().is_empty() || url.password().is_some() {
    return Err("URLs with embedded credentials are not fetched".to_string());
  }
  match url.host() {
    None => Err("URL has no host".to_string()),
    Some(Host::Ipv4(ip)) => check_ip(std::net::IpAddr::V4(ip), allow_local),
    Some(Host::Ipv6(ip)) => check_ip(std::net::IpAddr::V6(ip), allow_local),
    Some(Host::Domain(name)) => {
      if !allow_local && hostname_is_local(name) {
        return Err(format!(
          "'{name}' is a local hostname; private targets are off"
        ));
      }
      if ["metadata.google.internal", "metadata.goog"]
        .iter()
        .any(|host| name.trim_end_matches('.').eq_ignore_ascii_case(host))
      {
        return Err("cloud metadata endpoints are never reachable".to_string());
      }
      Ok(())
    }
  }
}

/// The resolved-address half of the guard: a hostname that resolves, or fails
/// to resolve, to anything but public unicast is refused.
pub async fn check_host_resolution(host: &str, allow_local: bool) -> Result<(), String> {
  if allow_local {
    return Ok(());
  }
  resolve_allowed(host, allow_local).await.map(|_| ())
}

/// [`check_url_target`] plus [`check_host_resolution`]: everything that can be
/// said about a target before connecting to it.
pub async fn check_target(url: &Url, allow_local: bool) -> Result<(), String> {
  check_url_target(url, allow_local)?;
  match url.host() {
    Some(Host::Domain(host)) => check_host_resolution(host, allow_local).await,
    _ => Ok(()),
  }
}

/// The addresses of `host` (port 0), refused when any of them is off limits.
pub async fn resolve_allowed(host: &str, allow_local: bool) -> Result<Vec<SocketAddr>, String> {
  let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, 0))
    .await
    .map_err(|error| format!("dns lookup failed for '{host}': {error}"))?
    .collect();
  for address in &addresses {
    check_ip(address.ip(), allow_local)
      .map_err(|reason| format!("{INSECURE_CONNECTION} {reason}"))?;
  }
  Ok(addresses)
}

/// Keep successful answers scoped to the guarded client. Never share DNS
/// entries with a client whose local-network policy could be different.
#[derive(Default, Debug)]
struct DnsCache {
  entries: std::collections::HashMap<String, (std::time::Instant, Vec<SocketAddr>)>,
}

impl DnsCache {
  fn get(&self, host: &str, now: std::time::Instant) -> Option<Vec<SocketAddr>> {
    let (saved, addresses) = self.entries.get(host)?;
    (now.saturating_duration_since(*saved).as_secs() < 5).then(|| addresses.clone())
  }

  fn remember(&mut self, host: &str, addresses: &[SocketAddr], now: std::time::Instant) {
    if addresses.is_empty() || addresses.len() > 32 {
      return;
    }
    if self.entries.len() >= 128 {
      self
        .entries
        .retain(|_, (saved, _)| now.saturating_duration_since(*saved).as_secs() < 5);
    }
    if self.entries.len() < 128 {
      self
        .entries
        .insert(host.to_string(), (now, addresses.to_vec()));
    }
  }
}

#[derive(Debug)]
struct GuardedResolver {
  allow_local: bool,
  cache: std::sync::Arc<std::sync::Mutex<DnsCache>>,
}

impl Resolve for GuardedResolver {
  fn resolve(&self, name: Name) -> Resolving {
    let allow_local = self.allow_local;
    let cache = self.cache.clone();
    Box::pin(async move {
      let host = name.as_str();
      let cached = cache
        .lock()
        .ok()
        .and_then(|c| c.get(host, std::time::Instant::now()));
      let addresses = if let Some(addresses) = cached {
        for addr in &addresses {
          check_ip(addr.ip(), allow_local)
            .map_err(|reason| format!("{INSECURE_CONNECTION} {reason}"))?;
        }
        addresses
      } else {
        let addresses = resolve_allowed(host, allow_local).await?;
        if let Ok(mut c) = cache.lock() {
          c.remember(host, &addresses, std::time::Instant::now());
        }
        addresses
      };
      Ok(Box::new(addresses.into_iter()) as Addrs)
    })
  }
}

/// An HTTP client for caller-supplied URLs. Every request is checked before
/// dispatch, and redirects and DNS answers are checked inside the client.
#[derive(Debug, Clone)]
pub struct GuardedClient {
  client: reqwest::Client,
  allow_local: bool,
}

impl GuardedClient {
  /// Builds the client from the deployment's proxy settings and its
  /// `ALLOW_LOCAL_WEBHOOKS` opt-out; `configure` adds the caller's own
  /// timeouts and headers.
  pub fn new(
    config: &Config,
    max_redirects: usize,
    skip_tls_verification: bool,
    configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
  ) -> Self {
    let allow_local = config.allow_local_webhooks;
    let builder =
      reqwest::Client::builder().redirect(reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > max_redirects {
          return attempt.error("too many redirects");
        }
        match check_url_target(attempt.url(), allow_local) {
          Ok(()) => attempt.follow(),
          Err(reason) => attempt.error(format!("{INSECURE_CONNECTION} {reason}")),
        }
      }));
    let builder = match proxy_from_config(config) {
      // The proxy resolves the destination, and its own address is commonly
      // private, so the resolver guard would only break it.
      Some(proxy) => builder.proxy(proxy),
      None => builder.dns_resolver(GuardedResolver {
        allow_local,
        cache: Default::default(),
      }),
    };
    let builder = match shared_tls() {
      Some(tls) if !skip_tls_verification => builder.tls_backend_preconfigured(tls),
      _ => builder.danger_accept_invalid_certs(skip_tls_verification),
    };
    let client = configure(builder).build().unwrap_or_else(|error| {
      tracing::error!(%error, "Failed to build the guarded HTTP client");
      unreachable_client()
    });
    Self {
      client,
      allow_local,
    }
  }

  /// Starts a GET, or says why the target is refused.
  pub fn get(&self, url: &str) -> Result<reqwest::RequestBuilder, String> {
    self.request(reqwest::Method::GET, url)
  }

  /// Starts a request, or says why the target is refused.
  pub fn request(
    &self,
    method: reqwest::Method,
    url: &str,
  ) -> Result<reqwest::RequestBuilder, String> {
    let refused = |reason: String| format!("{INSECURE_CONNECTION} {reason}");
    let parsed = Url::parse(url).map_err(|error| refused(error.to_string()))?;
    check_url_target(&parsed, self.allow_local).map_err(refused)?;
    Ok(self.client.request(method, parsed))
  }
}

/// The TLS setup of every guarded client. Building one reads and parses all of
/// the system's root certificates, which is too slow to do for each scrape.
fn shared_tls() -> Option<rustls::ClientConfig> {
  static TLS: std::sync::OnceLock<Option<rustls::ClientConfig>> = std::sync::OnceLock::new();
  TLS
    .get_or_init(|| {
      let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
      let built = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(BuilderVerifierExt::with_platform_verifier)
        .map(|builder| builder.with_no_client_auth());
      match built {
        Ok(mut tls) => {
          // reqwest leaves a config it is handed alone, so HTTP/2 is offered here.
          tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
          Some(tls)
        }
        Err(error) => {
          tracing::warn!(%error, "Could not share the TLS setup; clients build their own");
          None
        }
      }
    })
    .clone()
}

/// Stands in when the guarded client cannot be built: everything goes to the
/// discard port, so a build failure never yields an unguarded client.
fn unreachable_client() -> reqwest::Client {
  let mut builder = reqwest::Client::builder();
  if let Ok(proxy) = reqwest::Proxy::all("http://127.0.0.1:9") {
    builder = builder.proxy(proxy);
  }
  builder.build().unwrap_or_default()
}

/// `PROXY_SERVER` / `PROXY_USERNAME` / `PROXY_PASSWORD`, like
/// `createBaseAgent`: the scheme defaults to http and the password may be
/// absent.
fn proxy_from_config(config: &Config) -> Option<reqwest::Proxy> {
  let server = config.proxy_server.as_deref()?;
  let server = if server.contains("://") {
    server.to_string()
  } else {
    format!("http://{server}")
  };
  match reqwest::Proxy::all(&server) {
    Ok(proxy) => Some(match config.proxy_username.as_deref() {
      Some(username) => proxy.basic_auth(
        username,
        config.proxy_password.as_deref().unwrap_or_default(),
      ),
      None => proxy,
    }),
    Err(_) => {
      // The URL may embed credentials, so it stays out of the log.
      tracing::warn!("Invalid PROXY_SERVER, continuing without a proxy");
      None
    }
  }
}

/// The causes behind an error, joined. `reqwest::Error` displays only its
/// kind and the URL; the DNS, TLS and guard reasons are in its sources.
pub fn error_causes(error: &(dyn StdError + 'static)) -> String {
  let mut causes = Vec::new();
  let mut source = error.source();
  while let Some(cause) = source {
    causes.push(cause.to_string());
    source = cause.source();
  }
  causes.join(": ")
}

/// A URL safe to log: credentials are masked, unparseable input is hidden.
pub fn redact_url(url: &str) -> String {
  let Ok(mut parsed) = Url::parse(url) else {
    return "<invalid url>".to_string();
  };
  if parsed.password().is_some() {
    let _ = parsed.set_password(Some("***"));
  }
  parsed.to_string()
}

#[cfg(test)]
mod tests {
  #[test]
  fn client_dns_entries_expire_and_remain_bounded() {
    let mut cache = super::DnsCache::default();
    let first = std::time::Instant::now();
    let end = first
      .checked_add(std::time::Duration::from_secs(5))
      .expect("test instant");
    let addresses = [std::net::SocketAddr::from(([1, 1, 1, 1], 0))];
    cache.remember("empty", &[], first);
    assert!(cache.get("empty", first).is_none());
    for i in 0..150 {
      cache.remember(&i.to_string(), &addresses, first);
    }
    assert_eq!(cache.entries.len(), 128);
    assert_eq!(cache.get("0", first).as_deref(), Some(addresses.as_slice()));
    assert!(cache.get("0", end).is_none());
    cache.remember("new", &addresses, end);
    assert_eq!(cache.entries.len(), 1);
  }
  use super::*;

  fn target(url: &str) -> Url {
    Url::parse(url).expect("a valid test URL")
  }

  #[test]
  fn guard_blocks_private_and_metadata_targets() {
    for url in [
      "http://127.0.0.1/",
      "http://10.0.0.5/",
      "http://192.168.1.1/",
      "http://172.16.0.1/",
      "http://[::1]/",
      "http://[fd00::1]/",
      "http://[::ffff:127.0.0.1]/",
      "http://0.0.0.0/",
      "http://100.64.0.1/",
      "http://100.100.100.200/latest/meta-data/",
      "http://localhost:3000/",
      "http://printer.local/",
      "http://service.internal/",
      "http://metadata.google.internal/",
      "https://user:pw@example.com/",
      "ftp://example.com/",
    ] {
      assert!(
        check_url_target(&target(url), false).is_err(),
        "{url} should be blocked"
      );
    }
    assert!(check_url_target(&target("https://example.com/a"), false).is_ok());
    assert!(check_url_target(&target("http://93.184.216.34/"), false).is_ok());
  }

  #[test]
  fn guard_allows_local_when_opted_in_but_never_metadata() {
    assert!(check_url_target(&target("http://127.0.0.1:3000/"), true).is_ok());
    assert!(check_url_target(&target("http://192.168.1.10/"), true).is_ok());
    for url in [
      "http://169.254.169.254/latest/meta-data/",
      "http://100.100.100.200/",
      "http://[fe80::1]/",
      "http://metadata.google.internal/",
    ] {
      assert!(
        check_url_target(&target(url), true).is_err(),
        "{url} should always be blocked"
      );
    }
  }

  #[test]
  fn v6_embedded_v4_unwraps_mapped_addresses() {
    let mapped: std::net::Ipv6Addr = "::ffff:169.254.169.254".parse().expect("a valid v6");
    assert_eq!(
      v6_embedded_v4(mapped),
      Some(
        "169.254.169.254"
          .parse::<std::net::Ipv4Addr>()
          .expect("a valid v4")
      )
    );
    let nat64: std::net::Ipv6Addr = "64:ff9b::7f00:1".parse().expect("a valid v6");
    assert!(v6_embedded_v4(nat64).is_some());
    let plain: std::net::Ipv6Addr = "2001:4860:4860::8888".parse().expect("a valid v6");
    assert_eq!(v6_embedded_v4(plain), None);
  }

  #[test]
  fn redact_url_masks_the_password() {
    assert_eq!(
      redact_url("redis://:secret@host:6379"),
      "redis://:***@host:6379"
    );
    assert_eq!(redact_url("redis://host:6379"), "redis://host:6379");
    assert_eq!(redact_url("not a url secret"), "<invalid url>");
  }

  #[test]
  fn guarded_client_refuses_private_targets_before_dispatch() {
    let mut config = Config::from_env();
    config.allow_local_webhooks = false;
    let client = GuardedClient::new(&config, 20, false, |builder| builder);
    assert!(client.get("http://127.0.0.1:8080/").is_err());
    assert!(
      client
        .get("http://169.254.169.254/latest/meta-data/")
        .is_err()
    );
    assert!(client.get("https://example.com/").is_ok());
  }

  #[tokio::test]
  async fn resolver_refuses_names_that_point_at_loopback() {
    let refused = resolve_allowed("localhost", false).await;
    assert!(refused.is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)));
    assert!(resolve_allowed("localhost", true).await.is_ok());
  }
}
