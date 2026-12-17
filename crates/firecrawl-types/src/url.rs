//! URL handling, ported from `apps/api/src/lib/validateUrl.ts` and the `URL`
//! zod schema in `controllers/v2/types.ts`.

use url::Url;

/// `protocolIncluded`: whether the string already carries a `scheme://`.
/// Must stay before any `.` in the string, like the original regex.
pub fn protocol_included(url: &str) -> bool {
  match url.find("://") {
    Some(idx) => {
      let prefix = &url[..idx];
      !prefix.is_empty() && !prefix.contains('.') && !prefix.contains(':')
    }
    None => false,
  }
}

/// The `.overwrite` step of the URL schema: prepend `http://` when no
/// protocol is present, so `example.com` becomes scrapeable.
pub fn normalize_protocol(url: &str) -> String {
  if protocol_included(url) {
    url.to_string()
  } else {
    format!("http://{url}")
  }
}

/// `checkUrl`: protocol must be http(s) and there must be exactly one `:` in
/// the first segment (catches `http://http://example.com`).
pub fn check_url(url: &str) -> Result<(), &'static str> {
  let parsed = Url::parse(url).map_err(|_| "Invalid URL")?;
  if parsed.scheme() != "http" && parsed.scheme() != "https" {
    return Err("Invalid URL");
  }
  let first_segment = url.split('.').next().unwrap_or_default();
  let colons = first_segment.matches(':').count();
  if colons != 1 {
    return Err("Invalid URL. Invalid protocol.");
  }
  Ok(())
}

/// The full URL schema validation: protocol normalization, http(s) only, a
/// reachable host (public TLD or IP literal) and `checkUrl`.
pub fn validate_request_url(raw: &str) -> Result<String, String> {
  let url = normalize_protocol(raw);

  let parsed = Url::parse(&url).map_err(|_| "Invalid URL".to_string())?;
  if parsed.scheme() != "http" && parsed.scheme() != "https" {
    return Err("URL uses unsupported protocol".to_string());
  }

  if !host_is_reachable(parsed.host_str()) {
    return Err("URL must have a valid top-level domain or be an IP address".to_string());
  }

  check_url(&url).map_err(|message| message.to_string())?;
  Ok(url)
}

/// `hasReachableHost`: the hostname must be an IP literal or end in something
/// shaped like a TLD. The public suffix list is deliberately not consulted:
/// it would reject hosts such as `s3.amazonaws.com` and private-network names.
fn host_is_reachable(host: Option<&str>) -> bool {
  let Some(host) = host else {
    return false;
  };
  let host = host.trim_start_matches('[').trim_end_matches(']');
  if host.parse::<std::net::IpAddr>().is_ok() {
    return true;
  }
  host
    .trim_end_matches('.')
    .rsplit_once('.')
    .is_some_and(|(_, tld)| tld.chars().count() >= 2)
}

/// `cleanHostname`: drops a leading `www.`.
fn clean_hostname(hostname: &str) -> &str {
  hostname.strip_prefix("www.").unwrap_or(hostname)
}

/// `isSameDomain`: the registrable domain (last two labels) matches.
pub fn is_same_domain(url: &str, base_url: &str) -> bool {
  match (Url::parse(url), Url::parse(base_url)) {
    (Ok(a), Ok(b)) => {
      let domain_of = |u: &Url| {
        clean_hostname(u.host_str().unwrap_or_default())
          .rsplit('.')
          .take(2)
          .collect::<Vec<_>>()
          .into_iter()
          .rev()
          .collect::<Vec<_>>()
          .join(".")
      };
      domain_of(&a) == domain_of(&b)
    }
    _ => false,
  }
}

/// `isSameSubdomain`: same domain and same subdomain labels.
pub fn is_same_subdomain(url: &str, base_url: &str) -> bool {
  match (Url::parse(url), Url::parse(base_url)) {
    (Ok(a), Ok(b)) => {
      let split = |u: &Url| {
        let host = clean_hostname(u.host_str().unwrap_or_default());
        let labels: Vec<&str> = host.split('.').collect();
        let domain = labels
          .get(labels.len().saturating_sub(2)..)
          .map(|parts| parts.join("."))
          .unwrap_or_default();
        let subdomain = labels
          .get(..labels.len().saturating_sub(2))
          .map(|parts| parts.join("."))
          .unwrap_or_default();
        (domain, subdomain)
      };
      let (domain_a, subdomain_a) = split(&a);
      let (domain_b, subdomain_b) = split(&b);
      domain_a == domain_b && subdomain_a == subdomain_b
    }
    _ => false,
  }
}

