//! The search request schema, ported from `searchRequestSchema` and its
//! `transformSearchRequest` transform in `apps/api/src/controllers/v2/types.ts`,
//! with the integration values from `apps/api/src/utils/integration.ts` and
//! the country table from `apps/api/src/lib/validate-country.ts`.
//!
//! Zod semantics the port keeps: `strictObject` rejects unknown fields and
//! JSON `null` fails every field schema (only a missing key is "unset"), so
//! optional fields reject explicit nulls; defaults (`limit: 10`, `lang:
//! "en"`, `origin: "api"`, `timeout: 60000`, `sources: ["web"]`) apply only
//! when the key is absent; include/exclude domains are trimmed and
//! lowercased and validated as bare hostnames; domain filters may be combined
//! when they do not overlap; the geo transform fills in country/location from each
//! other (Georgia the US state never infers the country GE); string sources
//! become per-source objects; and string categories become `{type}` objects.

use std::sync::LazyLock;

use firecrawl_types::ScrapeOptions;
use firecrawl_types::options::Format;
use serde::{Deserialize, Serialize};

/// The wire name of every scrape format the search schema accepts, from the
/// formats union on `searchRequestSchemaBase` (notably no `rawBase64`, no
/// `attributes`).
const SEARCH_SCRAPE_FORMATS: &[&str] = &[
  "markdown",
  "html",
  "rawHtml",
  "links",
  "emails",
  "phoneNumbers",
  "parse",
  "images",
  "summary",
  "json",
  "question",
  "query",
  "screenshot",
];

/// `integrationSchema` values, from `IntegrationEnum`.
const INTEGRATIONS: &[&str] = &[
  "dify",
  "zapier",
  "pipedream",
  "raycast",
  "langchain",
  "crewai",
  "llamaindex",
  "n8n",
  "camelai",
  "make",
  "flowise",
  "metagpt",
  "relevanceai",
  "viasocket",
  "cli",
  "hermes",
  "gstack",
  "prometheus",
  "lovable",
];

