//! Deterministic contact extraction, ported from
//! `apps/api/src/scraper/scrapeURL/lib/extractContacts.ts`.
//!
//! Emails and international/E.164 phone numbers are extracted from `mailto:` /
//! `tel:` links and visible text (or code-stripped Markdown for text/markdown
//! content types), then deduplicated in first-seen order.
use crate::transformers::is_markdown_content_type;
use kuchikiki::{NodeRef, parse_html, traits::TendrilSink};
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

fn compile(pattern: &str) -> Option<Regex> {
  Regex::new(pattern).ok()
}

static EMAIL_LOCAL_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"^[a-z0-9](?:[a-z0-9._%+-]{0,62}[a-z0-9])?$"));
static EMAIL_LABEL_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$"));
static RETINA_DOMAIN_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"(?i)^[0-9]+(?:\.[0-9]+)?x\."));
static ASSET_VERSION_DOMAIN_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"(?i)^(?:v[0-9]+(?:\.[0-9]+)*|[0-9]+\.[0-9]+(?:\.[0-9]+)*)\."));
static ANGLE_BRACKET_RE: LazyLock<Option<Regex>> = LazyLock::new(|| compile(r"<([^>]+)>"));
static URL_STRIP_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r#"(?i)\b(?:https?|ftps?)://[^\s<>"'`)\]]+"#));
static MD_ESCAPED_CONTACT_CHAR_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"\\([_.*+\-])"));
static MD_MAILTO_LINK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  compile(r#"(?i)\[[^\]]*\]\(\s*<?(mailto:[^)\s>]+)>?(?:\s+["'][^"']*["'])?\s*\)"#)
});
static MD_MAILTO_AUTOLINK_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"(?i)<(mailto:[^>\s]+)>"));
static MD_TEL_LINK_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r#"(?i)\[[^\]]*\]\(\s*<?(tel:[^)\s>]+)>?(?:\s+["'][^"']*["'])?\s*\)"#));
static MD_TEL_AUTOLINK_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"(?i)<(tel:[^>\s]+)>"));
static MD_LINK_DEST_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r#"(\[[^\]]*\])\(\s*(?:<[^>\n]*>|[^)\s]+)(?:\s+["'][^"']*["'])?\s*\)"#));

static NANP_10_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"^[2-9][0-9]{2}[2-9][0-9]{6}$"));
static NANP_11_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"^1[2-9][0-9]{2}[2-9][0-9]{6}$"));
static INTL_NANP_PHONE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  compile(
    r"\+1(?:[ \t.\-]?\([2-9][0-9]{2}\)[ \t.\-]?|[ \t.\-]?[2-9][0-9]{2}[ \t.\-]?)[2-9][0-9]{2}[ \t.\-]?[0-9]{4}",
  )
});
static INTL_GENERAL_PHONE_RE: LazyLock<Option<Regex>> =
  LazyLock::new(|| compile(r"\+[0-9]{1,3}(?:[ \t.\-]?\([0-9]{1,5}\))?(?:[ \t.\-]?[0-9]){4,14}"));
static LOCAL_NANP_PAREN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  compile(r"(?:1[ \t.\-]?)?\(([2-9][0-9]{2})\)[ \t.\-]{0,2}([2-9][0-9]{2})[ \t.\-]([0-9]{4})")
});
static LOCAL_NANP_SEP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
  compile(r"(?:1([ \t.\-]))?([2-9][0-9]{2})([ \t.\-])([2-9][0-9]{2})([ \t.\-])([0-9]{4})")
});
static PHONE_CONTEXT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| compile(r"^\+[0-9]{1,3}$"));
static TRUNK_ZERO_RE: LazyLock<Option<Regex>> = LazyLock::new(|| compile(r"^[ \t.\-]*\(0\)"));
static SVG_TAGS: &[&str] = &["script", "style", "noscript", "template", "svg"];
static BLOCK_TAGS: &[&str] = &[
  "address",
  "article",
  "aside",
  "blockquote",
  "br",
  "dd",
  "div",
  "dl",
  "dt",
  "fieldset",
  "figcaption",
  "figure",
  "footer",
  "form",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "header",
  "hr",
  "li",
  "main",
  "nav",
  "ol",
  "p",
  "pre",
  "section",
  "table",
  "tbody",
  "td",
  "tfoot",
  "th",
  "thead",
  "tr",
  "ul",
];

// ---------------------------------------------------------------------------
// Visible text
// ---------------------------------------------------------------------------

