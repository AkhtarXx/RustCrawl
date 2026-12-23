//! A loopback SOCKS5 proxy that Chrome is forced through, ported from
//! `apps/local/src/netguard.rs` with the upstream-proxy chaining of
//! `apps/playwright-service-ts/helpers/ssrf.ts`.
//!
//! Chrome does its own networking, so checking only the URL we navigate to
//! would miss redirects, subresources, scripts' own requests and WebSockets.
//! Here every connection meets the network policy, applied to the address
//! that is actually dialled.

use std::io::{Error as IoError, Result as IoResult};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use firecrawl_types::Config;
use firecrawl_types::net::{GuardedResolver, check_ip, check_url_target};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

const REPLY_OK: u8 = 0;
const REPLY_FAILURE: u8 = 1;
const REPLY_NOT_ALLOWED: u8 = 2;
const REPLY_COMMAND_NOT_SUPPORTED: u8 = 7;
const REPLY_ADDRESS_NOT_SUPPORTED: u8 = 8;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// More than any proxy's answer to `CONNECT` needs.
const MAX_UPSTREAM_HEADER: usize = 16 * 1024;

/// What Chrome may connect to, and how.
#[derive(Debug, Clone)]
pub(crate) struct ProxyRules {
  allow_local: bool,
  upstream: Option<Upstream>,
  blocked_hosts: &'static [&'static str],
  resolver: GuardedResolver,
}

// Equality drives browser reuse, so it compares the policy switches rather
// than the resolver handle.
impl PartialEq for ProxyRules {
  fn eq(&self, other: &Self) -> bool {
    self.allow_local == other.allow_local
      && self.upstream == other.upstream
      && self.blocked_hosts == other.blocked_hosts
  }
}

/// The deployment's `PROXY_SERVER`.
#[derive(Clone, PartialEq)]
struct Upstream {
  host: String,
  port: u16,
  authorization: Option<String>,
}

// The credentials stay out of logs.
impl std::fmt::Debug for Upstream {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "Upstream({}:{})", self.host, self.port)
  }
}

impl ProxyRules {
  /// `blocked_hosts` refuses every host containing one of the entries, which
  /// is how the service keeps ads out.
  pub(crate) fn from_config(
    config: &Config,
    blocked_hosts: &'static [&'static str],
  ) -> Result<Self, String> {
    Ok(Self {
      allow_local: config.allow_local_webhooks,
      upstream: Upstream::from_config(config)?,
      blocked_hosts,
      resolver: GuardedResolver::shared(config.allow_local_webhooks),
    })
  }
}

impl Upstream {
  fn from_config(config: &Config) -> Result<Option<Self>, String> {
    let Some(server) = config.proxy_server.as_deref() else {
      return Ok(None);
    };
    let server = if server.contains("://") {
      server.to_string()
    } else {
      format!("http://{server}")
    };
    let url = Url::parse(&server).map_err(|error| format!("PROXY_SERVER is not a URL: {error}"))?;
    // shortcut: only http:// upstream proxies, add TLS or SOCKS here when a
    // deployment's proxy speaks nothing else.
    if url.scheme() != "http" {
      return Err(format!(
        "PROXY_SERVER scheme '{}' is not supported by the browser: use http://",
        url.scheme()
      ));
    }
    let host = url.host_str().ok_or("PROXY_SERVER has no host")?;
    let authorization = config.proxy_username.as_deref().map(|username| {
      let password = config.proxy_password.as_deref().unwrap_or_default();
      base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
    });
    Ok(Some(Self {
      host: host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string(),
      port: url.port_or_known_default().unwrap_or(80),
      authorization,
    }))
  }