/// ISO-3166 alpha-2 code → English name, from `countries` in
/// `lib/validate-country.ts`. Only the `name` field is read by the geo
/// transform. Insertion order matches the original object.
const COUNTRIES: &[(&str, &str)] = &[
  ("AD", "Andorra"),
  ("AE", "United Arab Emirates"),
  ("AF", "Afghanistan"),
  ("AG", "Antigua and Barbuda"),
  ("AI", "Anguilla"),
  ("AL", "Albania"),
  ("AM", "Armenia"),
  ("AO", "Angola"),
  ("AQ", "Antarctica"),
  ("AR", "Argentina"),
  ("AS", "American Samoa"),
  ("AT", "Austria"),
  ("AU", "Australia"),
  ("AW", "Aruba"),
  ("AX", "Aland"),
  ("AZ", "Azerbaijan"),
  ("BA", "Bosnia and Herzegovina"),
  ("BB", "Barbados"),
  ("BD", "Bangladesh"),
  ("BE", "Belgium"),
  ("BF", "Burkina Faso"),
  ("BG", "Bulgaria"),
  ("BH", "Bahrain"),
  ("BI", "Burundi"),
  ("BJ", "Benin"),
  ("BL", "Saint Barthelemy"),
  ("BM", "Bermuda"),
  ("BN", "Brunei"),
  ("BO", "Bolivia"),
  ("BQ", "Bonaire"),
  ("BR", "Brazil"),
  ("BS", "Bahamas"),
  ("BT", "Bhutan"),
  ("BV", "Bouvet Island"),
  ("BW", "Botswana"),
  ("BY", "Belarus"),
  ("BZ", "Belize"),
  ("CA", "Canada"),
  ("CC", "Cocos (Keeling) Islands"),
  ("CD", "Democratic Republic of the Congo"),
  ("CF", "Central African Republic"),
  ("CG", "Republic of the Congo"),
  ("CH", "Switzerland"),
  ("CI", "Ivory Coast"),
  ("CK", "Cook Islands"),
  ("CL", "Chile"),
  ("CM", "Cameroon"),
  ("CN", "China"),
  ("CO", "Colombia"),
  ("CR", "Costa Rica"),
  ("CU", "Cuba"),
  ("CV", "Cape Verde"),
  ("CW", "Curacao"),
  ("CX", "Christmas Island"),
  ("CY", "Cyprus"),
  ("CZ", "Czech Republic"),
  ("DE", "Germany"),
  ("DJ", "Djibouti"),
  ("DK", "Denmark"),
  ("DM", "Dominica"),
  ("DO", "Dominican Republic"),
  ("DZ", "Algeria"),
  ("EC", "Ecuador"),
  ("EE", "Estonia"),
  ("EG", "Egypt"),
  ("EH", "Western Sahara"),
  ("ER", "Eritrea"),
  ("ES", "Spain"),
  ("ET", "Ethiopia"),
  ("FI", "Finland"),
  ("FJ", "Fiji"),
  ("FK", "Falkland Islands"),
  ("FM", "Micronesia"),
  ("FO", "Faroe Islands"),
  ("FR", "France"),
  ("GA", "Gabon"),
  ("GB", "United Kingdom"),
  ("GD", "Grenada"),
  ("GE", "Georgia"),
  ("GF", "French Guiana"),
  ("GG", "Guernsey"),
  ("GH", "Ghana"),
  ("GI", "Gibraltar"),
  ("GL", "Greenland"),
  ("GM", "Gambia"),
  ("GN", "Guinea"),
  ("GP", "Guadeloupe"),
  ("GQ", "Equatorial Guinea"),
  ("GR", "Greece"),
  ("GS", "South Georgia and the South Sandwich Islands"),
  ("GT", "Guatemala"),
  ("GU", "Guam"),
  ("GW", "Guinea-Bissau"),
  ("GY", "Guyana"),
  ("HK", "Hong Kong"),
  ("HM", "Heard Island and McDonald Islands"),
  ("HN", "Honduras"),
  ("HR", "Croatia"),
  ("HT", "Haiti"),
  ("HU", "Hungary"),
  ("ID", "Indonesia"),
  ("IE", "Ireland"),
  ("IL", "Israel"),
  ("IM", "Isle of Man"),
  ("IN", "India"),
  ("IO", "British Indian Ocean Territory"),
  ("IQ", "Iraq"),
  ("IR", "Iran"),
  ("IS", "Iceland"),
  ("IT", "Italy"),
  ("JE", "Jersey"),
  ("JM", "Jamaica"),
  ("JO", "Jordan"),
  ("JP", "Japan"),
  ("KE", "Kenya"),
  ("KG", "Kyrgyzstan"),
  ("KH", "Cambodia"),
  ("KI", "Kiribati"),
  ("KM", "Comoros"),
  ("KN", "Saint Kitts and Nevis"),
  ("KP", "North Korea"),
  ("KR", "South Korea"),
  ("KW", "Kuwait"),
  ("KY", "Cayman Islands"),
  ("KZ", "Kazakhstan"),
  ("LA", "Laos"),
  ("LB", "Lebanon"),
  ("LC", "Saint Lucia"),
  ("LI", "Liechtenstein"),
  ("LK", "Sri Lanka"),
  ("LR", "Liberia"),
  ("LS", "Lesotho"),
  ("LT", "Lithuania"),
  ("LU", "Luxembourg"),
  ("LV", "Latvia"),
  ("LY", "Libya"),
  ("MA", "Morocco"),
  ("MC", "Monaco"),
  ("MD", "Moldova"),
  ("ME", "Montenegro"),
  ("MF", "Saint Martin"),
  ("MG", "Madagascar"),
  ("MH", "Marshall Islands"),
  ("MK", "North Macedonia"),
  ("ML", "Mali"),
  ("MM", "Myanmar (Burma)"),
  ("MN", "Mongolia"),
  ("MO", "Macao"),
  ("MP", "Northern Mariana Islands"),
  ("MQ", "Martinique"),
  ("MR", "Mauritania"),
  ("MS", "Montserrat"),
  ("MT", "Malta"),
  ("MU", "Mauritius"),
  ("MV", "Maldives"),
  ("MW", "Malawi"),
  ("MX", "Mexico"),
  ("MY", "Malaysia"),
  ("MZ", "Mozambique"),
  ("NA", "Namibia"),
  ("NC", "New Caledonia"),
  ("NE", "Niger"),
  ("NF", "Norfolk Island"),
  ("NG", "Nigeria"),
  ("NI", "Nicaragua"),
  ("NL", "Netherlands"),
  ("NO", "Norway"),
  ("NP", "Nepal"),
  ("NR", "Nauru"),
  ("NU", "Niue"),
  ("NZ", "New Zealand"),
  ("OM", "Oman"),
  ("PA", "Panama"),
  ("PE", "Peru"),
  ("PF", "French Polynesia"),
  ("PG", "Papua New Guinea"),
  ("PH", "Philippines"),
  ("PK", "Pakistan"),
  ("PL", "Poland"),
  ("PM", "Saint Pierre and Miquelon"),
  ("PN", "Pitcairn Islands"),
  ("PR", "Puerto Rico"),
  ("PS", "Palestine"),
  ("PT", "Portugal"),
  ("PW", "Palau"),
  ("PY", "Paraguay"),
  ("QA", "Qatar"),
  ("RE", "Reunion"),
  ("RO", "Romania"),
  ("RS", "Serbia"),
  ("RU", "Russia"),
  ("RW", "Rwanda"),
  ("SA", "Saudi Arabia"),
  ("SB", "Solomon Islands"),
  ("SC", "Seychelles"),
  ("SD", "Sudan"),
  ("SE", "Sweden"),
  ("SG", "Singapore"),
  ("SH", "Saint Helena"),
  ("SI", "Slovenia"),
  ("SJ", "Svalbard and Jan Mayen"),
  ("SK", "Slovakia"),
  ("SL", "Sierra Leone"),
  ("SM", "San Marino"),
  ("SN", "Senegal"),
  ("SO", "Somalia"),
  ("SR", "Suriname"),
  ("SS", "South Sudan"),
  ("ST", "Sao Tome and Principe"),
  ("SV", "El Salvador"),
  ("SX", "Sint Maarten"),
  ("SY", "Syria"),
  ("SZ", "Eswatini"),
  ("TC", "Turks and Caicos Islands"),
  ("TD", "Chad"),
  ("TF", "French Southern Territories"),
  ("TG", "Togo"),
  ("TH", "Thailand"),
  ("TJ", "Tajikistan"),
  ("TK", "Tokelau"),
  ("TL", "East Timor"),
  ("TM", "Turkmenistan"),
  ("TN", "Tunisia"),
  ("TO", "Tonga"),
  ("TR", "Turkey"),
  ("TT", "Trinidad and Tobago"),
  ("TV", "Tuvalu"),
  ("TW", "Taiwan"),
  ("TZ", "Tanzania"),
  ("UA", "Ukraine"),
  ("UG", "Uganda"),
  ("UM", "U.S. Minor Outlying Islands"),
  ("US", "United States"),
  ("UY", "Uruguay"),
  ("UZ", "Uzbekistan"),
  ("VA", "Vatican City"),
  ("VC", "Saint Vincent and the Grenadines"),
  ("VE", "Venezuela"),
  ("VG", "British Virgin Islands"),
  ("VI", "U.S. Virgin Islands"),
  ("VN", "Vietnam"),
  ("VU", "Vanuatu"),
  ("WF", "Wallis and Futuna"),
  ("WS", "Samoa"),
  ("XK", "Kosovo"),
  ("YE", "Yemen"),
  ("YT", "Mayotte"),
  ("ZA", "South Africa"),
  ("ZM", "Zambia"),
  ("ZW", "Zimbabwe"),
];