fn extract_visible_text(root: &NodeRef) -> String {
  let mut parts = Vec::new();
  let mut last_chunk = String::new();
  // Iterative traversal: an explicit stack avoids stack overflow on deeply
  // nested attacker-controlled HTML. `true` marks a block-element exit.
  let mut stack: Vec<(NodeRef, bool)> = root.children().rev().map(|child| (child, false)).collect();
  while let Some((node, exiting)) = stack.pop() {
    if exiting {
      if last_chunk.as_str() != "\n" && !parts.is_empty() {
        parts.push("\n".to_string());
        last_chunk = "\n".to_string();
      }
      continue;
    }
    if let Some(text) = node.as_text() {
      let data = text.borrow().clone();
      if data.is_empty() {
        continue;
      }
      if !parts.is_empty()
        && last_chunk.as_str() != "\n"
        && !last_chunk.ends_with('@')
        && !data.starts_with('@')
        && !last_chunk.chars().last().is_some_and(char::is_whitespace)
        && !data.chars().next().is_some_and(char::is_whitespace)
      {
        parts.push(" ".to_string());
      }
      parts.push(data.clone());
      last_chunk = data;
      continue;
    }
    if let Some(element) = node.as_element() {
      let tag = element.name.local.as_ref().to_ascii_lowercase();
      if SVG_TAGS.contains(&tag.as_str()) {
        continue;
      }
      let is_block = BLOCK_TAGS.contains(&tag.as_str());
      if is_block && last_chunk.as_str() != "\n" && !parts.is_empty() {
        parts.push("\n".to_string());
        last_chunk = "\n".to_string();
      }
      if is_block {
        stack.push((node.clone(), true));
      }
      for child in node.children().rev() {
        stack.push((child, false));
      }
      continue;
    }
    for child in node.children().rev() {
      stack.push((child, false));
    }
  }
  parts.concat()
}

// ---------------------------------------------------------------------------
// Markdown code stripping
// ---------------------------------------------------------------------------

static FENCE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| compile(r"^[ \t]{0,3}(`{3,}|~{3,})"));

fn strip_fenced_code(text: &str) -> String {
  let mut out: Vec<String> = Vec::new();
  let mut fence: Option<(char, usize)> = None;
  for line in text.split('\n') {
    let matched = FENCE_RE
      .as_ref()
      .and_then(|re| re.captures(line))
      .and_then(|caps| caps.get(1).map(|m| (m.as_str().to_string(), m.end())));
    if let Some((fence_char, fence_len)) = fence {
      let closes = matched.as_ref().is_some_and(|(run, end)| {
        run.starts_with(fence_char)
          && run.len() >= fence_len
          && line.get(*end..).is_some_and(|rest| rest.trim().is_empty())
      });
      if closes {
        fence = None;
      }
      out.push(String::new());
      continue;
    }
    if let Some((run, _)) = matched {
      fence = run.chars().next().map(|c| (c, run.len()));
      out.push(String::new());
      continue;
    }
    out.push(line.to_string());
  }
  out.join("\n")
}

fn blank_code_spans(line: &str) -> String {
  fn backtick_run(chars: &[char], start: usize) -> usize {
    chars.iter().skip(start).take_while(|&&c| c == '`').count()
  }
  let chars: Vec<char> = line.chars().collect();
  let mut out = String::with_capacity(line.len());
  let mut i = 0_usize;
  while let Some(&c) = chars.get(i) {
    if c != '`' {
      out.push(c);
      i = i.saturating_add(1);
      continue;
    }
    let open = backtick_run(&chars, i);
    let mut j = i.saturating_add(open);
    let mut close = None;
    while let Some(&inner) = chars.get(j) {
      if inner == '`' && backtick_run(&chars, j) >= open {
        close = Some(j);
        break;
      }
      j = j.saturating_add(1);
    }
    match close {
      Some(close) => {
        out.push(' ');
        i = close.saturating_add(open);
      }
      None => {
        out.push(c);
        i = i.saturating_add(1);
      }
    }
  }
  out
}

pub(crate) fn strip_markdown_code(text: &str) -> String {
  strip_fenced_code(text)
    .split('\n')
    .map(blank_code_spans)
    .collect::<Vec<_>>()
    .join("\n")
}

// ---------------------------------------------------------------------------
// Emails
// ---------------------------------------------------------------------------

