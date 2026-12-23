//! Outbound HTTP safety: the SSRF guard and proxy wiring every client that
//! fetches caller-supplied URLs shares. Ported from
//! `scraper/scrapeURL/engines/utils/safeFetch.ts`; the address tables come
//! from `apps/local/src/guard.rs`.
//!
//! [`GuardedClient`] checks a URL before dispatch (the only place an IP
//! literal is seen), on every redirect hop, at DNS resolution, and by a local
//! hostname preflight before a request is handed to a proxy, so a hostname
//! cannot point at a private or metadata address. With `PROXY_SERVER`
//! configured, redirects are followed by [`GuardedClient`] itself so every
//! `Location` hostname is resolved and validated locally before the proxy
//! receives the next hop. The configured proxy itself remains trusted to
//! connect to the validated target; see [`GuardedClient`].

use std::collections::HashMap;
use std::error::Error as StdError;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rustls_platform_verifier::BuilderVerifierExt;
use serde::Serialize;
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
/// to resolve, to anything but allowed unicast is refused. `allow_local`
/// widens the policy to private and loopback addresses, never to link-local
/// or cloud metadata addresses.
pub async fn check_host_resolution(host: &str, allow_local: bool) -> Result<(), String> {
  check_host_resolution_with(host, allow_local, &SystemDnsLookup).await
}

async fn check_host_resolution_with(
  host: &str,
  allow_local: bool,
  lookup: &dyn DnsLookup,
) -> Result<(), String> {
  resolve_with_lookup(host, allow_local, lookup)
    .await
    .map(|_| ())
}

async fn check_target_with(
  url: &Url,
  allow_local: bool,
  lookup: &dyn DnsLookup,
) -> Result<(), String> {
  check_url_target(url, allow_local)?;
  match url.host() {
    Some(Host::Domain(host)) => check_host_resolution_with(host, allow_local, lookup).await,
    _ => Ok(()),
  }
}

/// [`check_url_target`] plus [`check_host_resolution`]: everything that can be
/// said about a target before connecting to it.
pub async fn check_target(url: &Url, allow_local: bool) -> Result<(), String> {
  check_target_with(url, allow_local, &SystemDnsLookup).await
}

/// A DNS answer with the lifetime its source gave it. `cacheable-lookup`
/// caches each answer until the TTL the resolver returned; the guarded
/// resolver keeps the same contract, shared service-wide instead of per
/// client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsResolution {
  pub addresses: Vec<SocketAddr>,
  pub ttl: Duration,
}

/// How long a system-resolver answer is cached. `tokio::net::lookup_host`
/// does not expose the record TTL, so the system backend falls back to the
/// same bounded window the previous per-client cache used. A lookup backend
/// that sees the authoritative TTL returns it in [`DnsResolution::ttl`].
pub const SYSTEM_DNS_TTL: Duration = Duration::from_secs(5);

const MAX_DNS_CACHE_ENTRIES: usize = 128;
const MAX_DNS_TTL: Duration = Duration::from_secs(60 * 60);

/// A pluggable DNS lookup used by [`SharedDnsCache`]. The production backend
/// resolves through the operating system; tests inject controlled answers
/// with explicit TTLs.
pub trait DnsLookup: Send + Sync {
  fn lookup<'a>(
    &'a self,
    host: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<DnsResolution, String>> + Send + 'a>>;
}

/// The operating system resolver.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDnsLookup;

impl DnsLookup for SystemDnsLookup {
  fn lookup<'a>(
    &'a self,
    host: &'a str,
  ) -> Pin<Box<dyn Future<Output = Result<DnsResolution, String>> + Send + 'a>> {
    Box::pin(async move {
      let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|error| format!("dns lookup failed for '{host}': {error}"))?
        .collect();
      Ok(DnsResolution {
        addresses,
        ttl: SYSTEM_DNS_TTL,
      })
    })
  }
}

/// The addresses of `host` (port 0), refused when any of them is off limits.
pub async fn resolve_allowed(host: &str, allow_local: bool) -> Result<Vec<SocketAddr>, String> {
  resolve_with_lookup(host, allow_local, &SystemDnsLookup).await
}

async fn resolve_with_lookup(
  host: &str,
  allow_local: bool,
  lookup: &dyn DnsLookup,
) -> Result<Vec<SocketAddr>, String> {
  let resolution = lookup.lookup(host).await?;
  guard_addresses(&resolution.addresses, allow_local)
}

fn guard_addresses(addresses: &[SocketAddr], allow_local: bool) -> Result<Vec<SocketAddr>, String> {
  if addresses.is_empty() {
    return Err("dns lookup returned no addresses".to_string());
  }
  for address in addresses {
    check_ip(address.ip(), allow_local)
      .map_err(|reason| format!("{INSECURE_CONNECTION} {reason}"))?;
  }
  Ok(addresses.to_vec())
}

#[derive(Debug, Clone)]
struct CacheEntry {
  addresses: Vec<SocketAddr>,
  expires_at: Instant,
}

/// Service-wide DNS cache shared by every guarded client. Entries are scoped
/// by `(host, allow_local)` so a private answer resolved for an opted-in
/// client can never be handed to a client that forbids local targets, and
/// every cached answer is re-checked against the caller's policy on read.
#[derive(Debug, Default)]
pub struct SharedDnsCache {
  entries: Mutex<HashMap<(String, bool), CacheEntry>>,
}

impl SharedDnsCache {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn len(&self) -> usize {
    self
      .entries
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .len()
  }

  pub fn clear(&self) {
    self
      .entries
      .lock()
      .unwrap_or_else(|poison| poison.into_inner())
      .clear();
  }