  /// Opens a tunnel to `target` through the proxy.
  async fn connect(&self, target: &str) -> IoResult<TcpStream> {
    let mut stream = TcpStream::connect((self.host.as_str(), self.port)).await?;
    let authorization = self
      .authorization
      .as_deref()
      .map(|value| format!("Proxy-Authorization: Basic {value}\r\n"))
      .unwrap_or_default();
    let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{authorization}\r\n");
    stream.write_all(request.as_bytes()).await?;

    // Byte by byte, so nothing of the tunnel itself is consumed.
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
      if header.len() >= MAX_UPSTREAM_HEADER {
        return Err(IoError::other("the proxy's answer is too long"));
      }
      header.push(stream.read_u8().await?);
    }
    let answer = String::from_utf8_lossy(&header);
    match answer.split_whitespace().nth(1) {
      Some(status) if status.starts_with('2') => Ok(stream),
      status => Err(IoError::other(format!(
        "the proxy refused the tunnel with status {}",
        status.unwrap_or("unknown")
      ))),
    }
  }
}

pub(crate) struct GuardProxy {
  address: SocketAddr,
  task: tokio::task::JoinHandle<()>,
}

impl GuardProxy {
  /// Listen on a free loopback port and start serving.
  pub(crate) async fn start(rules: ProxyRules) -> IoResult<Self> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let rules = Arc::new(rules);
    let task = tokio::spawn(async move {
      loop {
        // A failed accept (too many open files, say) is not a reason to
        // stop: Chrome would lose its only way out.
        let Ok((client, _)) = listener.accept().await else {
          tokio::time::sleep(Duration::from_millis(50)).await;
          continue;
        };
        let rules = Arc::clone(&rules);
        tokio::spawn(async move {
          let _ = serve(client, &rules).await;
        });
      }
    });
    Ok(Self { address, task })
  }

  /// The switches that send every connection through this proxy: loopback
  /// included, no QUIC or other UDP path around it, and no DNS lookups of
  /// Chrome's own.
  pub(crate) fn chrome_args(&self) -> Vec<String> {
    vec![
      format!("proxy-server=socks5://{}", self.address),
      "proxy-bypass-list=<-loopback>".to_string(),
      "disable-quic".to_string(),
      "force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
      format!(
        "host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE {}",
        self.address.ip()
      ),
    ]
  }
}

impl Drop for GuardProxy {
  fn drop(&mut self) {
    self.task.abort();
  }
}

/// The addresses a request may connect to, or why it is refused.
async fn allowed_targets(
  host: &str,
  port: u16,
  rules: &ProxyRules,
) -> Result<Vec<SocketAddr>, String> {
  let bare = host.trim_start_matches('[').trim_end_matches(']');
  if let Ok(ip) = bare.parse::<IpAddr>() {
    check_ip(ip, rules.allow_local)?;
    return Ok(vec![SocketAddr::new(ip, port)]);
  }
  let name = bare.to_ascii_lowercase();
  if rules
    .blocked_hosts
    .iter()
    .any(|blocked| name.contains(blocked))
  {
    return Err(format!("'{name}' is on the block list"));
  }
  let url =
    Url::parse(&format!("http://{name}:{port}/")).map_err(|_| format!("'{name}' is not a host"))?;
  check_url_target(&url, rules.allow_local)?;
  // Always resolve and validate locally, including when chaining through
  // PROXY_SERVER and when ALLOW_LOCAL_WEBHOOKS is on: the guarded resolver
  // still refuses metadata/link-local answers, and an upstream CONNECT is
  // pinned to one of these validated addresses so the proxy cannot be rebound
  // to a different address by a second lookup.
  let mut addresses = rules.resolver.resolve_guarded(&name).await?;
  for address in &mut addresses {
    address.set_port(port);
  }
  Ok(addresses)
}

/// The `host:port` authority of a validated address, with IPv6 brackets.
fn authority(target: SocketAddr) -> String {
  match target.ip() {
    IpAddr::V4(ip) => format!("{ip}:{}", target.port()),
    IpAddr::V6(ip) => format!("[{ip}]:{}", target.port()),
  }
}

/// Tunnels through the upstream proxy to the first validated address it
/// accepts. The CONNECT authority is always an IP literal from the local
/// guard, never the original hostname.
async fn connect_via_upstream(upstream: &Upstream, targets: &[SocketAddr]) -> IoResult<TcpStream> {
  let mut last_error = None;
  for target in targets {
    match upstream.connect(&authority(*target)).await {
      Ok(stream) => return Ok(stream),
      Err(error) => last_error = Some(error),
    }
  }
  Err(last_error.unwrap_or_else(|| IoError::other("no validated address to connect to")))
}