fn is_local_byte(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_domain_byte(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-')
}

fn is_icann_domain(domain: &str) -> bool {
  use psl::Psl as _;
  let Some(suffix) = psl::List.suffix(domain.as_bytes()) else {
    return false;
  };
  match suffix.typ() {
    Some(psl::Type::Icann) => domain.len() > suffix.as_bytes().len(),
    Some(psl::Type::Private) => {
      // tldts runs with `allowPrivateDomains: false`: ignore private suffixes
      // and fall back to the last-label ICANN suffix.
      let Some(tld) = domain.rsplit('.').next() else {
        return false;
      };
      let info = psl::List.find([tld.as_bytes()].into_iter());
      info.typ == Some(psl::Type::Icann)
        && domain.len() > tld.len().saturating_add(1)
        && domain.rsplit_once('.').is_some()
    }
    _ => false,
  }
}

pub(crate) fn is_valid_email(raw: &str) -> bool {
  let candidate = raw.trim().to_ascii_lowercase();
  if candidate.is_empty() || candidate.len() > 254 {
    return false;
  }
  let Some(at_index) = candidate.find('@') else {
    return false;
  };
  if at_index == 0 || at_index != candidate.rfind('@').unwrap_or(at_index) {
    return false;
  }
  let Some(local) = candidate.get(..at_index) else {
    return false;
  };
  let Some(domain) = candidate.get(at_index.saturating_add(1)..) else {
    return false;
  };
  if local.is_empty()
    || local.len() > 64
    || local.contains("..")
    || !EMAIL_LOCAL_RE.as_ref().is_some_and(|re| re.is_match(local))
  {
    return false;
  }
  if domain.len() < 4
    || domain.len() > 253
    || domain.starts_with('.')
    || domain.ends_with('.')
    || domain.contains("..")
  {
    return false;
  }
  if RETINA_DOMAIN_RE
    .as_ref()
    .is_some_and(|re| re.is_match(domain))
  {
    return false;
  }
  let labels: Vec<&str> = domain.split('.').collect();
  if labels.len() < 2
    || !labels
      .iter()
      .all(|label| EMAIL_LABEL_RE.as_ref().is_some_and(|re| re.is_match(label)))
  {
    return false;
  }
  let tld = labels.last().copied().unwrap_or_default();
  if matches!(tld, "zip" | "mov" | "sh" | "rs" | "md" | "py")
    && ASSET_VERSION_DOMAIN_RE
      .as_ref()
      .is_some_and(|re| re.is_match(domain))
  {
    return false;
  }
  is_icann_domain(domain)
}

fn add_email_if_valid(raw: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
  let normalized = raw.trim().to_ascii_lowercase();
  if !seen.contains(&normalized) && is_valid_email(&normalized) {
    seen.insert(normalized.clone());
    out.push(normalized);
  }
}

fn safe_decode_uri_component(value: &str) -> String {
  let bytes = value.as_bytes();
  let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
  let mut i = 0_usize;
  while let Some(&byte) = bytes.get(i) {
    if byte == b'%' {
      let hex = bytes.get(i.saturating_add(1)..i.saturating_add(3));
      let decoded = hex.and_then(|pair| {
        let hi = char::from_u32(u32::from(*pair.first()?))?.to_digit(16)?;
        let lo = char::from_u32(u32::from(*pair.get(1)?))?.to_digit(16)?;
        Some((hi.saturating_mul(16).saturating_add(lo)) as u8)
      });
      if let Some(decoded) = decoded {
        out.push(decoded);
        i = i.saturating_add(3);
        continue;
      }
      return value.to_string();
    }
    out.push(byte);
    i = i.saturating_add(1);
  }
  String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

fn extract_emails_from_mailto_href(href: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
  let Some(without_scheme) = href.get("mailto:".len()..) else {
    return;
  };
  let address_part = without_scheme.split(['?', '#']).next().unwrap_or_default();
  let decoded = safe_decode_uri_component(address_part);
  for recipient in decoded.split([',', ';']) {
    let trimmed = recipient.trim();
    if trimmed.is_empty() {
      continue;
    }
    if trimmed.contains('<') && trimmed.contains('>') {
      if let Some(re) = ANGLE_BRACKET_RE.as_ref() {
        for capture in re.captures_iter(trimmed) {
          if let Some(email) = capture.get(1) {
            add_email_if_valid(email.as_str(), seen, out);
          }
        }
      }
    } else {
      add_email_if_valid(trimmed, seen, out);
    }
  }
}

/// Expands the email-shaped span around the `@` at byte offset `at`.
/// Returns `(start, end)` or `None` when a trailing double-dot makes the
/// candidate unmatchable (mirroring `EMAIL_RE`'s lookahead).
fn email_span(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
  let len = bytes.len();
  // An `@` not preceded by a local-part byte cannot start an email-shaped
  // span; rejecting it here keeps pathological runs of `@` linear.
  if at == 0
    || !bytes
      .get(at.saturating_sub(1))
      .is_some_and(|b| is_local_byte(*b))
  {
    return None;
  }
  let mut start = at;
  while start > 0
    && bytes
      .get(start.saturating_sub(1))
      .is_some_and(|b| is_local_byte(*b))
  {
    start = start.saturating_sub(1);
  }
  let mut end = at.saturating_add(1);
  while end < len && bytes.get(end).is_some_and(|b| is_domain_byte(*b)) {
    end = end.saturating_add(1);
  }
  let mut trailing_dots = 0_usize;
  let mut probe = end;
  while probe > at.saturating_add(1) && bytes.get(probe.saturating_sub(1)) == Some(&b'.') {
    trailing_dots = trailing_dots.saturating_add(1);
    probe = probe.saturating_sub(1);
  }
  if trailing_dots >= 2 {
    return None;
  }
  if trailing_dots == 1 {
    end = probe;
  }
  Some((start, end))
}

fn scan_text_for_emails(raw_text: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
  let Some(url_re) = URL_STRIP_RE.as_ref() else {
    return;
  };
  let text = url_re.replace_all(raw_text, " ");
  let bytes = text.as_bytes();
  let len = bytes.len();
  for at in 0..len {
    if bytes.get(at) != Some(&b'@') {
      continue;
    }
    let Some((start, end)) = email_span(bytes, at) else {
      continue;
    };
    let Some(candidate) = text.get(start..end) else {
      continue;
    };
    if let Some(next) = text.get(end..).and_then(|rest| rest.chars().next()) {
      if matches!(next, '_' | '%' | '+' | '-') {
        continue;
      }
      if next == '.'
        && text
          .get(end.saturating_add(1)..)
          .and_then(|rest| rest.chars().next())
          .is_some_and(|c| c.is_ascii_alphanumeric() || c == '.')
      {
        continue;
      }
    }
    if let Some(prev) = text.get(..start).and_then(|s| s.chars().next_back()) {
      if prev == '/' || prev == '\\' {
        continue;
      }
      if prev == ':' {
        let prefix_start = start.saturating_sub(7);
        let prefix = text
          .get(prefix_start..start)
          .unwrap_or_default()
          .to_ascii_lowercase();
        if prefix != "mailto:" {
          continue;
        }
      }
    }
    if scp_tail(&text, end) {
      continue;
    }
    add_email_if_valid(candidate, seen, out);
  }
}

/// `^:[A-Za-z0-9_./~-]` on the two characters following the match: skip SCP
/// and Git SSH remotes such as `git@github.com:org/repo.git`.
fn scp_tail(text: &str, end: usize) -> bool {
  let mut chars = text.get(end..).into_iter().flat_map(str::chars);
  let Some(':') = chars.next() else {
    return false;
  };
  chars
    .next()
    .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '~' | '-'))
}