  /// Resolves `host` under `allow_local`, reusing a live cached answer until
  /// its TTL expires. Expired entries force a fresh lookup; a fresh answer
  /// that violates the guard is rejected and never cached.
  pub async fn resolve(
    &self,
    host: &str,
    allow_local: bool,
    lookup: &dyn DnsLookup,
  ) -> Result<Vec<SocketAddr>, String> {
    let key = (host.trim_end_matches('.').to_ascii_lowercase(), allow_local);
    let now = Instant::now();
    {
      let mut entries = self
        .entries
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
      if let Some(entry) = entries.get(&key) {
        if entry.expires_at > now {
          let addresses = entry.addresses.clone();
          drop(entries);
          return guard_addresses(&addresses, allow_local);
        }
        entries.remove(&key);
      }
    }

    let resolution = lookup.lookup(&key.0).await?;
    let addresses = guard_addresses(&resolution.addresses, allow_local)?;
    if addresses.len() > 32 {
      return Ok(addresses);
    }
    let ttl = resolution.ttl.min(MAX_DNS_TTL);
    if ttl.is_zero() {
      return Ok(addresses);
    }
    let now = Instant::now();
    let mut entries = self
      .entries
      .lock()
      .unwrap_or_else(|poison| poison.into_inner());
    entries.retain(|_, entry| entry.expires_at > now);
    if entries.len() >= MAX_DNS_CACHE_ENTRIES {
      if let Some(oldest) = entries
        .iter()
        .min_by_key(|(_, entry)| entry.expires_at)
        .map(|(key, _)| key.clone())
      {
        entries.remove(&oldest);
      }
    }
    entries.insert(
      key,
      CacheEntry {
        addresses: addresses.clone(),
        expires_at: now + ttl,
      },
    );
    Ok(addresses)
  }
}

/// The one DNS cache every guarded client shares, like the singleton
/// `cacheableLookup` installed on the process's HTTP agents.
pub fn shared_dns_cache() -> Arc<SharedDnsCache> {
  static SHARED: OnceLock<Arc<SharedDnsCache>> = OnceLock::new();
  Arc::clone(SHARED.get_or_init(|| Arc::new(SharedDnsCache::new())))
}

/// The resolver reqwest asks for every connection: guarded, TTL-cached, and
/// shared across clients with the same local-target policy.
#[derive(Clone)]
pub struct GuardedResolver {
  allow_local: bool,
  cache: Arc<SharedDnsCache>,
  lookup: Arc<dyn DnsLookup>,
}

impl std::fmt::Debug for GuardedResolver {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("GuardedResolver")
      .field("allow_local", &self.allow_local)
      .finish()
  }
}

impl GuardedResolver {
  pub fn new(allow_local: bool, cache: Arc<SharedDnsCache>, lookup: Arc<dyn DnsLookup>) -> Self {
    Self {
      allow_local,
      cache,
      lookup,
    }
  }

  pub fn shared(allow_local: bool) -> Self {
    Self::new(allow_local, shared_dns_cache(), Arc::new(SystemDnsLookup))
  }

  pub async fn resolve_guarded(&self, host: &str) -> Result<Vec<SocketAddr>, String> {
    self
      .cache
      .resolve(host, self.allow_local, self.lookup.as_ref())
      .await
  }
}

impl Resolve for GuardedResolver {
  fn resolve(&self, name: Name) -> Resolving {
    let allow_local = self.allow_local;
    let cache = Arc::clone(&self.cache);
    let lookup = Arc::clone(&self.lookup);
    Box::pin(async move {
      let addresses = cache
        .resolve(name.as_str(), allow_local, lookup.as_ref())
        .await?;
      Ok(Box::new(addresses.into_iter()) as Addrs)
    })
  }
}