async fn reply(client: &mut TcpStream, code: u8) -> IoResult<()> {
  client.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

async fn serve(mut client: TcpStream, rules: &ProxyRules) -> IoResult<()> {
  // Greeting: version, then the auth methods on offer. None is needed on a
  // loopback listener only our Chrome is told about.
  if client.read_u8().await? != 5 {
    return Ok(());
  }
  let methods = client.read_u8().await?;
  client
    .read_exact(&mut vec![0; usize::from(methods)])
    .await?;
  client.write_all(&[5, 0]).await?;

  // Request: version, command, reserved, address type.
  let mut request = [0u8; 4];
  client.read_exact(&mut request).await?;
  let [version, command, _, address_type] = request;
  if version != 5 || command != 1 {
    return reply(&mut client, REPLY_COMMAND_NOT_SUPPORTED).await;
  }
  let host = match address_type {
    1 => Ipv4Addr::from(client.read_u32().await?).to_string(),
    4 => Ipv6Addr::from(client.read_u128().await?).to_string(),
    3 => {
      let length = client.read_u8().await?;
      let mut name = vec![0; usize::from(length)];
      client.read_exact(&mut name).await?;
      String::from_utf8_lossy(&name).into_owned()
    }
    _ => return reply(&mut client, REPLY_ADDRESS_NOT_SUPPORTED).await,
  };
  let port = client.read_u16().await?;

  let targets = match allowed_targets(&host, port, rules).await {
    Ok(targets) => targets,
    Err(reason) => {
      tracing::debug!(host, reason, "Blocked a browser connection");
      return reply(&mut client, REPLY_NOT_ALLOWED).await;
    }
  };
  let connect = async {
    match &rules.upstream {
      Some(upstream) => connect_via_upstream(upstream, &targets).await,
      None => TcpStream::connect(targets.as_slice()).await,
    }
  };
  let mut upstream = match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
    Ok(Ok(stream)) => stream,
    Ok(Err(error)) => {
      tracing::debug!(host, %error, "A browser connection failed");
      return reply(&mut client, REPLY_FAILURE).await;
    }
    Err(_) => return reply(&mut client, REPLY_FAILURE).await,
  };
  reply(&mut client, REPLY_OK).await?;
  let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
  Ok(())
}

#[cfg(test)]
mod tests {
  #![allow(clippy::unwrap_used)]

  use super::*;
  use firecrawl_types::net::{DnsLookup, DnsResolution, INSECURE_CONNECTION, SharedDnsCache};
  use std::collections::VecDeque;
  use std::future::Future;
  use std::pin::Pin;
  use std::sync::Mutex;

  /// A controlled DNS backend so tests can map a hostname to any address.
  struct ControlledDns {
    answers: Mutex<VecDeque<Result<DnsResolution, String>>>,
  }

  impl ControlledDns {
    fn new(answers: Vec<Result<DnsResolution, String>>) -> Self {
      Self {
        answers: Mutex::new(answers.into()),
      }
    }
  }