pub(crate) fn extract_emails(content: &str, content_type: Option<&str>) -> Vec<String> {
  let mut seen = HashSet::new();
  let mut emails = Vec::new();
  if is_markdown_content_type(content_type) {
    let body = strip_markdown_code(content);
    if let Some(re) = MD_MAILTO_LINK_RE.as_ref() {
      for capture in re.captures_iter(&body) {
        if let Some(href) = capture.get(1) {
          extract_emails_from_mailto_href(href.as_str(), &mut seen, &mut emails);
        }
      }
    }
    if let Some(re) = MD_MAILTO_AUTOLINK_RE.as_ref() {
      for capture in re.captures_iter(&body) {
        if let Some(href) = capture.get(1) {
          extract_emails_from_mailto_href(href.as_str(), &mut seen, &mut emails);
        }
      }
    }
    let mut text = body.clone();
    if let Some(re) = MD_MAILTO_LINK_RE.as_ref() {
      text = re.replace_all(&text, " ").into_owned();
    }
    if let Some(re) = MD_MAILTO_AUTOLINK_RE.as_ref() {
      text = re.replace_all(&text, " ").into_owned();
    }
    if let Some(re) = MD_LINK_DEST_RE.as_ref() {
      text = re.replace_all(&text, "$1").into_owned();
    }
    if let Some(re) = MD_ESCAPED_CONTACT_CHAR_RE.as_ref() {
      text = re.replace_all(&text, "$1").into_owned();
    }
    scan_text_for_emails(&text, &mut seen, &mut emails);
    return emails;
  }

  let root = parse_html().one(content).document_node;
  if let Ok(anchors) = root.select("a[href]") {
    for anchor in anchors {
      let attrs = anchor.attributes.borrow();
      let Some(href) = attrs.get("href").map(str::trim) else {
        continue;
      };
      if !href
        .get(.."mailto:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
      {
        continue;
      }
      extract_emails_from_mailto_href(href, &mut seen, &mut emails);
    }
  }
  scan_text_for_emails(&extract_visible_text(&root), &mut seen, &mut emails);
  emails
}

// ---------------------------------------------------------------------------
// Phone numbers
// ---------------------------------------------------------------------------

fn match_itu_country_code(digits: &str) -> Option<&'static str> {
  const ONE: &[&str] = &["1", "7"];
  const TWO: &[&str] = &[
    "20", "27", "30", "31", "32", "33", "34", "36", "39", "40", "41", "43", "44", "45", "46", "47",
    "48", "49", "51", "52", "53", "54", "55", "56", "57", "58", "60", "61", "62", "63", "64", "65",
    "66", "81", "82", "84", "86", "90", "91", "92", "93", "94", "95", "98",
  ];
  const THREE: &[&str] = &[
    "211", "212", "213", "216", "218", "220", "221", "222", "223", "224", "225", "226", "227",
    "228", "229", "230", "231", "232", "233", "234", "235", "236", "237", "238", "239", "240",
    "241", "242", "243", "244", "245", "246", "247", "248", "249", "250", "251", "252", "253",
    "254", "255", "256", "257", "258", "260", "261", "262", "263", "264", "265", "266", "267",
    "268", "269", "290", "291", "297", "298", "299", "350", "351", "352", "353", "354", "355",
    "356", "357", "358", "359", "370", "371", "372", "373", "374", "375", "376", "377", "378",
    "380", "381", "382", "383", "385", "386", "387", "389", "420", "421", "423", "500", "501",
    "502", "503", "504", "505", "506", "507", "508", "509", "590", "591", "592", "593", "594",
    "595", "596", "597", "598", "599", "670", "672", "673", "674", "675", "676", "677", "678",
    "679", "680", "681", "682", "683", "685", "686", "687", "688", "689", "690", "691", "692",
    "800", "808", "850", "852", "853", "855", "856", "870", "878", "880", "881", "882", "883",
    "886", "888", "960", "961", "962", "963", "964", "965", "966", "967", "968", "970", "971",
    "972", "973", "974", "975", "976", "977", "979", "992", "993", "994", "995", "996", "998",
  ];
  for code in ONE {
    if digits.starts_with(code) {
      return Some(code);
    }
  }
  for code in TWO {
    if digits.starts_with(code) {
      return Some(code);
    }
  }
  THREE
    .iter()
    .find(|&code| digits.starts_with(code))
    .map(|v| v as _)
}