/// An HTTP client for caller-supplied URLs. Every request is checked before
/// dispatch (including a local DNS resolution of the target hostname), and
/// redirects and DNS answers are checked inside the client.
///
/// When `PROXY_SERVER` is configured, reqwest hands the request to the proxy,
/// which resolves the destination itself. The target hostname is still
/// resolved and validated locally before dispatch, but the connection is then
/// made by the proxy: pinning the connection to the validated address is not
/// possible through an HTTP proxy, so the configured proxy is trusted to
/// connect to that validated target (and enforce its own egress policy). A
/// DNS answer that changes between our preflight and the proxy's lookup is
/// inside that trusted-proxy boundary. Redirects are different: reqwest's
/// synchronous redirect policy cannot resolve a `Location` hostname, so with a
/// proxy the client disables reqwest's automatic redirects and follows them
/// itself, resolving and validating each hop through the guarded resolver
/// before the next request is handed to the proxy.
#[derive(Debug, Clone)]
pub struct GuardedClient {
  client: Option<reqwest::Client>,
  allow_local: bool,
  resolver: GuardedResolver,
  /// Set when `PROXY_SERVER` is active: redirects are followed by the client
  /// itself so every hop is DNS-validated locally.
  manual_redirects: bool,
  max_redirects: usize,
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
    let resolver = GuardedResolver::shared(config.allow_local_webhooks);
    Self::with_resolver(
      config,
      max_redirects,
      skip_tls_verification,
      resolver,
      configure,
    )
  }

  /// Like [`GuardedClient::new`], with an explicit guarded resolver. Tests use
  /// this to inject controlled DNS answers; production callers normally use
  /// [`GuardedClient::new`].
  pub fn with_resolver(
    config: &Config,
    max_redirects: usize,
    skip_tls_verification: bool,
    resolver: GuardedResolver,
    configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
  ) -> Self {
    let allow_local = resolver.allow_local;
    let proxy = proxy_from_config(config);
    let manual_redirects = proxy.is_some();
    let builder = reqwest::Client::builder();
    let builder = if manual_redirects {
      // The proxy resolves destination hostnames, so reqwest's synchronous
      // redirect policy would only see `check_url_target` (IP literals and
      // known metadata names). Follow redirects in `send_request` instead,
      // where each Location can be resolved and validated asynchronously.
      builder.redirect(reqwest::redirect::Policy::none())
    } else {
      builder.redirect(reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > max_redirects {
          return attempt.error("too many redirects");
        }
        match check_url_target(attempt.url(), allow_local) {
          Ok(()) => attempt.follow(),
          Err(reason) => attempt.error(format!("{INSECURE_CONNECTION} {reason}")),
        }
      }))
    };
    let builder = match proxy {
      // With a proxy reqwest sends the host name to the proxy instead of
      // resolving it locally, so a resolver hook would only see the proxy's
      // own host (which is commonly private). Every request is preflighted
      // through `resolver` in `request` below instead.
      Some(proxy) => builder.proxy(proxy),
      None => builder.dns_resolver(resolver.clone()),
    };
    let builder = match shared_tls() {
      Some(tls) if !skip_tls_verification => builder.tls_backend_preconfigured(tls),
      _ => builder.danger_accept_invalid_certs(skip_tls_verification),
    };
    let client = match configure(builder).build() {
      Ok(client) => Some(client),
      Err(error) => {
        tracing::error!(%error, "Failed to build the guarded HTTP client");
        unreachable_client()
      }
    };
    Self {
      client,
      allow_local,
      resolver,
      manual_redirects,
      max_redirects,
    }
  }

  /// Starts a GET, or says why the target is refused.
  pub async fn get(&self, url: &str) -> Result<GuardedRequestBuilder, String> {
    self.request(reqwest::Method::GET, url).await
  }

  /// Starts a request, or says why the target is refused. Hostnames are
  /// resolved and validated locally before the request is handed to reqwest,
  /// including when a proxy will make the connection. Call [`send`] on the
  /// returned builder so redirects are followed with the same guard.
  ///
  /// [`send`]: GuardedRequestBuilder::send
  pub async fn request(
    &self,
    method: reqwest::Method,
    url: &str,
  ) -> Result<GuardedRequestBuilder, String> {
    let parsed = Url::parse(url).map_err(|error| refused(error.to_string()))?;
    check_url_target(&parsed, self.allow_local).map_err(refused)?;
    if let Some(Host::Domain(host)) = parsed.host() {
      self.resolver.resolve_guarded(host).await.map_err(refused)?;
    }
    let Some(client) = self.client.as_ref() else {
      return Err(refused(
        "the guarded HTTP client is unavailable".to_string(),
      ));
    };
    Ok(GuardedRequestBuilder {
      client: self.clone(),
      request: client.request(method, parsed),
    })
  }

  /// Sends a request built from this client, following redirects safely.
  ///
  /// Without a proxy this is reqwest's own `send`, whose resolver and
  /// synchronous redirect policy validate every hop. With `PROXY_SERVER`
  /// configured, redirects are followed here so each `Location` is checked
  /// and its hostname resolved through the guarded resolver before the next
  /// hop is dispatched to the proxy.
  async fn send_request(
    &self,
    request: reqwest::RequestBuilder,
  ) -> Result<reqwest::Response, GuardedSendError> {
    if !self.manual_redirects {
      return request.send().await.map_err(GuardedSendError::Request);
    }
    let request = request.build().map_err(GuardedSendError::Request)?;
    let Some(client) = self.client.as_ref() else {
      return Err(GuardedSendError::Refused(refused(
        "the guarded HTTP client is unavailable".to_string(),
      )));
    };
    self.follow_redirects(client, request).await
  }

  async fn follow_redirects(
    &self,
    client: &reqwest::Client,
    mut request: reqwest::Request,
  ) -> Result<reqwest::Response, GuardedSendError> {
    // reqwest's total timeout covers the whole redirect chain; keep a single
    // deadline across manually followed hops.
    let deadline = request
      .timeout()
      .copied()
      .map(|timeout| Instant::now() + timeout);
    let mut redirects = 0usize;
    loop {
      if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
          return Err(GuardedSendError::TimedOut);
        }
        *request.timeout_mut() = Some(remaining);
      }
      let previous_url = request.url().clone();
      let mut method = request.method().clone();
      let mut headers = request.headers().clone();
      let version = request.version();
      let replay = request.try_clone();
      let response = client
        .execute(request)
        .await
        .map_err(GuardedSendError::Request)?;
      let status = response.status();
      let redirectable = matches!(
        status,
        reqwest::StatusCode::MOVED_PERMANENTLY
          | reqwest::StatusCode::FOUND
          | reqwest::StatusCode::SEE_OTHER
          | reqwest::StatusCode::TEMPORARY_REDIRECT
          | reqwest::StatusCode::PERMANENT_REDIRECT
      );
      if !redirectable {
        return Ok(response);
      }
      let Some(location) = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
      else {
        return Ok(response);
      };
      let Ok(next_url) = previous_url.join(location) else {
        return Ok(response);
      };

      redirects = redirects.saturating_add(1);
      if redirects > self.max_redirects {
        return Err(GuardedSendError::Redirect("too many redirects".to_string()));
      }
      check_url_target(&next_url, self.allow_local)
        .map_err(|reason| GuardedSendError::Refused(refused(reason)))?;
      if let Some(Host::Domain(host)) = next_url.host() {
        self
          .resolver
          .resolve_guarded(host)
          .await
          .map_err(|reason| GuardedSendError::Refused(refused(reason)))?;
      }

      // Mirror reqwest/tower-http redirect semantics for method and body.
      let drop_body = match status {
        reqwest::StatusCode::MOVED_PERMANENTLY | reqwest::StatusCode::FOUND => {
          if method == reqwest::Method::POST {
            method = reqwest::Method::GET;
            true
          } else {
            false
          }
        }
        reqwest::StatusCode::SEE_OTHER => {
          if method != reqwest::Method::HEAD {
            method = reqwest::Method::GET;
          }
          true
        }
        _ => false,
      };
      if drop_body {
        drop_payload_headers(&mut headers);
      }
      remove_sensitive_headers(&mut headers, &next_url, &previous_url);
      let mut next_headers = headers;
      if let Some(referer) = make_referer(&next_url, &previous_url) {
        next_headers.insert(reqwest::header::REFERER, referer);
      } else {
        next_headers.remove(reqwest::header::REFERER);
      }

      request = match (drop_body, replay) {
        (true, _) => {
          let mut fresh = reqwest::Request::new(method, next_url);
          *fresh.headers_mut() = next_headers;
          *fresh.version_mut() = version;
          fresh
        }
        (false, Some(mut replay)) => {
          *replay.url_mut() = next_url;
          *replay.method_mut() = method;
          *replay.headers_mut() = next_headers;
          *replay.version_mut() = version;
          replay
        }
        // A streaming body cannot be replayed for a 307/308 redirect, just
        // like reqwest: stop and return the redirect response.
        (false, None) => return Ok(response),
      };
    }
  }
}

