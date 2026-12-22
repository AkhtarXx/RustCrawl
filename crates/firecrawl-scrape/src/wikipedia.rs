//! The Wikipedia Enterprise engine, ported from
//! `apps/api/src/scraper/scrapeURL/engines/wikipedia/index.ts`: Wikimedia
//! articles come from the Enterprise On-demand API instead of the website.
//! The access token is cached in the process rather than in Redis.

use std::time::{Duration, Instant};

use firecrawl_types::net::GuardedClient;
use firecrawl_types::{Config, ProxyUsed, ScrapeFailure};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use url::Url;

use crate::EngineScrapeResult;
use crate::md_html::escape_html;
use crate::meta::ScrapeMeta;

/// `WIKI_PROJECTS`: the project suffix of each Wikimedia site's identifier.
const WIKI_PROJECTS: [(&str, &str); 7] = [
  ("wikipedia.org", "wiki"),
  ("wiktionary.org", "wiktionary"),
  ("wikisource.org", "wikisource"),
  ("wikibooks.org", "wikibooks"),
  ("wikiquote.org", "wikiquote"),
  ("wikiversity.org", "wikiversity"),
  ("wikivoyage.org", "wikivoyage"),
];

/// Where the engine sends its requests; tests point it at a local server.
struct Endpoints {
  auth: String,
  articles: String,
  /// The site's own MediaWiki API, used to resolve article redirects.
  mediawiki: String,
}

/// The cached access token and when it stops being used. The lock is held
/// while logging in, so concurrent scrapes share one login.
static TOKEN: Mutex<Option<(String, Instant)>> = Mutex::const_new(None);

#[derive(Debug, PartialEq)]
struct WikiArticle {
  name: String,
  lang: String,
  domain: String,
  project: String,
}

/// `parseWikimediaUrl`: `https://en.wikipedia.org/wiki/Web_scraping` is the
/// `Web_scraping` article of `enwiki`.
fn parse_wikimedia_url(url: &str) -> Option<WikiArticle> {
  let parsed = Url::parse(url).ok()?;
  let (lang, domain) = parsed.host_str()?.split_once('.')?;
  let (_, suffix) = WIKI_PROJECTS.iter().find(|(known, _)| *known == domain)?;
  if !matches!(lang.len(), 2 | 3) || !lang.chars().all(|c| c.is_ascii_lowercase()) {
    return None;
  }
  let path = parsed.path().strip_prefix("/wiki/")?;
  if path.is_empty() {
    return None;
  }
  // Decoded as a query value with `+` protected: the `url` crate has no
  // path-segment decoder.
  let encoded = format!("n={}", path.replace('+', "%2B").replace('&', "%26"));
  let (_, name) = url::form_urlencoded::parse(encoded.as_bytes()).next()?;
  Some(WikiArticle {
    name: name.replace(' ', "_"),
    lang: lang.to_string(),
    domain: domain.to_string(),
    project: format!("{lang}{suffix}"),
  })
}

/// `isWikimediaUrl`.
pub fn is_wikimedia_url(url: &str) -> bool {
  parse_wikimedia_url(url).is_some()
}

#[derive(Deserialize)]
struct Login {
  access_token: String,
  expires_in: u64,
}

#[derive(Deserialize)]
struct Named {
  name: Option<String>,
  url: Option<String>,
}

#[derive(Deserialize)]
struct ArticleBody {
  html: Option<String>,
}

#[derive(Deserialize)]
struct Image {
  content_url: Option<String>,
}

#[derive(Deserialize)]
struct Article {
  name: String,
  #[serde(rename = "abstract")]
  summary: Option<String>,
  article_body: Option<ArticleBody>,
  url: Option<String>,
  in_language: Option<Named>,
  is_part_of: Option<Named>,
  date_modified: Option<String>,
  categories: Option<Vec<Named>>,
  has_parts: Option<Vec<Named>>,
  image: Option<Image>,
}

fn engine_error(message: impl std::fmt::Display) -> ScrapeFailure {
  ScrapeFailure::Unknown {
    inner: format!("Wikipedia Enterprise: {message}"),
  }
}