fn has_balanced_parentheses(raw: &str) -> bool {
  let mut depth = 0_i32;
  let mut groups = 0_i32;
  for ch in raw.chars() {
    if ch == '(' {
      depth = depth.saturating_add(1);
      groups = groups.saturating_add(1);
      if depth > 1 || groups > 1 {
        return false;
      }
    } else if ch == ')' {
      depth = depth.saturating_sub(1);
      if depth < 0 {
        return false;
      }
    }
  }
  depth == 0
}

fn digits_only(raw: &str) -> String {
  raw.chars().filter(char::is_ascii_digit).collect()
}

fn normalize_international_phone(raw: &str) -> Option<String> {
  let trimmed = raw.trim();
  let after_plus = trimmed.strip_prefix('+')?;
  let raw_digits = digits_only(after_plus);
  let country_code = match_itu_country_code(&raw_digits)?;
  let mut consumed_digits = 0_usize;
  let mut split_index = 0_usize;
  for (idx, ch) in after_plus.char_indices() {
    if consumed_digits >= country_code.len() {
      break;
    }
    if ch.is_ascii_digit() {
      consumed_digits = consumed_digits.saturating_add(1);
    }
    split_index = idx.saturating_add(ch.len_utf8());
  }
  let mut rest = after_plus.get(split_index..).unwrap_or_default();
  if let Some(re) = TRUNK_ZERO_RE.as_ref()
    && let Some(found) = re.find(rest)
  {
    rest = rest.get(found.end()..).unwrap_or_default();
  }
  let digits = format!("{country_code}{}", digits_only(rest));
  if digits.len() < 7 || digits.len() > 15 {
    return None;
  }
  let subscriber = digits.get(country_code.len()..).unwrap_or_default();
  if subscriber.is_empty() || subscriber.chars().all(|c| c == '0') {
    return None;
  }
  if country_code == "1" && !NANP_11_RE.as_ref().is_some_and(|re| re.is_match(&digits)) {
    return None;
  }
  Some(format!("+{digits}"))
}

fn normalize_tel_href(href: &str) -> Option<String> {
  let without_scheme = safe_decode_uri_component(href.get("tel:".len()..)?);
  let without_scheme = without_scheme.trim();
  if without_scheme.is_empty() {
    return None;
  }
  let mut parts = without_scheme.split(';');
  let mut number_part = parts.next().unwrap_or_default().trim().to_string();
  if number_part.is_empty() {
    return None;
  }
  let mut phone_context: Option<String> = None;
  for param in parts {
    let Some((key, value)) = param.split_once('=') else {
      continue;
    };
    if key.trim().eq_ignore_ascii_case("phone-context") {
      let value = value.trim();
      if value.starts_with('+') {
        phone_context = Some(value.to_string());
      }
    }
  }
  if !number_part.starts_with('+')
    && let Some(context) = phone_context.as_deref()
    && PHONE_CONTEXT_RE
      .as_ref()
      .is_some_and(|re| re.is_match(context))
  {
    let local_digits = digits_only(&number_part);
    let local_digits = local_digits.trim_start_matches('0');
    number_part = format!("{context}{local_digits}");
  }
  if number_part.starts_with('+') {
    return normalize_international_phone(&number_part);
  }
  let digits = digits_only(&number_part);
  if digits.starts_with("00") && (9..=17).contains(&digits.len()) {
    let intl = format!("+{}", digits.get(2..).unwrap_or_default());
    if let Some(value) = normalize_international_phone(&intl) {
      return Some(value);
    }
  }
  if NANP_10_RE.as_ref().is_some_and(|re| re.is_match(&digits)) {
    return Some(format!("+1{digits}"));
  }
  if NANP_11_RE.as_ref().is_some_and(|re| re.is_match(&digits)) {
    return Some(format!("+{digits}"));
  }
  None
}

struct PhoneSpan {
  start: usize,
  end: usize,
  value: Option<String>,
}

fn trim_trailing_ratio_or_time_token(text: &str, start: usize, raw_match: &str) -> (String, usize) {
  let mut raw = raw_match.to_string();
  let mut end = start.saturating_add(raw.len());
  while let Some(next) = text.get(end..).and_then(|rest| rest.chars().next()) {
    if next != '/' && next != ':' {
      break;
    }
    let bytes = raw.as_bytes();
    let mut idx = bytes.len();
    while idx > 0
      && bytes
        .get(idx.saturating_sub(1))
        .is_some_and(u8::is_ascii_digit)
    {
      idx = idx.saturating_sub(1);
    }
    if idx == bytes.len() {
      break;
    }
    let digit_start = idx;
    while idx > 0 && matches!(bytes.get(idx.saturating_sub(1)), Some(&b' ') | Some(&b'\t')) {
      idx = idx.saturating_sub(1);
    }
    if idx == digit_start {
      break;
    }
    raw.truncate(idx);
    end = start.saturating_add(raw.len());
  }
  (raw, end)
}

fn intl_boundary_ok(text: &str, start: usize, end: usize) -> bool {
  if let Some(prev) = text.get(..start).and_then(|s| s.chars().next_back())
    && (prev.is_ascii_alphanumeric() || matches!(prev, '_' | '+'))
  {
    return false;
  }
  if let Some(next) = text.get(end..).and_then(|s| s.chars().next())
    && (next.is_ascii_alphanumeric() || next == '_')
  {
    return false;
  }
  true
}