  impl DnsLookup for ControlledDns {
    fn lookup<'a>(
      &'a self,
      _host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<DnsResolution, String>> + Send + 'a>> {
      Box::pin(async move {
        self
          .answers
          .lock()
          .unwrap()
          .pop_front()
          .unwrap_or_else(|| Err("no prepared DNS answer".to_string()))
      })
    }
  }

  fn dns_answer(ip: IpAddr) -> Result<DnsResolution, String> {
    Ok(DnsResolution {
      addresses: vec![SocketAddr::new(ip, 0)],
      ttl: Duration::from_millis(0),
    })
  }

  fn rules(allow_local: bool) -> ProxyRules {
    ProxyRules {
      allow_local,
      upstream: None,
      blocked_hosts: &["doubleclick.net"],
      resolver: GuardedResolver::shared(allow_local),
    }
  }

  fn rules_with_lookup(
    allow_local: bool,
    upstream: Option<Upstream>,
    lookup: ControlledDns,
  ) -> ProxyRules {
    ProxyRules {
      allow_local,
      upstream,
      blocked_hosts: &["doubleclick.net"],
      resolver: GuardedResolver::new(
        allow_local,
        Arc::new(SharedDnsCache::new()),
        Arc::new(lookup),
      ),
    }
  }

  fn upstream_at(port: u16) -> Option<Upstream> {
    Some(Upstream {
      host: "127.0.0.1".to_string(),
      port,
      authorization: None,
    })
  }

  /// Asks the proxy for one connection by name and returns its reply code.
  async fn ask(proxy: &GuardProxy, name: &str, port: u16) -> (u8, TcpStream) {
    let mut stream = TcpStream::connect(proxy.address).await.unwrap();
    stream.write_all(&[5, 1, 0]).await.unwrap();
    assert_eq!(stream.read_u16().await.unwrap(), 0x0500);
    let mut request = vec![5, 1, 0, 3, u8::try_from(name.len()).unwrap()];
    request.extend_from_slice(name.as_bytes());
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await.unwrap();
    let mut answer = [0u8; 10];
    stream.read_exact(&mut answer).await.unwrap();
    let [_, code, ..] = answer;
    (code, stream)
  }

  /// A one-connection server that sends `greeting` and returns what it read
  /// up to the first blank line.
  async fn one_shot(greeting: &'static [u8]) -> (u16, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
      let (mut stream, _) = listener.accept().await.unwrap();
      let mut seen = Vec::new();
      while !seen.ends_with(b"\r\n\r\n") {
        seen.push(stream.read_u8().await.unwrap());
      }
      stream.write_all(greeting).await.unwrap();
      String::from_utf8(seen).unwrap()
    });
    (port, task)
  }

  #[tokio::test]
  async fn refuses_private_targets_and_blocked_hosts() {
    let proxy = GuardProxy::start(rules(false)).await.unwrap();
    for host in [
      "127.0.0.1",
      "169.254.169.254",
      "[::1]",
      "localhost",
      "stats.g.doubleclick.net",
    ] {
      assert_eq!(ask(&proxy, host, 80).await.0, REPLY_NOT_ALLOWED, "{host}");
    }
  }

  #[tokio::test]
  async fn metadata_stays_blocked_with_local_targets_on() {
    let proxy = GuardProxy::start(rules(true)).await.unwrap();
    assert_eq!(
      ask(&proxy, "169.254.169.254", 80).await.0,
      REPLY_NOT_ALLOWED
    );
  }

  #[tokio::test]
  async fn tunnels_to_an_allowed_target() {
    let (port, server) = one_shot(b"pong").await;
    let proxy = GuardProxy::start(rules(true)).await.unwrap();
    let (code, mut stream) = ask(&proxy, "127.0.0.1", port).await;
    assert_eq!(code, REPLY_OK);
    stream.write_all(b"ping\r\n\r\n").await.unwrap();
    let mut answer = [0u8; 4];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"pong");
    assert_eq!(server.await.unwrap(), "ping\r\n\r\n");
  }

  #[tokio::test]
  async fn chains_through_the_configured_proxy_with_credentials() {
    let (port, server) = one_shot(b"HTTP/1.1 200 OK\r\n\r\npong").await;
    let config = Config {
      proxy_server: Some(format!("127.0.0.1:{port}")),
      proxy_username: Some("user".to_string()),
      proxy_password: Some("pass".to_string()),
      ..Config::from_env()
    };
    let proxy = GuardProxy::start(ProxyRules::from_config(&config, &[]).unwrap())
      .await
      .unwrap();
    let (code, mut stream) = ask(&proxy, "8.8.8.8", 443).await;
    assert_eq!(code, REPLY_OK);
    let mut answer = [0u8; 4];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"pong");
    let request = server.await.unwrap();
    assert!(request.starts_with("CONNECT 8.8.8.8:443 HTTP/1.1\r\n"));
    assert!(request.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
  }

  #[test]
  fn other_proxy_schemes_are_an_error() {
    let config = Config {
      proxy_server: Some("socks5://127.0.0.1:1080".to_string()),
      ..Config::from_env()
    };
    assert!(ProxyRules::from_config(&config, &[]).is_err());
  }

  #[tokio::test]
  async fn upstream_with_allow_local_rejects_hostnames_resolving_to_metadata() {
    let blocked_addresses = [
      IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
      IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
      IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
    ];
    for address in blocked_addresses {
      let rules = rules_with_lookup(
        true,
        upstream_at(9),
        ControlledDns::new(vec![dns_answer(address)]),
      );
      let refused = allowed_targets("metadata.example", 80, &rules).await;
      assert!(
        refused
          .as_ref()
          .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
        "{address} via hostname must stay blocked with allow_local: {refused:?}"
      );
    }
  }

  #[tokio::test]
  async fn upstream_without_allow_local_rejects_hostnames_resolving_to_loopback() {
    let rules = rules_with_lookup(
      false,
      upstream_at(9),
      ControlledDns::new(vec![dns_answer(IpAddr::V4(Ipv4Addr::LOCALHOST))]),
    );
    let refused = allowed_targets("loopback.example", 80, &rules).await;
    assert!(
      refused
        .as_ref()
        .is_err_and(|reason| reason.starts_with(INSECURE_CONNECTION)),
      "hostname resolving to loopback must be refused: {refused:?}"
    );
  }

  #[tokio::test]
  async fn upstream_with_allow_local_resolves_and_allows_loopback_hostnames() {
    let rules = rules_with_lookup(
      true,
      upstream_at(9),
      ControlledDns::new(vec![dns_answer(IpAddr::V4(Ipv4Addr::LOCALHOST))]),
    );
    assert_eq!(
      allowed_targets("loopback.example", 8080, &rules).await,
      Ok(vec![SocketAddr::from(([127, 0, 0, 1], 8080))])
    );
  }

  #[tokio::test]
  async fn guard_proxy_with_upstream_rejects_hostname_resolving_to_metadata() {
    let rules = rules_with_lookup(
      true,
      upstream_at(9),
      ControlledDns::new(vec![dns_answer(IpAddr::V4(Ipv4Addr::new(
        169, 254, 169, 254,
      )))]),
    );
    let proxy = GuardProxy::start(rules).await.unwrap();
    assert_eq!(
      ask(&proxy, "metadata.example", 80).await.0,
      REPLY_NOT_ALLOWED
    );
  }

  #[tokio::test]
  async fn guard_proxy_with_upstream_rejects_private_hostnames_before_dialing() {
    let blocked = [
      ("private.example", IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))),
      (
        "private-net.example",
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
      ),
      ("loopback.example", IpAddr::V4(Ipv4Addr::LOCALHOST)),
      (
        "metadata.example",
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
      ),
    ];
    for (host, address) in blocked {
      let rules = rules_with_lookup(
        false,
        upstream_at(9),
        ControlledDns::new(vec![dns_answer(address)]),
      );
      let proxy = GuardProxy::start(rules).await.unwrap();
      assert_eq!(
        ask(&proxy, host, 80).await.0,
        REPLY_NOT_ALLOWED,
        "{host} resolving to {address} must be refused before the upstream proxy is dialed"
      );
    }
  }

  #[tokio::test]
  async fn upstream_proxy_is_pinned_to_the_locally_validated_address() {
    let (port, server) = one_shot(b"HTTP/1.1 200 OK\r\n\r\npong").await;
    let rules = rules_with_lookup(
      false,
      upstream_at(port),
      ControlledDns::new(vec![dns_answer("93.184.216.34".parse().unwrap())]),
    );
    let proxy = GuardProxy::start(rules).await.unwrap();
    let (code, mut stream) = ask(&proxy, "public.example", 443).await;
    assert_eq!(code, REPLY_OK);
    let mut answer = [0u8; 4];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"pong");
    let request = server.await.unwrap();
    assert!(
      request.starts_with("CONNECT 93.184.216.34:443 HTTP/1.1\r\n"),
      "the upstream proxy must receive the validated IP, not the hostname: {request}"
    );
  }
}