/// A request builder returned by [`GuardedClient::get`] and
/// [`GuardedClient::request`]. Its [`send`](Self::send) method runs through
/// the client's redirect guard, so proxied redirects are locally DNS-validated
/// before the next hop is sent.
#[derive(Debug)]
pub struct GuardedRequestBuilder {
  client: GuardedClient,
  request: reqwest::RequestBuilder,
}

impl GuardedRequestBuilder {
  /// Adds a request header.
  pub fn header(mut self, name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
    self.request = self.request.header(name.as_ref(), value.as_ref());
    self
  }

  /// Adds a map of request headers.
  pub fn headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
    self.request = self.request.headers(headers);
    self
  }

  /// Enables HTTP basic authentication.
  pub fn basic_auth<U: std::fmt::Display, P: std::fmt::Display>(
    mut self,
    username: U,
    password: Option<P>,
  ) -> Self {
    self.request = self.request.basic_auth(username, password);
    self
  }

  /// Enables bearer authentication.
  pub fn bearer_auth<T: std::fmt::Display>(mut self, token: T) -> Self {
    self.request = self.request.bearer_auth(token);
    self
  }

  /// Sets the request body.
  pub fn body<T: Into<reqwest::Body>>(mut self, body: T) -> Self {
    self.request = self.request.body(body);
    self
  }

  /// Sends a JSON body.
  pub fn json<T: Serialize + ?Sized>(mut self, json: &T) -> Self {
    self.request = self.request.json(json);
    self
  }

  /// Appends URL query parameters.
  pub fn query<T: Serialize + ?Sized>(mut self, query: &T) -> Self {
    self.request = self.request.query(query);
    self
  }

  /// Enables a total request timeout across the whole redirect chain.
  pub fn timeout(mut self, timeout: Duration) -> Self {
    self.request = self.request.timeout(timeout);
    self
  }

  /// Sends the request, following redirects with local validation of every
  /// hop.
  pub async fn send(self) -> Result<reqwest::Response, GuardedSendError> {
    self.client.send_request(self.request).await
  }
}

/// Failure of [`GuardedRequestBuilder::send`]: a transport/client error, a
/// guard refusal on the target or a redirect hop, or a redirect failure.
#[derive(Debug)]
pub enum GuardedSendError {
  /// The underlying HTTP client failed (transport, timeout, build error).
  Request(reqwest::Error),
  /// The guard refused the target or a redirect hop. The message starts with
  /// [`INSECURE_CONNECTION`].
  Refused(String),
  /// A redirect could not be followed (limit exceeded or malformed chain).
  Redirect(String),
  /// The total request timeout elapsed between redirect hops.
  TimedOut,
}

impl GuardedSendError {
  /// Whether the error is a timeout, either from reqwest or the redirect
  /// deadline.
  pub fn is_timeout(&self) -> bool {
    match self {
      Self::Request(error) => error.is_timeout(),
      Self::TimedOut => true,
      Self::Refused(_) | Self::Redirect(_) => false,
    }
  }

  /// Whether reqwest failed while connecting.
  pub fn is_connect(&self) -> bool {
    matches!(self, Self::Request(error) if error.is_connect())
  }

  /// Whether reqwest failed while reading the response body.
  pub fn is_body(&self) -> bool {
    matches!(self, Self::Request(error) if error.is_body())
  }

  /// Whether the guard refused the target or a redirect hop.
  pub fn is_refused(&self) -> bool {
    matches!(self, Self::Refused(_))
  }

  /// The causes behind the underlying reqwest error, joined like
  /// [`error_causes`]; empty for guard refusals and redirect failures.
  pub fn causes(&self) -> String {
    match self {
      Self::Request(error) => error_causes(error),
      Self::Refused(_) | Self::Redirect(_) | Self::TimedOut => String::new(),
    }
  }
}

impl std::fmt::Display for GuardedSendError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Request(error) => write!(f, "{error}"),
      Self::Refused(reason) | Self::Redirect(reason) => f.write_str(reason),
      Self::TimedOut => f.write_str("operation timed out"),
    }
  }
}

impl StdError for GuardedSendError {
  fn source(&self) -> Option<&(dyn StdError + 'static)> {
    match self {
      Self::Request(error) => Some(error),
      Self::Refused(_) | Self::Redirect(_) | Self::TimedOut => None,
    }
  }
}

impl From<reqwest::Error> for GuardedSendError {
  fn from(error: reqwest::Error) -> Self {
    Self::Request(error)
  }
}

fn drop_payload_headers(headers: &mut reqwest::header::HeaderMap) {
  for name in [
    reqwest::header::CONTENT_TYPE,
    reqwest::header::CONTENT_LENGTH,
    reqwest::header::CONTENT_ENCODING,
    reqwest::header::TRANSFER_ENCODING,
  ] {
    headers.remove(name);
  }
}