fn local_nanp_boundary_ok(text: &str, start: usize, end: usize) -> bool {
  if let Some(prev) = text.get(..start).and_then(|s| s.chars().next_back())
    && (prev.is_ascii_alphanumeric() || matches!(prev, '_' | '+' | '.' | '-' | '/'))
  {
    return false;
  }
  if let Some(next) = text.get(end..).and_then(|s| s.chars().next()) {
    if next.is_ascii_alphanumeric() || matches!(next, '_' | '-' | '/') {
      return false;
    }
    if next == '.'
      && text
        .get(end.saturating_add(1)..)
        .and_then(|s| s.chars().next())
        .is_some_and(|c| c.is_ascii_digit())
    {
      return false;
    }
  }
  true
}

/// Replaces email-shaped spans with a single space, like `EMAIL_RE` in
/// `scanTextForPhones`, so digits in addresses never look like phone numbers.
fn strip_emails_for_phones(text: &str) -> String {
  let bytes = text.as_bytes();
  let len = bytes.len();
  let mut out = String::with_capacity(text.len());
  let mut last_copied = 0_usize;
  for at in 0..len {
    if bytes.get(at) != Some(&b'@') {
      continue;
    }
    let Some((start, end)) = email_span(bytes, at) else {
      continue;
    };
    if start < last_copied || start == at || end <= at.saturating_add(1) {
      continue;
    }
    let Some(candidate) = text.get(start..end) else {
      continue;
    };
    let Some((local, domain)) = candidate.split_once('@') else {
      continue;
    };
    if local.is_empty()
      || domain.len() < 3
      || !domain.contains('.')
      || domain.ends_with('.')
      || !local
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
      || !local
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
      continue;
    }
    if let Some(prefix) = text.get(last_copied..start) {
      out.push_str(prefix);
    }
    out.push(' ');
    last_copied = end;
  }
  if let Some(rest) = text.get(last_copied..) {
    out.push_str(rest);
  }
  out
}

fn scan_text_for_phones(raw_text: &str, seen: &mut HashSet<String>, phones: &mut Vec<String>) {
  let mut text = raw_text.to_string();
  if let Some(re) = URL_STRIP_RE.as_ref() {
    text = re.replace_all(&text, " ").into_owned();
  }
  let text = strip_emails_for_phones(&text);

  let mut matches: Vec<PhoneSpan> = Vec::new();
  if let Some(re) = INTL_NANP_PHONE_RE.as_ref() {
    for found in re.find_iter(&text) {
      let raw = found.as_str();
      if !intl_boundary_ok(&text, found.start(), found.end()) {
        continue;
      }
      let normalized = has_balanced_parentheses(raw)
        .then(|| normalize_international_phone(raw))
        .flatten();
      matches.push(PhoneSpan {
        start: found.start(),
        end: found.end(),
        value: normalized,
      });
    }
  }
  if let Some(re) = INTL_GENERAL_PHONE_RE.as_ref() {
    for found in re.find_iter(&text) {
      let start = found.start();
      let (raw, end) = trim_trailing_ratio_or_time_token(&text, start, found.as_str());
      if !intl_boundary_ok(&text, start, end) {
        continue;
      }
      let normalized = has_balanced_parentheses(&raw)
        .then(|| normalize_international_phone(&raw))
        .flatten();
      matches.push(PhoneSpan {
        start,
        end,
        value: normalized,
      });
    }
  }
  if let Some(re) = LOCAL_NANP_PAREN_RE.as_ref() {
    for capture in re.captures_iter(&text) {
      let Some(found) = capture.get(0) else {
        continue;
      };
      if !local_nanp_boundary_ok(&text, found.start(), found.end()) {
        continue;
      }
      let digits = format!(
        "{}{}{}",
        capture.get(1).map_or("", |m| m.as_str()),
        capture.get(2).map_or("", |m| m.as_str()),
        capture.get(3).map_or("", |m| m.as_str()),
      );
      if NANP_10_RE.as_ref().is_some_and(|re| re.is_match(&digits)) {
        matches.push(PhoneSpan {
          start: found.start(),
          end: found.end(),
          value: Some(format!("+1{digits}")),
        });
      }
    }
  }
  if let Some(re) = LOCAL_NANP_SEP_RE.as_ref() {
    for capture in re.captures_iter(&text) {
      let Some(found) = capture.get(0) else {
        continue;
      };
      if !local_nanp_boundary_ok(&text, found.start(), found.end()) {
        continue;
      }
      let sep1 = capture.get(3).map_or("", |m| m.as_str());
      let sep2 = capture.get(5).map_or("", |m| m.as_str());
      if sep1 != sep2 {
        continue;
      }
      let digits = format!(
        "{}{}{}",
        capture.get(2).map_or("", |m| m.as_str()),
        capture.get(4).map_or("", |m| m.as_str()),
        capture.get(6).map_or("", |m| m.as_str()),
      );
      if NANP_10_RE.as_ref().is_some_and(|re| re.is_match(&digits)) {
        matches.push(PhoneSpan {
          start: found.start(),
          end: found.end(),
          value: Some(format!("+1{digits}")),
        });
      }
    }
  }

  matches.sort_by(|a, b| {
    a.start
      .cmp(&b.start)
      .then_with(|| b.value.is_some().cmp(&a.value.is_some()))
      .then_with(|| b.end.cmp(&a.end))
  });
  let mut last_end: Option<usize> = None;
  for item in matches {
    if last_end.is_some_and(|last| item.start < last) {
      continue;
    }
    last_end = Some(item.end);
    if let Some(value) = item.value
      && !seen.contains(&value)
    {
      seen.insert(value.clone());
      phones.push(value);
    }
  }
}