/// `checkAndUpdateURLForMap`: normalize protocol, strip the fragment, trim a
/// trailing slash and optionally drop query parameters entirely.
pub fn check_and_update_url_for_map(
  raw: &str,
  ignore_query_parameters: bool,
) -> Result<String, &'static str> {
  let mut url = normalize_protocol(raw.trim());

  if let Some(hash_idx) = url.find('#') {
    url = url[..hash_idx].trim().to_string();
  }

  match url.find('?') {
    Some(query_idx) if ignore_query_parameters => {
      url = url[..query_idx].trim().to_string();
      if url.ends_with('/') {
        url.pop();
      }
    }
    Some(query_idx) => {
      let mut base = url[..query_idx].trim().to_string();
      if base.ends_with('/') {
        base.pop();
      }
      url = format!("{base}{}", &url[query_idx..]);
    }
    None => {
      if url.ends_with('/') {
        url.pop();
      }
    }
  }

  let parsed = Url::parse(&url).map_err(|_| "Invalid URL")?;
  if parsed.scheme() != "http" && parsed.scheme() != "https" {
    return Err("Invalid URL");
  }
  Ok(url)
}

/// `removeDuplicateUrls`: dedupe by hostname+port+path+query, preferring the
/// https spelling and the non-www hostname when both spellings appear.
pub fn remove_duplicate_urls(urls: &[String]) -> Vec<String> {
  struct Entry {
    clean_url: String,
    protocol: String,
    host: String,
  }

  let mut index: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
  let mut kept: Vec<Entry> = Vec::new();

  for url in urls {
    let Ok(parsed) = Url::parse(url) else {
      continue;
    };
    let protocol = parsed.scheme().to_string();
    let host = parsed.host_str().unwrap_or_default().to_string();
    let hostname = host.trim_start_matches("www.").to_string();
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = format!("{}{}", parsed.path(), parsed.query().unwrap_or_default());
    let clean_url = match url.find('#') {
      Some(hash_idx) => url[..hash_idx].to_string(),
      None => url.clone(),
    };
    let key = format!("{hostname}{port}{path}");

    match index.get(&key) {
      None => {
        index.insert(key, kept.len());
        kept.push(Entry {
          clean_url,
          protocol,
          host,
        });
      }
      Some(&i) => {
        let replace = kept.get(i).is_some_and(|existing| {
          let prefer_https = protocol == "https" && existing.protocol == "http";
          let prefer_non_www = protocol == existing.protocol
            && !host.starts_with("www.")
            && existing.host.starts_with("www.");
          prefer_https || prefer_non_www
        });
        if replace && let Some(slot) = kept.get_mut(i) {
          *slot = Entry {
            clean_url,
            protocol,
            host,
          };
        }
      }
    }
  }

  // Final `new Set` pass over the kept URLs, preserving order.
  let mut unique: Vec<String> = Vec::new();
  for entry in kept {
    if !unique.contains(&entry.clean_url) {
      unique.push(entry.clean_url);
    }
  }
  unique
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn protocol_prepended_when_missing() {
    assert_eq!(normalize_protocol("example.com"), "http://example.com");
    assert_eq!(
      normalize_protocol("https://example.com"),
      "https://example.com"
    );
    // `://` after a dot does not count as a protocol.
    assert_eq!(
      normalize_protocol("example.com://x"),
      "http://example.com://x"
    );
  }

  #[test]
  fn rejects_double_protocol() {
    assert!(check_url("http://http://example.com").is_err());
    assert!(check_url("https://example.com").is_ok());
  }

  #[test]
  fn validates_public_hosts_only() {
    assert!(validate_request_url("https://example.com").is_ok());
    assert!(validate_request_url("http://8.8.8.8").is_ok());
    assert!(validate_request_url("http://localhost:3002").is_err());
    assert!(validate_request_url("ftp://example.com").is_err());
  }

  #[test]
  fn same_domain_checks() {
    assert!(is_same_domain(
      "https://a.example.com",
      "https://b.example.com"
    ));
    assert!(!is_same_domain("https://example.com", "https://other.org"));
    assert!(is_same_subdomain(
      "https://a.example.com",
      "https://a.example.com"
    ));
    assert!(!is_same_subdomain(
      "https://a.example.com",
      "https://b.example.com"
    ));
  }

  #[test]
  fn map_url_normalization() {
    assert_eq!(
      check_and_update_url_for_map("example.com/page/", false).expect("map url"),
      "http://example.com/page"
    );
    assert_eq!(
      check_and_update_url_for_map("example.com/page/?a=1", true).expect("map url"),
      "http://example.com/page"
    );
  }

  #[test]
  fn duplicate_removal_prefers_https_and_non_www() {
    let urls = vec![
      "http://example.com/a".to_string(),
      "https://example.com/a".to_string(),
      "https://www.example.com/a".to_string(),
      "https://example.com/b".to_string(),
    ];
    let unique = remove_duplicate_urls(&urls);
    assert_eq!(
      unique,
      vec!["https://example.com/a", "https://example.com/b"]
    );
  }
}