/// `scrapeURLWithWikipedia`.
pub async fn scrape_url_with_wikipedia(
  meta: &ScrapeMeta,
  config: &Config,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  let url = meta.rewritten_url_or_url();
  let article = parse_wikimedia_url(url)
    .ok_or_else(|| engine_error(format!("{url} is not a supported Wikimedia URL")))?;
  let endpoints = Endpoints {
    auth: "https://auth.enterprise.wikimedia.com/v1/login".to_string(),
    articles: "https://api.enterprise.wikimedia.com/v2/articles".to_string(),
    mediawiki: format!("https://{}.{}/w/api.php", article.lang, article.domain),
  };
  fetch_article(meta.http_client(), config, &endpoints, url, &article).await
}

async fn fetch_article(
  http: &GuardedClient,
  config: &Config,
  endpoints: &Endpoints,
  url: &str,
  article: &WikiArticle,
) -> Result<EngineScrapeResult, ScrapeFailure> {
  let name = resolve_redirect(http, &endpoints.mediawiki, &article.name).await;
  let token = access_token(http, config, &endpoints.auth).await?;

  let mut endpoint = Url::parse(&endpoints.articles).map_err(engine_error)?;
  if let Ok(mut segments) = endpoint.path_segments_mut() {
    segments.push(&name);
  }
  let response = http
    .request(reqwest::Method::POST, endpoint.as_str())
    .await
    .map_err(engine_error)?
    .bearer_auth(token)
    .json(&json!({
      "filters": [{ "field": "is_part_of.identifier", "value": article.project }],
      "limit": 1,
    }))
    .send()
    .await
    .map_err(engine_error)?;

  let status = response.status();
  if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
    *TOKEN.lock().await = None;
    return Err(engine_error(format!(
      "authorization failed ({status}), check the credentials"
    )));
  }
  if !status.is_success() {
    let body = response.text().await.unwrap_or_default();
    return Err(engine_error(format!(
      "{name} ({}) answered {status}: {body}",
      article.project
    )));
  }
  let articles: Vec<Article> = response.json().await.map_err(engine_error)?;
  let found = articles
    .into_iter()
    .next()
    .ok_or_else(|| engine_error(format!("no article named {name} in {}", article.project)))?;
  let html = render(&found, url, &article.lang)
    .ok_or_else(|| engine_error(format!("{name} has no HTML body")))?;

  Ok(EngineScrapeResult {
    url: found.url.unwrap_or_else(|| url.to_string()),
    html,
    status_code: 200,
    content_type: Some("text/html; charset=utf-8".to_string()),
    proxy_used: ProxyUsed::Basic,
    ..EngineScrapeResult::default()
  })
}

/// `getAccessToken`: logs in and reuses the token until five minutes before
/// it expires.
async fn access_token(
  http: &GuardedClient,
  config: &Config,
  endpoint: &str,
) -> Result<String, ScrapeFailure> {
  let mut cached = TOKEN.lock().await;
  if let Some((token, valid_until)) = cached.as_ref()
    && Instant::now() < *valid_until
  {
    return Ok(token.clone());
  }
  let response = http
    .request(reqwest::Method::POST, endpoint)
    .await
    .map_err(engine_error)?
    .json(&json!({
      "username": config.wikipedia_enterprise_username,
      "password": config.wikipedia_enterprise_password,
    }))
    .send()
    .await
    .map_err(engine_error)?;
  let status = response.status();
  if !status.is_success() {
    let body = response.text().await.unwrap_or_default();
    return Err(engine_error(format!("login failed ({status}): {body}")));
  }
  let login: Login = response.json().await.map_err(engine_error)?;
  let lifetime = Duration::from_secs(login.expires_in.saturating_sub(300).max(60));
  *cached = Instant::now()
    .checked_add(lifetime)
    .map(|valid_until| (login.access_token.clone(), valid_until));
  Ok(login.access_token)
}