pub(crate) fn extract_phone_numbers(content: &str, content_type: Option<&str>) -> Vec<String> {
  let mut seen = HashSet::new();
  let mut phones = Vec::new();
  let push_phone = |seen: &mut HashSet<String>, phones: &mut Vec<String>, value: Option<String>| {
    if let Some(value) = value
      && !seen.contains(&value)
    {
      seen.insert(value.clone());
      phones.push(value);
    }
  };
  if is_markdown_content_type(content_type) {
    let body = strip_markdown_code(content);
    if let Some(re) = MD_TEL_LINK_RE.as_ref() {
      for capture in re.captures_iter(&body) {
        if let Some(href) = capture.get(1) {
          push_phone(&mut seen, &mut phones, normalize_tel_href(href.as_str()));
        }
      }
    }
    if let Some(re) = MD_TEL_AUTOLINK_RE.as_ref() {
      for capture in re.captures_iter(&body) {
        if let Some(href) = capture.get(1) {
          push_phone(&mut seen, &mut phones, normalize_tel_href(href.as_str()));
        }
      }
    }
    let mut text = body.clone();
    if let Some(re) = MD_TEL_LINK_RE.as_ref() {
      text = re.replace_all(&text, " ").into_owned();
    }
    if let Some(re) = MD_TEL_AUTOLINK_RE.as_ref() {
      text = re.replace_all(&text, " ").into_owned();
    }
    if let Some(re) = MD_LINK_DEST_RE.as_ref() {
      text = re.replace_all(&text, "$1").into_owned();
    }
    if let Some(re) = MD_ESCAPED_CONTACT_CHAR_RE.as_ref() {
      text = re.replace_all(&text, "$1").into_owned();
    }
    scan_text_for_phones(&text, &mut seen, &mut phones);
    return phones;
  }

  let root = parse_html().one(content).document_node;
  if let Ok(anchors) = root.select("a[href]") {
    for anchor in anchors {
      let attrs = anchor.attributes.borrow();
      let Some(href) = attrs.get("href").map(str::trim) else {
        continue;
      };
      if !href
        .get(.."tel:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("tel:"))
      {
        continue;
      }
      push_phone(&mut seen, &mut phones, normalize_tel_href(href));
    }
  }
  scan_text_for_phones(&extract_visible_text(&root), &mut seen, &mut phones);
  phones
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn extracts_deduplicated_emails_from_mailto_and_visible_text() {
    let html = r#"
      <html><body>
        <a href="mailto:Sales@Example.com?subject=Hello">Email Sales</a>
        <a href="MAILTO:alice%2Bpress@sub.example.co.uk,bob@example.org">Multi</a>
        <a href="mailto:Support%20Team%20%3Csupport@example.io%3E">Support</a>
        <p>Contact us at sales@example.com or a@example.dev.</p>
        <table><tr><td>billing@example.com</td><td>Department</td></tr></table>
        <p>Obfuscated: <span>hello</span>@<span>acme.ai</span> and team&#64;acme.org</p>
      </body></html>
    "#;
    assert_eq!(
      extract_emails(html, None),
      vec![
        "sales@example.com",
        "alice+press@sub.example.co.uk",
        "bob@example.org",
        "support@example.io",
        "a@example.dev",
        "billing@example.com",
        "hello@acme.ai",
        "team@acme.org",
      ]
    );
  }

  #[test]
  fn skips_retina_assets_scripts_invalid_tlds_and_url_credentials() {
    let html = r#"
      <html>
        <head>
          <script>const hidden = "secret@example.com";</script>
          <style>.hero { background: url(hero@2x.png); }</style>
        </head>
        <body>
          <img src="/img/logo@2x.png" alt="logo@2x.png" />
          <p>Assets: foo@2x.png, hero@3x.webp, icon@1.5x.svg, photo@2x.jpg,
            clip@2x.mov, archive@2x.zip, pkg@v2.zip, bundle@1.2.3.js, style@v2.css, font@2.woff2.</p>
          <p>Not emails: https://user:pass@example.com/path,
            https://alice@example.com,
            git clone git@github.com:firecrawl/firecrawl.git,
            dev@localhost,
            test@company.notarealtld,
            bad..dots@example.com.</p>
          <a href="mailto:hello world@example.com">Bad space</a>
          <a href="mailto:bad()chars@example.com">Bad chars</a>
          <p>Real: real.person@example.com: 9am-5pm, person@example.zip, person@example.mov, team@acme.sh, user@163.com</p>
        </body>
      </html>
    "#;
    assert_eq!(
      extract_emails(html, None),
      vec![
        "real.person@example.com",
        "person@example.zip",
        "person@example.mov",
        "team@acme.sh",
        "user@163.com",
      ]
    );
  }

  #[test]
  fn extracts_markdown_emails_and_strips_code() {
    let markdown = [
      r"Email <sales@example.com> or <mailto:info@example.org> or john\_doe@example.com.",
      "Or use [support](mailto:Support%20Team%20%3Csupport@example.io%3E?subject=Help).",
      "Inline code `fake@example.com` should be ignored.",
      "```bash",
      "echo hidden@example.com",
      "git clone git@github.com:org/repo.git",
      "```",
    ]
    .join("\n");
    assert_eq!(
      extract_emails(&markdown, Some("text/markdown; charset=utf-8")),
      vec![
        "support@example.io",
        "info@example.org",
        "sales@example.com",
        "john_doe@example.com",
      ]
    );
  }

  #[test]
  fn extracts_and_normalizes_phones() {
    let html = r#"
      <html><body>
        <a href="tel:+1-415-555-0199">(415) 555-0199</a>
        <a href="tel:+ 44 20 7946 0958;ext=42">UK Office Spaced</a>
        <a href="tel:+44%2020%207946%200958;ext=42">UK Office</a>
        <a href="tel:02079460959;phone-context=+44">UK Context</a>
        <a href="tel:0033142685300">Paris</a>
        <a href="tel:020-7946-0999">Unresolved local</a>
        <p>US Toll Free: 1-800-555-0199 or (800) 555-0199</p>
        <p>Direct: 212.555.0144 and (650)555-0188</p>
        <p>London trunk zero: +44 (0) 20 7946 0958</p>
        <p>Berlin: +49 30 901820, Tokyo: +81 3-1234-5678, Budapest: +36 1 234 5678</p>
        <p>Hours: (+1 310 555 0177) available +1 (415) 555-0199 24/7</p>
        <p>Support line +44 20 7946 0960 24/7 or 09:00</p>
        <p>Call +44 20 7946 0961 (24/7) or +44 20 7946 0962 (12)</p>
        <p>Sentence break: +44 20 7946 0963. 12 hours daily</p>
      </body></html>
    "#;
    assert_eq!(
      extract_phone_numbers(html, None),
      vec![
        "+14155550199",
        "+442079460958",
        "+442079460959",
        "+33142685300",
        "+18005550199",
        "+12125550144",
        "+16505550188",
        "+4930901820",
        "+81312345678",
        "+3612345678",
        "+13105550177",
        "+442079460960",
        "+442079460961",
        "+442079460962",
        "+442079460963",
      ]
    );
  }

  #[test]
  fn rejects_dates_ips_versions_urls_and_invalid_numbers() {
    let html = r#"
      <html><body>
        <script>const phone = "+1 415 555 0199";</script>
        <p>Date: 2026-12-15 10:30:00 and 12/15/2026</p>
        <p>IP: 192.168.1.1, version v1.415.555.0199</p>
        <p>Bare timestamp: 1700000000 and bare digits: 4155550199</p>
        <p>ISBN: 978-3-16-148410-0</p>
        <p>Invalid NANP: 123-456-7890, 415-123-4567, +1 123 456 7890</p>
        <p>Invalid intl: +0 123 456 789, +44 0000 000000, +999 123 4567</p>
        <p>Rejected intl must not leak NANP tail: +999 415-555-0198 and +0 415-555-0197</p>
        <p>URL digits: https://example.com/item/415-555-0199</p>
        <table><tr><td>+1 415 555 0199</td><td>2026</td></tr></table>
        <p>Intl with US-shaped subscriber: +44 415-555-0199</p>
      </body></html>
    "#;
    assert_eq!(
      extract_phone_numbers(html, None),
      vec!["+14155550199", "+444155550199"]
    );
  }

  #[test]
  fn extracts_markdown_phones_and_strips_code() {
    let markdown = [
      "Call [UK](tel:+44%2020%207946%200958) or <tel:+442079460959>.",
      "US desk: (415) 555-0199.",
      "Inline code `+1 212 555 0100` should be ignored.",
      "```",
      "+49 30 901820",
      "```",
    ]
    .join("\n");
    assert_eq!(
      extract_phone_numbers(&markdown, Some("text/markdown")),
      vec!["+442079460958", "+442079460959", "+14155550199"]
    );
  }

  #[test]
  fn handles_pathological_repeated_punctuation_without_backtracking() {
    let evil = format!("<p>+1{}x +44{}y</p>", "(".repeat(5000), " ".repeat(5000));
    assert!(extract_phone_numbers(&evil, None).is_empty());
  }

  #[test]
  fn handles_pathological_at_runs_linearly() {
    // Runs of `@` without a local-part predecessor used to rescan the whole
    // preceding local run for every `@` (quadratic). Both email and phone
    // extraction strip/scan `@` linearly now.
    let run = format!("<p>{}{}</p>", "a".repeat(20_000), "@".repeat(20_000));
    assert!(extract_emails(&run, None).is_empty());
    assert!(extract_phone_numbers(&run, None).is_empty());
    let alternating = "a@".repeat(10_000);
    assert!(extract_emails(&alternating, None).is_empty());
  }
}