// The `searchDomainSchema` refine. The original also carries the total-length
// check inside a `(?=.{1,253}$)` lookahead, which the Rust regex crate does
// not support; the equivalent length check runs before the match.
static SEARCH_DOMAIN: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
  regex::Regex::new(r"^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z0-9][a-z0-9-]{0,61}[a-z0-9]$")
    .ok()
});

/// One requested search source after the schema transform: the string forms
/// (`"web"`, `"images"`, `"news"`) become these objects, filled with the
/// request-level `tbs`/`filter`/`lang`/`country`/`location`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SearchSource {
  Web {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tbs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    location: Option<String>,
  },
  Images,
  News {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tbs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    location: Option<String>,
  },
  /// Internal paper search source. Upstream's HTTP schema has no papers
  /// source (the hosted hook populates the group), but a contributed provider
  /// can serve it through the same routing path.
  Papers,
}

/// One requested category after the schema transform. The HTTP schema only
/// accepts the pdf category (`{"type": "pdf"}` or the string `"pdf"`); other
/// category types are used by internal callers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchCategory {
  #[serde(rename = "type")]
  pub kind: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sites: Option<Vec<String>>,
}

/// A parsed search request, the output of `searchRequestSchema` (z.infer).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRequest {
  pub query: String,
  pub limit: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub tbs: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub filter: Option<String>,
  pub sources: Vec<SearchSource>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub categories: Option<Vec<SearchCategory>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub include_domains: Option<Vec<String>>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub exclude_domains: Option<Vec<String>>,
  pub lang: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub safe: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub country: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub location: Option<String>,
  pub origin: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub integration: Option<String>,
  pub timeout: u64,
  #[serde(rename = "ignoreInvalidURLs")]
  pub ignore_invalid_urls: bool,
  pub async_scraping: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub scrape_options: Option<ScrapeOptions>,
}

impl Default for SearchRequest {
  /// The state a `{query}` body parses to, apart from the query text and the
  /// geo defaults.
  fn default() -> Self {
    Self {
      query: String::new(),
      limit: 10,
      tbs: None,
      filter: None,
      sources: vec![SearchSource::Web {
        tbs: None,
        filter: None,
        lang: None,
        country: None,
        location: None,
      }],
      categories: None,
      include_domains: None,
      exclude_domains: None,
      lang: "en".to_string(),
      safe: None,
      country: None,
      location: None,
      origin: "api".to_string(),
      integration: None,
      timeout: 60_000,
      ignore_invalid_urls: false,
      async_scraping: false,
      scrape_options: None,
    }
  }
}

/// A field that must be present-and-valid when the key exists. Distinguishes
/// JSON `null` (rejected, like every zod field schema here) from a missing
/// key, which `serde(default)` fills with `StrictOption(None)`. The field
/// type must be `StrictOption<T>` itself: as `Option<StrictOption<T>>`,
/// serde's own `Option` impl would accept `null` as `None` before the
/// strict wrapper could reject it.
#[derive(Debug, Clone, PartialEq)]
struct StrictOption<T>(Option<T>);

impl<T> StrictOption<T> {
  fn into_inner(self) -> Option<T> {
    self.0
  }
}

impl<T> Default for StrictOption<T> {
  fn default() -> Self {
    StrictOption(None)
  }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for StrictOption<T> {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    match Option::<T>::deserialize(deserializer)? {
      Some(value) => Ok(StrictOption(Some(value))),
      None => Err(serde::de::Error::custom(
        "null is not a valid value for this field",
      )),
    }
  }
}

/// Unwraps a `Some(field)` that carries a schema default.
fn required_or_default<T>(field: StrictOption<T>, default: T) -> T {
  field.into_inner().unwrap_or(default)
}

/// Unwraps a plain optional field.
fn optional_field<T>(field: StrictOption<T>) -> Option<T> {
  field.into_inner()
}

// Raw (pre-transform) wire forms ------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum SourceKind {
  Web,
  Images,
  News,
  Papers,
}

#[derive(Deserialize)]
enum WebTag {
  #[serde(rename = "web")]
  Web,
}

#[derive(Deserialize)]
enum ImagesTag {
  #[serde(rename = "images")]
  Images,
}

#[derive(Deserialize)]
enum NewsTag {
  #[serde(rename = "news")]
  News,
}

#[derive(Deserialize)]
enum PapersTag {
  #[serde(rename = "papers")]
  Papers,
}

/// `webSearchSourceOptions` (strictObject).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebSourceRaw {
  #[serde(rename = "type")]
  _kind: WebTag,
  #[serde(default)]
  tbs: StrictOption<String>,
  #[serde(default)]
  filter: StrictOption<String>,
  #[serde(default)]
  lang: StrictOption<String>,
  #[serde(default)]
  country: StrictOption<String>,
  #[serde(default)]
  location: StrictOption<String>,
}

/// `imagesSearchSourceOptions` (strictObject).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImagesSourceRaw {
  #[serde(rename = "type")]
  _kind: ImagesTag,
}

/// `newsSearchSourceOptions` (strictObject).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewsSourceRaw {
  #[serde(rename = "type")]
  _kind: NewsTag,
}