fn remove_sensitive_headers(headers: &mut reqwest::header::HeaderMap, next: &Url, previous: &Url) {
  let cross_host = next.host_str() != previous.host_str()
    || next.port_or_known_default() != previous.port_or_known_default()
    || next.scheme() != previous.scheme();
  if !cross_host {
    return;
  }
  for name in [
    reqwest::header::AUTHORIZATION,
    reqwest::header::COOKIE,
    reqwest::header::PROXY_AUTHORIZATION,
    reqwest::header::WWW_AUTHENTICATE,
  ] {
    headers.remove(name);
  }
  headers.remove("cookie2");
}

fn make_referer(next: &Url, previous: &Url) -> Option<reqwest::header::HeaderValue> {
  if next.scheme() == "http" && previous.scheme() == "https" {
    return None;
  }
  let mut referer = previous.clone();
  let _ = referer.set_username("");
  let _ = referer.set_password(None);
  referer.set_fragment(None);
  referer.as_str().parse().ok()
}

fn refused(reason: String) -> String {
  if reason.starts_with(INSECURE_CONNECTION) {
    reason
  } else {
    format!("{INSECURE_CONNECTION} {reason}")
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
/// discard port, so a build failure never yields an unguarded client. Returns
/// `None` when even that client cannot be built; callers then refuse requests
/// instead of panicking.
fn unreachable_client() -> Option<reqwest::Client> {
  let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
  match reqwest::Proxy::all("http://127.0.0.1:9") {
    Ok(proxy) => builder = builder.proxy(proxy),
    Err(_) => return None,
  }
  builder.build().ok()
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

/// Whether a query parameter name is likely to carry a credential or token.
/// Used by [`redact_url`] so presigned URLs and key-bearing links stay out of
/// logs and error messages.
fn is_sensitive_query_key(key: &str) -> bool {
  let key = key.to_ascii_lowercase();
  matches!(
    key.as_str(),
    "key"
      | "sig"
      | "auth"
      | "authorization"
      | "code"
      | "password"
      | "passwd"
      | "secret"
      | "session"
      | "sessionid"
      | "session_id"
  ) || key.contains("token")
    || key.contains("secret")
    || key.contains("password")
    || key.contains("passwd")
    || key.contains("signature")
    || key.contains("credential")
    || key.contains("api_key")
    || key.contains("apikey")
    || key.contains("api-key")
    || key.contains("auth")
}

/// A URL safe to log: usernames, passwords and sensitive query parameters are
/// masked, unparseable input is hidden.
pub fn redact_url(url: &str) -> String {
  let Ok(mut parsed) = Url::parse(url) else {
    return "<invalid url>".to_string();
  };
  if !parsed.username().is_empty() {
    let _ = parsed.set_username("***");
  }
  if parsed.password().is_some() {
    let _ = parsed.set_password(Some("***"));
  }
  if parsed.query().is_some() {
    let pairs: Vec<(String, String)> = parsed
      .query_pairs()
      .map(|(key, value)| {
        let value = if is_sensitive_query_key(&key) {
          "redacted".to_string()
        } else {
          value.into_owned()
        };
        (key.into_owned(), value)
      })
      .collect();
    let mut query = parsed.query_pairs_mut();
    query.clear();
    for (key, value) in pairs {
      query.append_pair(&key, &value);
    }
  }
  parsed.to_string()
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::collections::VecDeque;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use tokio::io::{AsyncReadExt, AsyncWriteExt};

  /// A controlled DNS backend: each lookup pops the next prepared answer and
  /// records that the cache actually went to the network.
  struct ControlledDns {
    answers: Mutex<VecDeque<Result<DnsResolution, String>>>,
    calls: AtomicUsize,
  }

  impl ControlledDns {
    fn new(answers: Vec<Result<DnsResolution, String>>) -> Self {
      Self {
        answers: Mutex::new(answers.into()),
        calls: AtomicUsize::new(0),
      }
    }

    fn calls(&self) -> usize {
      self.calls.load(Ordering::SeqCst)
    }
  }

  impl DnsLookup for ControlledDns {
    fn lookup<'a>(
      &'a self,
      _host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<DnsResolution, String>> + Send + 'a>> {
      Box::pin(async move {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self
          .answers
          .lock()
          .unwrap_or_else(|poison| poison.into_inner())
          .pop_front()
          .unwrap_or_else(|| Err("no prepared DNS answer".to_string()))
      })
    }
  }

  fn answer(ip: [u8; 4], ttl_ms: u64) -> Result<DnsResolution, String> {
    Ok(DnsResolution {
      addresses: vec![SocketAddr::from((ip, 0))],
      ttl: Duration::from_millis(ttl_ms),
    })
  }

  #[tokio::test]
  async fn shared_dns_cache_honors_ttl_and_rejects_blocked_answers_after_expiry() {
    let cache = Arc::new(SharedDnsCache::new());
    let lookup = Arc::new(ControlledDns::new(vec![
      answer([1, 1, 1, 1], 40),
      answer([8, 8, 8, 8], 40),
      answer([127, 0, 0, 1], 40),
    ]));
    let first = GuardedResolver::new(false, Arc::clone(&cache), lookup.clone());
    let second = GuardedResolver::new(false, Arc::clone(&cache), lookup.clone());

    // Two clients share one service-wide entry for the same host and policy.
    assert_eq!(
      first.resolve_guarded("Example.COM.").await,
      Ok(vec![SocketAddr::from(([1, 1, 1, 1], 0))])
    );
    assert_eq!(
      second.resolve_guarded("example.com").await,
      Ok(vec![SocketAddr::from(([1, 1, 1, 1], 0))])
    );
    assert_eq!(lookup.calls(), 1);

    // After the TTL the next lookup returns the changed answer.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
      first.resolve_guarded("example.com").await,
      Ok(vec![SocketAddr::from(([8, 8, 8, 8], 0))])
    );
    assert_eq!(lookup.calls(), 2);

    // After the second TTL the answer turns private and is refused.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let refused = first.resolve_guarded("example.com").await;
    assert!(
      refused
        .as_ref()
        .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
      "blocked target after expiry must be rejected: {refused:?}"
    );
    assert_eq!(lookup.calls(), 3);
    assert!(cache.len() == 0, "blocked answers are never cached");
  }

  #[tokio::test]
  async fn dns_cache_scope_separates_local_policy() {
    let cache = Arc::new(SharedDnsCache::new());
    let lookup = Arc::new(ControlledDns::new(vec![
      answer([127, 0, 0, 1], 60_000),
      answer([127, 0, 0, 1], 60_000),
    ]));
    let opted_in = GuardedResolver::new(true, Arc::clone(&cache), lookup.clone());
    let guarded = GuardedResolver::new(false, Arc::clone(&cache), lookup.clone());

    assert_eq!(
      opted_in.resolve_guarded("localhost.example").await,
      Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
    );
    let refused = guarded.resolve_guarded("localhost.example").await;
    assert!(
      refused.is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
      "allow_local=true entry must not leak into guarded scope"
    );
    assert_eq!(lookup.calls(), 2);
    assert_eq!(cache.len(), 1);
  }

  #[tokio::test]
  async fn dns_cache_stays_bounded_and_does_not_cache_zero_ttl() {
    let cache = SharedDnsCache::new();
    let lookup = ControlledDns::new(vec![answer([1, 1, 1, 1], 0)]);
    assert_eq!(
      cache.resolve("zero", false, &lookup).await,
      Ok(vec![SocketAddr::from(([1, 1, 1, 1], 0))])
    );
    assert_eq!(cache.len(), 0);

    let lookup = ControlledDns::new((0..150).map(|_| answer([1, 1, 1, 1], 60_000)).collect());
    for i in 0..150 {
      assert!(
        cache
          .resolve(&format!("host-{i}"), false, &lookup)
          .await
          .is_ok()
      );
    }
    assert_eq!(cache.len(), MAX_DNS_CACHE_ENTRIES);
  }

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
  fn redact_url_masks_usernames_and_sensitive_query_parameters() {
    assert_eq!(
      redact_url("redis://user:secret@host:6379/0"),
      "redis://***:***@host:6379/0"
    );
    assert_eq!(
      redact_url("https://user@example.com/path"),
      "https://***@example.com/path"
    );
    let presigned = redact_url(
      "https://bucket.s3.amazonaws.com/key?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIA%2F2026&X-Amz-Signature=deadbeef&X-Amz-Security-Token=session-token",
    );
    assert!(!presigned.contains("deadbeef"));
    assert!(!presigned.contains("session-token"));
    assert!(!presigned.contains("AKIA"));
    assert!(presigned.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    let api_key =
      redact_url("https://example.com/scrape?api_key=sk-live-secret&url=https%3A%2F%2Fexample.com");
    assert!(!api_key.contains("sk-live-secret"));
    assert!(api_key.contains("url="));
    assert_eq!(
      redact_url("https://example.com/search?q=rust&page=2"),
      "https://example.com/search?q=rust&page=2"
    );
  }

  #[tokio::test]
  async fn guarded_client_refuses_private_targets_before_dispatch() {
    let mut config = Config::from_env();
    config.allow_local_webhooks = false;
    config.proxy_server = None;
    let client = GuardedClient::new(&config, 20, false, |builder| builder);
    assert!(client.get("http://127.0.0.1:8080/").await.is_err());
    assert!(
      client
        .get("http://169.254.169.254/latest/meta-data/")
        .await
        .is_err()
    );
    assert!(client.get("http://93.184.216.34/").await.is_ok());
  }

  #[tokio::test]
  async fn resolver_refuses_names_that_point_at_loopback() {
    let refused = resolve_allowed("localhost", false).await;
    assert!(refused.is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)));
    assert!(resolve_allowed("localhost", true).await.is_ok());
  }

  #[tokio::test]
  async fn allow_local_still_refuses_hostnames_resolving_to_metadata() {
    let lookup = ControlledDns::new(vec![
      answer([169, 254, 169, 254], 0),
      answer([100, 100, 100, 200], 0),
      answer([127, 0, 0, 1], 0),
      answer([169, 254, 169, 254], 0),
    ]);
    for host in ["metadata.example", "alibaba-metadata.example"] {
      let refused = check_host_resolution_with(host, true, &lookup).await;
      assert!(
        refused
          .as_ref()
          .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
        "allow_local must not admit always-blocked answers for {host}: {refused:?}"
      );
    }
    assert!(
      check_host_resolution_with("loopback.example", true, &lookup)
        .await
        .is_ok()
    );
    let refused_target = check_target_with(
      &target("http://metadata.example/latest/meta-data/"),
      true,
      &lookup,
    )
    .await;
    assert!(
      refused_target
        .as_ref()
        .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
      "check_target must resolve names even with allow_local: {refused_target:?}"
    );

    let lookup = ControlledDns::new(vec![answer([127, 0, 0, 1], 0)]);
    let refused = check_host_resolution_with("loopback.example", false, &lookup).await;
    assert!(refused.is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)));
  }

  fn proxied_config(allow_local: bool) -> Config {
    let mut config = Config::from_env();
    config.allow_local_webhooks = allow_local;
    config.proxy_server = Some("http://127.0.0.1:9".to_string());
    config.proxy_username = None;
    config.proxy_password = None;
    config
  }

  #[tokio::test]
  async fn proxied_client_preflights_hostnames_before_dispatch() {
    let config = proxied_config(false);
    let lookup = Arc::new(ControlledDns::new(vec![
      answer([127, 0, 0, 1], 0),
      answer([169, 254, 169, 254], 0),
      answer([93, 184, 216, 34], 0),
    ]));
    let resolver = GuardedResolver::new(false, Arc::new(SharedDnsCache::new()), lookup.clone());
    let client = GuardedClient::with_resolver(&config, 20, false, resolver, |builder| builder);

    let loopback = client.get("http://loopback.example/").await;
    assert!(
      loopback
        .as_ref()
        .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
      "hostname resolving to loopback must be refused with a proxy: {:?}",
      loopback.err()
    );
    assert!(client.get("http://metadata.example/latest").await.is_err());
    assert!(client.get("http://public.example/").await.is_ok());
    assert_eq!(lookup.calls(), 3);
  }

  #[tokio::test]
  async fn proxied_client_with_allow_local_still_refuses_metadata_hostnames() {
    let config = proxied_config(true);
    let lookup = Arc::new(ControlledDns::new(vec![
      answer([169, 254, 169, 254], 0),
      answer([100, 100, 100, 200], 0),
      answer([127, 0, 0, 1], 0),
    ]));
    let resolver = GuardedResolver::new(true, Arc::new(SharedDnsCache::new()), lookup.clone());
    let client = GuardedClient::with_resolver(&config, 20, false, resolver, |builder| builder);

    for host in ["metadata.example", "alibaba-metadata.example"] {
      let refused = client.get(&format!("http://{host}/")).await;
      assert!(
        refused
          .as_ref()
          .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
        "{host} must stay blocked even with allow_local and a proxy: {:?}",
        refused.err()
      );
    }
    assert!(client.get("http://loopback.example/").await.is_ok());
    assert_eq!(lookup.calls(), 3);
  }

  #[tokio::test]
  async fn direct_client_preflights_hostnames_with_guarded_resolver() {
    let mut config = Config::from_env();
    config.allow_local_webhooks = false;
    config.proxy_server = None;
    let lookup = Arc::new(ControlledDns::new(vec![
      answer([169, 254, 169, 254], 0),
      answer([93, 184, 216, 34], 0),
    ]));
    let resolver = GuardedResolver::new(false, Arc::new(SharedDnsCache::new()), lookup);
    let client = GuardedClient::with_resolver(&config, 20, false, resolver, |builder| builder);
    assert!(client.get("http://metadata.example/").await.is_err());
    assert!(client.get("http://public.example/").await.is_ok());
  }

  #[tokio::test]
  async fn unavailable_client_refuses_instead_of_panicking() {
    let resolver = GuardedResolver::new(
      false,
      Arc::new(SharedDnsCache::new()),
      Arc::new(ControlledDns::new(vec![answer([93, 184, 216, 34], 0)])),
    );
    let client = GuardedClient {
      client: None,
      allow_local: false,
      resolver,
      manual_redirects: true,
      max_redirects: 20,
    };
    let refused = client.get("http://public.example/").await;
    assert!(
      refused
        .as_ref()
        .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
      "an unavailable guarded client must refuse requests: {:?}",
      refused.err()
    );
  }

  #[tokio::test]
  async fn discard_client_falls_back_without_panicking() {
    let client = unreachable_client().expect("the discard client should build");
    let failed = client
      .get("http://example.com/")
      .timeout(Duration::from_secs(2))
      .send()
      .await;
    assert!(
      failed.is_err(),
      "the discard client must not reach the network: {failed:?}"
    );
  }

  /// A minimal HTTP proxy for redirect tests: records each request line and
  /// answers with the next scripted response. `Connection: close` makes each
  /// hop a fresh connection.
  struct TestProxy {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
  }

  impl TestProxy {
    fn requests(&self) -> Vec<String> {
      self
        .seen
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
    }
  }

  impl Drop for TestProxy {
    fn drop(&mut self) {
      self.task.abort();
    }
  }

  async fn scripted_proxy(responses: Vec<String>) -> TestProxy {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
      .await
      .expect("bind scripted proxy");
    let port = listener
      .local_addr()
      .expect("scripted proxy address")
      .port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    let task = tokio::spawn(async move {
      let mut remaining = responses.into_iter();
      loop {
        let Ok((mut stream, _)) = listener.accept().await else {
          break;
        };
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
          let Ok(read) = stream.read(&mut buffer).await else {
            break;
          };
          if read == 0 {
            break;
          }
          request.extend_from_slice(&buffer[..read]);
          if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
          }
        }
        if request.is_empty() {
          continue;
        }
        let head = String::from_utf8_lossy(&request);
        let request_line = head.lines().next().unwrap_or_default().to_string();
        recorded
          .lock()
          .unwrap_or_else(|poison| poison.into_inner())
          .push(request_line);
        let response = remaining.next().unwrap_or_else(|| {
          "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_string()
        });
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
      }
    });
    TestProxy { port, seen, task }
  }

  fn http_response(status: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut response = format!(
      "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
      body.len()
    );
    for (name, value) in headers {
      response.push_str(name);
      response.push_str(": ");
      response.push_str(value);
      response.push_str("\r\n");
    }
    response.push_str("\r\n");
    response.push_str(body);
    response
  }

  fn redirect_response(location: &str) -> String {
    http_response("302 Found", &[("Location", location)], "")
  }

  fn proxied_client(
    port: u16,
    max_redirects: usize,
    allow_local: bool,
    answers: Vec<Result<DnsResolution, String>>,
  ) -> GuardedClient {
    let mut config = proxied_config(allow_local);
    config.proxy_server = Some(format!("http://127.0.0.1:{port}"));
    let resolver = GuardedResolver::new(
      allow_local,
      Arc::new(SharedDnsCache::new()),
      Arc::new(ControlledDns::new(answers)),
    );
    GuardedClient::with_resolver(&config, max_redirects, false, resolver, |builder| builder)
  }

  #[tokio::test]
  async fn proxied_redirect_to_private_hostname_is_refused_before_second_request() {
    let cases = [
      ("loopback.example", [127, 0, 0, 1]),
      ("metadata.example", [169, 254, 169, 254]),
      ("alibaba-metadata.example", [100, 100, 100, 200]),
      ("private.example", [10, 0, 0, 5]),
      ("private-net.example", [192, 168, 1, 10]),
    ];
    for (host, ip) in cases {
      let proxy = scripted_proxy(vec![
        redirect_response(&format!("http://{host}/secret")),
        http_response("200 OK", &[], "should not be fetched"),
      ])
      .await;
      let client = proxied_client(
        proxy.port,
        20,
        false,
        vec![answer([93, 184, 216, 34], 0), answer(ip, 0)],
      );
      let request = client
        .get("http://start.example/")
        .await
        .expect("initial preflight");
      let error = request
        .send()
        .await
        .err()
        .expect("redirect to a blocked hostname must fail");
      assert!(
        error.is_refused() && error.to_string().starts_with(INSECURE_CONNECTION),
        "{host} redirect must be refused by the guard: {error}"
      );
      let seen = proxy.requests();
      assert_eq!(
        seen.len(),
        1,
        "{host}: the second request must not reach the proxy: {seen:?}"
      );
      assert!(seen[0].starts_with("GET http://start.example/ HTTP/1.1"));
    }
  }

  #[tokio::test]
  async fn proxied_redirect_with_allow_local_still_refuses_metadata_hostnames() {
    for ip in [[169, 254, 169, 254], [100, 100, 100, 200]] {
      let proxy = scripted_proxy(vec![
        redirect_response("http://metadata.example/latest/meta-data/"),
        http_response("200 OK", &[], "should not be fetched"),
      ])
      .await;
      let client = proxied_client(
        proxy.port,
        20,
        true,
        vec![answer([127, 0, 0, 1], 0), answer(ip, 0)],
      );
      let request = client
        .get("http://loopback-start.example/")
        .await
        .expect("initial preflight");
      let error = request
        .send()
        .await
        .err()
        .expect("metadata redirect must fail even with allow_local");
      assert!(
        error.is_refused() && error.to_string().starts_with(INSECURE_CONNECTION),
        "{error}"
      );
      assert_eq!(
        proxy.requests().len(),
        1,
        "metadata redirect must not be sent to the proxy"
      );
    }
  }

  #[tokio::test]
  async fn proxied_redirect_to_public_hostname_is_followed() {
    let proxy = scripted_proxy(vec![
      redirect_response("http://public.example/final"),
      http_response("200 OK", &[("Content-Type", "text/plain")], "done"),
    ])
    .await;
    let client = proxied_client(
      proxy.port,
      20,
      false,
      vec![answer([93, 184, 216, 34], 0), answer([93, 184, 216, 35], 0)],
    );
    let request = client
      .get("http://start.example/")
      .await
      .expect("initial preflight");
    let response = request
      .send()
      .await
      .expect("safe redirect should be followed");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.url().as_str(), "http://public.example/final");
    assert_eq!(response.text().await.expect("body"), "done");
    let seen = proxy.requests();
    assert_eq!(seen.len(), 2, "both hops should reach the proxy: {seen:?}");
    assert!(seen[0].starts_with("GET http://start.example/ HTTP/1.1"));
    assert!(seen[1].starts_with("GET http://public.example/final HTTP/1.1"));
  }

  #[tokio::test]
  async fn proxied_redirect_to_ip_literal_private_targets_is_refused() {
    for location in [
      "http://127.0.0.1:8080/",
      "http://169.254.169.254/latest/meta-data/",
      "http://10.0.0.5/",
      "http://[::1]/",
      "http://[fd00::1]/",
    ] {
      let proxy = scripted_proxy(vec![
        redirect_response(location),
        http_response("200 OK", &[], "should not be fetched"),
      ])
      .await;
      let client = proxied_client(proxy.port, 20, false, vec![answer([93, 184, 216, 34], 0)]);
      let request = client
        .get("http://start.example/")
        .await
        .expect("initial preflight");
      let error = request
        .send()
        .await
        .err()
        .expect("IP literal redirect must fail");
      assert!(
        error.is_refused() && error.to_string().starts_with(INSECURE_CONNECTION),
        "{location} must be refused: {error}"
      );
      assert_eq!(
        proxy.requests().len(),
        1,
        "{location}: the second request must not reach the proxy"
      );
    }
  }

  #[tokio::test]
  async fn proxied_redirect_with_allow_local_still_refuses_metadata_ip_literal() {
    let proxy = scripted_proxy(vec![
      redirect_response("http://169.254.169.254/latest/meta-data/"),
      http_response("200 OK", &[], "should not be fetched"),
    ])
    .await;
    let client = proxied_client(proxy.port, 20, true, vec![answer([127, 0, 0, 1], 0)]);
    let request = client
      .get("http://loopback-start.example/")
      .await
      .expect("initial preflight");
    let error = request
      .send()
      .await
      .err()
      .expect("metadata IP literal redirect must fail");
    assert!(error.is_refused());
    assert_eq!(proxy.requests().len(), 1);
  }

  #[tokio::test]
  async fn proxied_redirect_limit_is_enforced_before_the_next_hop() {
    let proxy = scripted_proxy(vec![
      redirect_response("http://hop.example/1"),
      redirect_response("http://hop.example/2"),
      redirect_response("http://hop.example/3"),
      http_response("200 OK", &[], "should not be fetched"),
    ])
    .await;
    let client = proxied_client(
      proxy.port,
      2,
      false,
      vec![answer([93, 184, 216, 34], 60_000)],
    );
    let request = client
      .get("http://hop.example/")
      .await
      .expect("initial preflight");
    let error = request
      .send()
      .await
      .err()
      .expect("the third redirect must fail the limit");
    assert!(!error.is_refused());
    assert!(error.to_string().contains("too many redirects"), "{error}");
    assert_eq!(
      proxy.requests().len(),
      3,
      "limit 2 follows two redirects after the initial request"
    );
  }
}