/// `resolveRedirect`: the Enterprise API knows articles only by their final
/// title. Any failure keeps the name as it was.
async fn resolve_redirect(http: &GuardedClient, endpoint: &str, name: &str) -> String {
  let lookup = async {
    let response = http
      .get(endpoint)
      .await?
      .query(&[
        ("action", "query"),
        ("titles", name),
        ("redirects", "1"),
        ("format", "json"),
        ("formatversion", "2"),
      ])
      .send()
      .await
      .map_err(|error| error.to_string())?;
    response
      .json::<serde_json::Value>()
      .await
      .map_err(|error| error.to_string())
  };
  let answer = match lookup.await {
    Ok(answer) => answer,
    Err(error) => {
      tracing::warn!(name, error, "Failed to resolve a Wikipedia redirect");
      return name.to_string();
    }
  };
  ["redirects", "normalized"]
    .iter()
    .find_map(|kind| {
      answer
        .get("query")?
        .get(kind)?
        .as_array()?
        .last()?
        .get("to")?
        .as_str()
    })
    .map_or_else(|| name.to_string(), |title| title.replace(' ', "_"))
}

/// Wraps the article body in a document carrying its metadata.
fn render(article: &Article, url: &str, lang: &str) -> Option<String> {
  let body = article
    .article_body
    .as_ref()?
    .html
    .as_deref()
    .filter(|html| !html.is_empty())?;
  let name_of = |named: &Option<Named>| named.as_ref().and_then(|named| named.name.clone());
  let title = escape_html(&article.name);
  let summary = escape_html(article.summary.as_deref().unwrap_or_default());
  let site = escape_html(&name_of(&article.is_part_of).unwrap_or_else(|| "Wikipedia".to_string()));
  let language = escape_html(&name_of(&article.in_language).unwrap_or_else(|| lang.to_string()));
  let address = escape_html(article.url.as_deref().unwrap_or(url));
  let modified = escape_html(article.date_modified.as_deref().unwrap_or_default());
  let image = article
    .image
    .as_ref()
    .and_then(|image| image.content_url.as_deref())
    .map(|image| {
      format!(
        "<meta property=\"og:image\" content=\"{}\">",
        escape_html(image)
      )
    })
    .unwrap_or_default();
  let list = |items: String, tag: &str, heading: &str| {
    if items.is_empty() {
      items
    } else {
      format!("<{tag}><h2>{heading}</h2><ul>{items}</ul></{tag}>")
    }
  };
  let contents: String = article
    .has_parts
    .iter()
    .flatten()
    .filter_map(|part| Some(format!("<li>{}</li>", escape_html(part.name.as_deref()?))))
    .collect();
  let categories: String = article
    .categories
    .iter()
    .flatten()
    .filter_map(|category| {
      let (name, url) = (category.name.as_deref()?, category.url.as_deref()?);
      Some(format!(
        "<li><a href=\"{}\">{}</a></li>",
        escape_html(url),
        escape_html(name)
      ))
    })
    .collect();
  Some(format!(
    "<!DOCTYPE html>\n<html lang=\"{lang}\">\n<head>\n<meta charset=\"utf-8\">\n\
     <title>{title} - {site}</title>\n\
     <meta name=\"description\" content=\"{summary}\">\n\
     <meta property=\"og:title\" content=\"{title}\">\n\
     <meta property=\"og:description\" content=\"{summary}\">\n\
     <meta property=\"og:url\" content=\"{address}\">\n{image}\n\
     <meta name=\"article:modified_time\" content=\"{modified}\">\n\
     <meta name=\"language\" content=\"{language}\">\n</head>\n<body>\n\
     <article><h1>{title}</h1>{body}</article>\n{}\n{}\n</body>\n</html>",
    list(contents, "nav", "Table of Contents"),
    list(categories, "footer", "Categories"),
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use tokio::io::{AsyncReadExt, AsyncWriteExt};

  #[test]
  fn parses_wikimedia_article_urls() {
    let parsed =
      |url: &str| parse_wikimedia_url(url).map(|article| (article.name, article.project));
    let expected = |name: &str, project: &str| Some((name.to_string(), project.to_string()));
    assert_eq!(
      parsed("https://en.wikipedia.org/wiki/Web_scraping"),
      expected("Web_scraping", "enwiki")
    );
    assert_eq!(
      parsed("https://ja.wikipedia.org/wiki/日本"),
      expected("日本", "jawiki")
    );
    assert_eq!(
      parsed("https://en.wikipedia.org/wiki/C%2B%2B#History"),
      expected("C++", "enwiki")
    );
    assert_eq!(
      parsed("https://en.wikipedia.org/wiki/AT%26T"),
      expected("AT&T", "enwiki")
    );
    assert_eq!(
      parsed("https://fr.wiktionary.org/wiki/bonjour"),
      expected("bonjour", "frwiktionary")
    );
    for url in [
      "https://www.wikipedia.org/",
      "https://en.wikipedia.org/wiki/",
      "https://en.wikipedia.org/w/index.php?title=X",
      "https://en.m.wikipedia.org/wiki/X",
      "https://commons.wikimedia.org/wiki/X",
      "https://example.com/wiki/X",
    ] {
      assert_eq!(parsed(url), None, "{url}");
    }
  }

  /// Answers the redirect lookup, the login and the article in that order,
  /// and returns the requests it saw.
  async fn fake_wikimedia(listener: tokio::net::TcpListener) -> Vec<String> {
    let answers = [
      r#"{"query":{"redirects":[{"from":"UK","to":"United Kingdom"}]}}"#,
      r#"{"access_token":"tok","expires_in":86400}"#,
      r#"[{"name":"United Kingdom","abstract":"A \"country\"","article_body":{"html":"<p>Body text</p>"},"url":"https://en.wikipedia.org/wiki/United_Kingdom","is_part_of":{"name":"Wikipedia"},"categories":[{"name":"Islands","url":"https://en.wikipedia.org/wiki/Category:Islands"}],"has_parts":[{"name":"History"}]}]"#,
    ];
    let mut seen = Vec::new();
    for answer in answers {
      let (mut socket, _) = listener.accept().await.expect("accept");
      let mut request = String::new();
      let mut buffer = [0u8; 4096];
      // Headers and body may arrive in separate reads.
      loop {
        let read = socket.read(&mut buffer).await.expect("read");
        request.push_str(&String::from_utf8_lossy(&buffer[..read]));
        let complete = request.split_once("\r\n\r\n").is_some_and(|(head, body)| {
          let length = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name
              .eq_ignore_ascii_case("content-length")
              .then(|| value.trim().parse::<usize>().ok())?
          });
          body.len() >= length.unwrap_or(0)
        });
        if complete || read == 0 {
          break;
        }
      }
      seen.push(request);
      let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
      );
      socket.write_all(response.as_bytes()).await.expect("write");
    }
    seen
  }

  #[tokio::test]
  async fn fetches_an_article_after_resolving_and_logging_in() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
      .await
      .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(fake_wikimedia(listener));

    let mut config = Config::from_env();
    config.allow_local_webhooks = true;
    config.wikipedia_enterprise_username = Some("user".to_string());
    config.wikipedia_enterprise_password = Some("pass".to_string());
    let http = GuardedClient::new(&config, 5, false, |builder| builder);
    let endpoints = Endpoints {
      auth: format!("{base}/login"),
      articles: format!("{base}/v2/articles"),
      mediawiki: format!("{base}/w/api.php"),
    };
    let url = "https://en.wikipedia.org/wiki/UK";
    let article = parse_wikimedia_url(url).expect("wikimedia url");
    let result = fetch_article(&http, &config, &endpoints, url, &article)
      .await
      .expect("article");

    assert_eq!(result.url, "https://en.wikipedia.org/wiki/United_Kingdom");
    assert!(
      result
        .html
        .contains("<title>United Kingdom - Wikipedia</title>")
    );
    assert!(result.html.contains("content=\"A &quot;country&quot;\""));
    assert!(result.html.contains("<p>Body text</p>"));
    assert!(result.html.contains("<li>History</li>"));

    let seen = server.await.expect("server");
    assert!(seen[0].contains("titles=UK"));
    assert!(seen[1].contains(r#""username":"user""#));
    assert!(seen[2].starts_with("POST /v2/articles/United_Kingdom "));
    assert!(seen[2].contains("enwiki") && seen[2].contains("Bearer tok"));
  }
}