/// The paper source object. Upstream's hosted hook supplies papers without a
/// request source; this strict object lets a contributed provider be routed
/// for the same group.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PapersSourceRaw {
  #[serde(rename = "type")]
  _kind: PapersTag,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawSourceObject {
  Web(WebSourceRaw),
  Images(ImagesSourceRaw),
  News(NewsSourceRaw),
  Papers(PapersSourceRaw),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawSource {
  Text(SourceKind),
  Object(RawSourceObject),
}

#[derive(Deserialize)]
enum PdfTag {
  #[serde(rename = "pdf")]
  Pdf,
}

/// `pdfCategoryOptions` (strictObject).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PdfCategoryRaw {
  #[serde(rename = "type")]
  _kind: PdfTag,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawCategory {
  Text(PdfTag),
  Object(PdfCategoryRaw),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DateRange {
  #[serde(default)]
  from: StrictOption<String>,
  #[serde(default)]
  to: StrictOption<String>,
}

impl DateRange {
  fn tbs(self) -> Result<String, String> {
    let parse = |iso: String| {
      chrono::NaiveDate::parse_from_str(&iso, "%Y-%m-%d")
        .ok()
        .filter(|d| iso.len() == 10 && iso.as_str() >= "1000-01-01" && d.to_string() == iso)
        .ok_or_else(|| "Date must be a valid calendar date in YYYY-MM-DD format".to_string())
    };
    let from = optional_field(self.from).map(parse).transpose()?;
    let to = optional_field(self.to).map(parse).transpose()?;
    if from.is_none() && to.is_none() {
      return Err("date must specify at least one of from or to".into());
    }
    if from.zip(to).is_some_and(|(start, end)| start > end) {
      return Err("date.from must be on or before date.to".into());
    }
    let mut parts = vec!["cdr:1".to_string()];
    for (key, date) in [("cd_min", from), ("cd_max", to)] {
      if let Some(date) = date {
        parts.push(format!("{key}:{}", date.format("%m/%d/%Y")));
      }
    }
    Ok(parts.join(","))
  }
}

/// The raw strict body, `searchRequestSchemaBase`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Raw {
  query: String,
  #[serde(default)]
  date: StrictOption<DateRange>,
  #[serde(default)]
  limit: StrictOption<u32>,
  #[serde(default)]
  tbs: StrictOption<String>,
  #[serde(default)]
  filter: StrictOption<String>,
  #[serde(default)]
  sources: StrictOption<Vec<RawSource>>,
  #[serde(default)]
  categories: StrictOption<Vec<RawCategory>>,
  #[serde(default)]
  include_domains: StrictOption<Vec<String>>,
  #[serde(default)]
  exclude_domains: StrictOption<Vec<String>>,
  #[serde(default)]
  lang: StrictOption<String>,
  #[serde(default)]
  safe: StrictOption<bool>,
  #[serde(default)]
  country: StrictOption<String>,
  #[serde(default)]
  location: StrictOption<String>,
  #[serde(default)]
  origin: StrictOption<String>,
  #[serde(default)]
  integration: StrictOption<String>,
  #[serde(default)]
  timeout: StrictOption<u64>,
  #[serde(rename = "ignoreInvalidURLs", default)]
  ignore_invalid_urls: StrictOption<bool>,
  #[serde(default)]
  async_scraping: StrictOption<bool>,
  #[serde(default)]
  scrape_options: StrictOption<serde_json::Value>,
}

/// Ports the country/location resolution in `transformSearchRequest`:
/// providers read the country (gl) and the location separately and default
/// each to the US, so whichever one the caller left out is filled in. Georgia
/// is never inferred because it is also a US state.
fn resolve_geo(
  country: Option<String>,
  location: Option<String>,
) -> (Option<String>, Option<String>) {
  let location_country = location.as_ref().map(|l| {
    l.rsplit(',')
      .next()
      .unwrap_or_default()
      .trim()
      .to_lowercase()
  });
  let resolved_country = match country.as_deref() {
    Some(given) => Some(given.to_string()),
    None => match location_country.as_deref().and_then(|needle| {
      COUNTRIES
        .iter()
        .find(|(code, name)| *code != "GE" && name.to_lowercase() == needle)
        .map(|(code, _)| code.to_lowercase())
    }) {
      Some(code) => Some(code),
      None => {
        if location.as_ref().is_some_and(|l| !l.is_empty()) {
          None
        } else {
          Some("us".to_string())
        }
      }
    },
  };
  let resolved_location = match location {
    Some(given) => Some(given),
    None => country.as_deref().and_then(|given| {
      COUNTRIES
        .iter()
        .find(|(code, _)| code.eq_ignore_ascii_case(given))
        .map(|(_, name)| name.to_string())
    }),
  };
  (resolved_country, resolved_location)
}

/// Ports `searchDomainSchema`: trim, lowercase, and validate as a bare
/// hostname.
fn normalize_domains(raw: Option<Vec<String>>) -> Result<Option<Vec<String>>, String> {
  let Some(domains) = raw else {
    return Ok(None);
  };
  let Some(re) = SEARCH_DOMAIN.as_ref() else {
    return Ok(Some(domains));
  };
  let mut normalized = Vec::with_capacity(domains.len());
  for domain in domains {
    let value = domain.trim().to_lowercase();
    if value.chars().count() > 253 || !re.is_match(&value) {
      return Err("Domain must be a valid hostname without protocol or path".to_string());
    }
    normalized.push(value);
  }
  Ok(Some(normalized))
}

/// Ports `integrationSchema`: a known value or anything starting with `_`.
fn validate_integration(value: &str) -> Result<(), String> {
  if value.starts_with('_') || INTEGRATIONS.contains(&value) {
    return Ok(());
  }
  let expected = INTEGRATIONS
    .iter()
    .map(|v| format!("'{v}'"))
    .collect::<Vec<_>>()
    .join(" | ");
  Err(format!("Invalid enum value. Expected {expected}"))
}

/// Ports the `scrapeOptions` extension on `searchRequestSchemaBase`: formats
/// prefault to an empty list (not the `baseScrapeOptions` default), both
/// format spellings are accepted, only the search-format subset is allowed,
/// at most one screenshot format is allowed, and `waitForRefine` applies.
fn parse_scrape_options(raw: Option<serde_json::Value>) -> Result<Option<ScrapeOptions>, String> {
  let Some(mut value) = raw else {
    return Ok(None);
  };
  if value.is_null() {
    return Err("scrapeOptions must not be null".to_string());
  }
  if let Some(object) = value.as_object_mut() {
    object
      .entry("formats")
      .or_insert_with(|| serde_json::Value::Array(Vec::new()));
  }
  let options: ScrapeOptions = serde_json::from_value(value).map_err(|error| error.to_string())?;
  for format in &options.formats {
    let kind = format.kind();
    if !SEARCH_SCRAPE_FORMATS.contains(&kind) {
      return Err(format!("Unsupported search scrape format: {kind}"));
    }
  }
  let screenshots = options
    .formats
    .iter()
    .filter(|format| matches!(format, Format::Screenshot { .. }))
    .count();
  if screenshots > 1 {
    return Err("You may only specify one screenshot format".to_string());
  }
  if options.wait_for.millis() > 0
    && let Some(timeout) = options.timeout
    && timeout > 0
    && options.wait_for.millis().saturating_mul(2) > timeout
  {
    return Err("waitFor must not exceed half of timeout".to_string());
  }
  Ok(Some(options))
}

/// Ports the sources part of `transformSearchRequest` from the pinned
/// `controllers/v2/types.ts`: the array is `z.array(z.union([...]))`, so
/// string and object entries may be mixed. String entries receive the
/// request-level options; object entries pass through, except that the
/// effective `tbs` (request `tbs` or translated `date`) fills a missing `tbs`
/// on web and news objects.
fn normalize_sources(
  raw: Option<Vec<RawSource>>,
  effective_tbs: Option<String>,
  filter: Option<String>,
  lang: String,
  country: Option<String>,
  location: Option<String>,
) -> Result<Vec<SearchSource>, String> {
  let Some(entries) = raw else {
    return Ok(vec![SearchSource::Web {
      tbs: effective_tbs,
      filter,
      lang: Some(lang),
      country,
      location,
    }]);
  };
  if entries.is_empty() {
    return Ok(Vec::new());
  }
  let mut sources = Vec::with_capacity(entries.len());
  for entry in entries {
    match entry {
      RawSource::Text(kind) => sources.push(match kind {
        SourceKind::Web => SearchSource::Web {
          tbs: effective_tbs.clone(),
          filter: filter.clone(),
          lang: Some(lang.clone()),
          country: country.clone(),
          location: location.clone(),
        },
        SourceKind::Images => SearchSource::Images,
        SourceKind::News => SearchSource::News {
          tbs: effective_tbs.clone(),
          lang: Some(lang.clone()),
          country: country.clone(),
          location: location.clone(),
        },
        SourceKind::Papers => SearchSource::Papers,
      }),
      RawSource::Object(object) => sources.push(match object {
        RawSourceObject::Web(web) => SearchSource::Web {
          tbs: optional_field(web.tbs).or_else(|| effective_tbs.clone()),
          filter: optional_field(web.filter),
          lang: optional_field(web.lang),
          country: optional_field(web.country),
          location: optional_field(web.location),
        },
        RawSourceObject::Images(_) => SearchSource::Images,
        // A schema-valid news object is strictly `{type: "news"}`: the
        // original's strictObject admits no geo fields on it. The transform
        // still fills the effective `tbs` when one is present.
        RawSourceObject::News(_) => SearchSource::News {
          tbs: effective_tbs.clone(),
          lang: None,
          country: None,
          location: None,
        },
        RawSourceObject::Papers(_) => SearchSource::Papers,
      }),
    }
  }
  Ok(sources)
}

/// Ports the categories part of `transformSearchRequest`: strings become
/// `{type}` objects, objects pass through; the array must be all one form.
fn normalize_categories(
  raw: Option<Vec<RawCategory>>,
) -> Result<Option<Vec<SearchCategory>>, String> {
  let Some(entries) = raw else {
    return Ok(None);
  };
  if entries.is_empty() {
    return Ok(Some(Vec::new()));
  }
  let first_is_text = matches!(entries.first(), Some(RawCategory::Text(_)));
  let mut categories = Vec::with_capacity(entries.len());
  for entry in entries {
    match entry {
      RawCategory::Text(_) if !first_is_text => {
        return Err("categories must be all strings or all objects".to_string());
      }
      RawCategory::Text(_) => categories.push(SearchCategory {
        kind: "pdf".to_string(),
        sites: None,
      }),
      RawCategory::Object(_) if first_is_text => {
        return Err("categories must be all strings or all objects".to_string());
      }
      RawCategory::Object(_) => categories.push(SearchCategory {
        kind: "pdf".to_string(),
        sites: None,
      }),
    }
  }
  Ok(Some(categories))
}

/// The parse + refinements + transform of `searchRequestSchema`.
fn build_request(raw: Raw) -> Result<SearchRequest, String> {
  let limit = required_or_default(raw.limit, 10);
  if limit == 0 || limit > 100 {
    return Err("limit must be a positive integer no greater than 100".to_string());
  }
  let timeout = required_or_default(raw.timeout, 60_000);
  if timeout == 0 {
    return Err("timeout must be a positive integer".to_string());
  }
  let lang = required_or_default(raw.lang, "en".to_string());
  let origin = required_or_default(raw.origin, "api".to_string());
  let integration = match optional_field(raw.integration) {
    Some(value) => {
      validate_integration(&value)?;
      Some(value)
    }
    None => None,
  };
  let include_domains = normalize_domains(optional_field(raw.include_domains))?;
  let exclude_domains = normalize_domains(optional_field(raw.exclude_domains))?;
  if let (Some(inc), Some(exc)) = (&include_domains, &exclude_domains)
    && inc.iter().any(|d| exc.contains(d))
  {
    return Err("includeDomains and excludeDomains cannot contain the same domain".into());
  }
  let scrape_options = parse_scrape_options(optional_field(raw.scrape_options))?;
  let mut tbs = optional_field(raw.tbs);
  let date = optional_field(raw.date);
  if let Some(range) = date {
    if tbs.is_some()
      || raw.sources.0.as_ref().is_some_and(|sources| {
        sources
          .iter()
          .any(|s| matches!(s, RawSource::Object(RawSourceObject::Web(w)) if w.tbs.0.is_some()))
      })
    {
      return Err("Cannot specify both date and tbs".into());
    }
    tbs = Some(range.tbs()?);
  }
  let filter = optional_field(raw.filter);
  let (country, location) = resolve_geo(optional_field(raw.country), optional_field(raw.location));
  let sources = normalize_sources(
    optional_field(raw.sources),
    tbs.clone(),
    filter.clone(),
    lang.clone(),
    country.clone(),
    location.clone(),
  )?;
  let categories = normalize_categories(optional_field(raw.categories))?;
  Ok(SearchRequest {
    query: raw.query,
    limit,
    tbs,
    filter,
    sources,
    categories,
    include_domains,
    exclude_domains,
    lang,
    safe: optional_field(raw.safe),
    country,
    location,
    origin,
    integration,
    timeout,
    ignore_invalid_urls: required_or_default(raw.ignore_invalid_urls, false),
    async_scraping: required_or_default(raw.async_scraping, false),
    scrape_options,
  })
}

impl<'de> Deserialize<'de> for SearchRequest {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    let raw = Raw::deserialize(deserializer)?;
    build_request(raw).map_err(serde::de::Error::custom)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn parse(json: &str) -> Result<SearchRequest, serde_json::Error> {
    serde_json::from_str(json)
  }

  #[test]
  fn search_domain_regex_compiles() {
    assert!(SEARCH_DOMAIN.is_some(), "SEARCH_DOMAIN failed to compile");
  }

  // Ported from controllers/v2/search-schema.test.ts ("searchRequestSchema
  // defaults").
  #[test]
  fn keeps_search_defaults_without_task_context_fields() -> Result<(), serde_json::Error> {
    let request = parse(r#"{"query": "React memo docs"}"#)?;
    assert_eq!(request.query, "React memo docs");
    assert_eq!(request.limit, 10);
    assert_eq!(request.lang, "en");
    assert_eq!(request.origin, "api");
    assert_eq!(request.timeout, 60_000);
    assert!(!request.ignore_invalid_urls);
    assert!(!request.async_scraping);
    assert!(request.scrape_options.is_none());
    assert!(request.categories.is_none());
    Ok(())
  }

  #[test]
  fn rejects_unknown_sources() {
    assert!(parse(r#"{"query": "records", "sources": ["not-a-source"]}"#).is_err());
  }

  #[test]
  fn rejects_removed_client_model() {
    assert!(parse(r#"{"query": "React memo docs", "clientModel": "claude-sonnet-4-6"}"#).is_err());
  }

  #[test]
  fn rejects_objective() {
    for objective in ["\"Find official rerender guidance\"", "\" \"", "null"] {
      let body = format!(r#"{{"query": "React memo docs", "objective": {objective}}}"#);
      assert!(parse(&body).is_err(), "objective {objective} was accepted");
    }
  }

  // Ported from the geo-targeting cases of search-schema.test.ts.
  #[test]
  fn resolves_locations_and_countries() -> Result<(), serde_json::Error> {
    let cases = [
      (
        r#"{"query": "gaming blog", "location": "Greece"}"#,
        "gr",
        Some("Greece"),
      ),
      (
        r#"{"query": "gaming blog", "location": "Mexico City, Mexico"}"#,
        "mx",
        Some("Mexico City, Mexico"),
      ),
      (
        r#"{"query": "gaming blog", "location": "San Francisco,California,United States"}"#,
        "us",
        Some("San Francisco,California,United States"),
      ),
      (
        r#"{"query": "gaming blog", "country": "gr"}"#,
        "gr",
        Some("Greece"),
      ),
      (
        r#"{"query": "gaming blog", "country": "MX"}"#,
        "MX",
        Some("Mexico"),
      ),
      (
        r#"{"query": "gaming blog", "country": "gr", "location": "Mexico City, Mexico"}"#,
        "gr",
        Some("Mexico City, Mexico"),
      ),
      (r#"{"query": "gaming blog"}"#, "us", None),
    ];
    for (body, country, location) in cases {
      let request = parse(body)?;
      assert_eq!(
        request.country.as_deref(),
        Some(country),
        "country of {body}"
      );
      assert_eq!(request.location.as_deref(), location, "location of {body}");
      assert!(matches!(
        request.sources.first(),
        Some(SearchSource::Web { country: c, location: l, .. })
          if c.as_deref() == Some(country) && l.as_deref() == location
      ));
    }
    Ok(())
  }

  #[test]
  fn leaves_geo_unresolved_when_it_names_no_known_country() -> Result<(), serde_json::Error> {
    let cases = [
      (
        r#"{"query": "gaming blog", "location": "San Francisco"}"#,
        None,
        Some("San Francisco"),
      ),
      (
        r#"{"query": "gaming blog", "location": "New Mexico"}"#,
        None,
        Some("New Mexico"),
      ),
      (
        r#"{"query": "gaming blog", "location": "Atlanta, Georgia"}"#,
        None,
        Some("Atlanta, Georgia"),
      ),
      (
        r#"{"query": "gaming blog", "country": "Greece"}"#,
        Some("Greece"),
        None,
      ),
    ];
    for (body, country, location) in cases {
      let request = parse(body)?;
      assert_eq!(request.country.as_deref(), country, "country of {body}");
      assert_eq!(request.location.as_deref(), location, "location of {body}");
    }
    Ok(())
  }

  // Ported from __tests__/snips/v2/search.test.ts.
  #[test]
  fn domain_filters_and_calendar_dates() -> Result<(), serde_json::Error> {
    let req = parse(
      r#"{"query":"x","includeDomains":["firecrawl.dev"],"excludeDomains":["example.com"],"date":{"from":"2024-02-29","to":"2024-03-01"}}"#,
    )?;
    assert_eq!(
      req.tbs.as_deref(),
      Some("cdr:1,cd_min:02/29/2024,cd_max:03/01/2024")
    );
    for bad in [
      r#"{"query":"x","includeDomains":["A.com"],"excludeDomains":["a.com"]}"#,
      r#"{"query":"x","date":{"from":"2025-02-29"}}"#,
      r#"{"query":"x","date":{"from":"2025-02-01","to":"2025-01-01"}}"#,
      r#"{"query":"x","date":{"to":"2024-02-29"},"sources":[{"type":"web","tbs":"w"}]}"#,
    ] {
      assert!(parse(bad).is_err());
    }
    Ok(())
  }

  #[test]
  fn rejects_invalid_domains() -> Result<(), serde_json::Error> {
    assert!(
      parse(r#"{"query": "x", "includeDomains": ["https://firecrawl.dev/pricing"]}"#).is_err()
    );
    assert!(parse(r#"{"query": "x", "excludeDomains": ["firecrawl.dev/path"]}"#).is_err());
    let request = parse(r#"{"query": "x", "includeDomains": ["  FIRECRAWL.DEV "]}"#)?;
    assert_eq!(
      request.include_domains,
      Some(vec!["firecrawl.dev".to_string()])
    );
    Ok(())
  }

  #[test]
  fn rejects_limit_out_of_range() {
    assert!(parse(r#"{"query": "x", "limit": 0}"#).is_err());
    assert!(parse(r#"{"query": "x", "limit": 101}"#).is_err());
    assert!(parse(r#"{"query": "x", "limit": 100}"#).is_ok());
    assert!(parse(r#"{"query": "x", "limit": 1.5}"#).is_err());
  }

  #[test]
  fn rejects_null_field_values() {
    assert!(parse(r#"{"query": "x", "tbs": null}"#).is_err());
    assert!(parse(r#"{"query": "x", "scrapeOptions": null}"#).is_err());
    assert!(parse(r#"{"query": null}"#).is_err());
  }

  #[test]
  fn normalizes_string_sources() -> Result<(), serde_json::Error> {
    let request = parse(
      r#"{"query": "x", "tbs": "qdr:w", "filter": "f", "lang": "de", "country": "mx", "sources": ["web", "images", "news"]}"#,
    )?;
    assert_eq!(
      request.sources,
      vec![
        SearchSource::Web {
          tbs: Some("qdr:w".to_string()),
          filter: Some("f".to_string()),
          lang: Some("de".to_string()),
          country: Some("mx".to_string()),
          location: Some("Mexico".to_string()),
        },
        SearchSource::Images,
        SearchSource::News {
          tbs: Some("qdr:w".to_string()),
          lang: Some("de".to_string()),
          country: Some("mx".to_string()),
          location: Some("Mexico".to_string()),
        },
      ]
    );
    Ok(())
  }

  #[test]
  fn passes_object_sources_through() -> Result<(), serde_json::Error> {
    // Object-form sources pass through as-is; the geo transform does not
    // enrich them (only the string forms are filled from request-level fields).
    let request = parse(
      r#"{"query": "x", "sources": [{"type": "web", "tbs": "qdr:m", "country": "gb"}, {"type": "images"}, {"type": "news"}]}"#,
    )?;
    assert_eq!(
      request.sources,
      vec![
        SearchSource::Web {
          tbs: Some("qdr:m".to_string()),
          filter: None,
          lang: None,
          country: Some("gb".to_string()),
          location: None,
        },
        SearchSource::Images,
        SearchSource::News {
          tbs: None,
          lang: None,
          country: None,
          location: None,
        },
      ]
    );
    // The request-level geo still resolves to the US default.
    assert_eq!(request.country.as_deref(), Some("us"));
    assert_eq!(request.location, None);
    Ok(())
  }

  #[test]
  fn accepts_mixed_source_forms_like_the_pinned_schema() -> Result<(), serde_json::Error> {
    let request = parse(
      r#"{"query": "x", "tbs": "qdr:w", "sources": ["web", {"type": "web", "lang": "de"}, {"type": "news"}, "images", "papers", {"type": "papers"}]}"#,
    )?;
    assert_eq!(
      request.sources,
      vec![
        SearchSource::Web {
          tbs: Some("qdr:w".to_string()),
          filter: None,
          lang: Some("en".to_string()),
          country: Some("us".to_string()),
          location: None,
        },
        SearchSource::Web {
          tbs: Some("qdr:w".to_string()),
          filter: None,
          lang: Some("de".to_string()),
          country: None,
          location: None,
        },
        SearchSource::News {
          tbs: Some("qdr:w".to_string()),
          lang: None,
          country: None,
          location: None,
        },
        SearchSource::Images,
        SearchSource::Papers,
        SearchSource::Papers,
      ]
    );
    assert!(parse(r#"{"query": "x", "sources": [{"type": "web"}]}"#).is_ok());
    assert!(parse(r#"{"query": "x", "sources": [{"type": "web", "bogus": 1}]}"#).is_err());
    assert!(parse(r#"{"query": "x", "sources": [{"type": "images", "tbs": "qdr:w"}]}"#).is_err());
    assert!(parse(r#"{"query": "x", "sources": [{"type": "news", "tbs": "qdr:w"}]}"#).is_err());
    assert!(parse(r#"{"query": "x", "sources": ["not-a-source"]}"#).is_err());
    Ok(())
  }

  #[test]
  fn date_translates_to_tbs_and_fills_missing_object_source_tbs() -> Result<(), serde_json::Error> {
    let request = parse(
      r#"{"query": "x", "date": {"from": "2024-02-29", "to": "2024-03-01"}, "sources": [{"type": "web", "lang": "fr"}, {"type": "news"}, "images"]}"#,
    )?;
    assert_eq!(
      request.tbs.as_deref(),
      Some("cdr:1,cd_min:02/29/2024,cd_max:03/01/2024")
    );
    assert!(matches!(
      request.sources.first(),
      Some(SearchSource::Web { tbs: Some(tbs), lang, .. })
        if tbs == "cdr:1,cd_min:02/29/2024,cd_max:03/01/2024" && lang.as_deref() == Some("fr")
    ));
    assert!(matches!(
      request.sources.get(1),
      Some(SearchSource::News { tbs: Some(tbs), .. })
        if tbs == "cdr:1,cd_min:02/29/2024,cd_max:03/01/2024"
    ));
    assert_eq!(request.sources.get(2), Some(&SearchSource::Images));
    assert!(
      parse(r#"{"query": "x", "date": {"from": "2024-02-29"}, "sources": [{"type": "news"}]}"#)
        .is_ok()
    );
    assert!(
      parse(r#"{"query": "x", "date": {"from": "2024-02-29"}, "sources": ["web", {"type": "web", "tbs": "qdr:w"}]}"#)
        .is_err()
    );
    Ok(())
  }

  #[test]
  fn keeps_an_explicitly_empty_sources_array() -> Result<(), serde_json::Error> {
    let request = parse(r#"{"query": "x", "sources": []}"#)?;
    assert!(request.sources.is_empty());
    Ok(())
  }

  #[test]
  fn normalizes_categories() -> Result<(), serde_json::Error> {
    let request = parse(r#"{"query": "x", "categories": ["pdf"]}"#)?;
    assert_eq!(
      request.categories,
      Some(vec![SearchCategory {
        kind: "pdf".to_string(),
        sites: None,
      }])
    );
    let request = parse(r#"{"query": "x", "categories": [{"type": "pdf"}]}"#)?;
    assert_eq!(
      request.categories,
      Some(vec![SearchCategory {
        kind: "pdf".to_string(),
        sites: None,
      }])
    );
    assert!(parse(r#"{"query": "x", "categories": ["research"]}"#).is_err());
    assert!(
      parse(r#"{"query": "x", "categories": [{"type": "pdf", "sites": ["a.com"]}]}"#).is_err()
    );
    Ok(())
  }

  #[test]
  fn validates_scrape_options_formats() -> Result<(), serde_json::Error> {
    let request = parse(r#"{"query": "x", "scrapeOptions": {"formats": ["markdown"]}}"#)?;
    assert!(
      request
        .scrape_options
        .as_ref()
        .is_some_and(|options| options.formats == vec![Format::markdown()])
    );

    let request = parse(
      r#"{"query": "x", "scrapeOptions": {"formats": [{"type": "screenshot", "fullPage": true}]}}"#,
    )?;
    assert!(request.scrape_options.is_some());

    assert!(parse(r#"{"query": "x", "scrapeOptions": {"formats": ["rawBase64"]}}"#).is_err());
    assert!(parse(
      r#"{"query": "x", "scrapeOptions": {"formats": [{"type": "screenshot"}, {"type": "screenshot"}]}}"#
    )
    .is_err());
    assert!(parse(
      r#"{"query": "x", "scrapeOptions": {"formats": ["markdown"], "waitFor": 20000, "timeout": 30000}}"#
    )
    .is_err());
    assert!(
      parse(
        r#"{"query": "x", "scrapeOptions": {"formats": [], "waitFor": 10000, "timeout": 30000}}"#
      )
      .is_ok()
    );
    Ok(())
  }

  #[test]
  fn scrape_options_formats_default_to_empty() -> Result<(), serde_json::Error> {
    let request = parse(r#"{"query": "x", "scrapeOptions": {}}"#)?;
    assert!(
      request
        .scrape_options
        .as_ref()
        .is_some_and(|options| options.formats.is_empty())
    );
    Ok(())
  }

  #[test]
  fn validates_integration_values() -> Result<(), serde_json::Error> {
    let request = parse(r#"{"query": "x", "integration": "langchain"}"#)?;
    assert_eq!(request.integration.as_deref(), Some("langchain"));
    let request = parse(r#"{"query": "x", "integration": "_custom"}"#)?;
    assert_eq!(request.integration.as_deref(), Some("_custom"));
    assert!(parse(r#"{"query": "x", "integration": "unknown-tool"}"#).is_err());
    Ok(())
  }
}
