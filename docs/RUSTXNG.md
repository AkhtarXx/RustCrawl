# RustXNG search integration

RustCrawl uses RustXNG as its built-in Rust metasearch backend for `POST /v2/search`. RustXNG is a separate AGPL-3.0-or-later project based on SearXNG's design. It exposes a SearXNG-compatible JSON API.

## How the pieces connect

```
POST /v2/search
  -> firecrawl-search provider chain
       1. SearXNG-compatible endpoint (SEARXNG_ENDPOINT)
          - Docker Compose default: http://rustxng:29483
          - external SearXNG or RustXNG also works
       2. DuckDuckGo fallback when the endpoint is unset or returns no results
  -> optional per-result scraping via scrapeOptions (firecrawl-scrape)
```

- Compose builds `rustxng` from the `v0.41.0` snapshot in `vendor/rustxng` and sets `SEARXNG_ENDPOINT=http://rustxng:29483`. Compose reports the backend's `/readyz` health independently of the scrape API.
- `RUSTXNG_PROFILE` selects the RustXNG provider profile (`standard` by default).
- The bundled source matches upstream commit `170d74f7bb07051b403ca5dbc2f61696b2925fbb`. CI verifies tree `fd7a2b2d199e5fa71ac2179535954825948fee75`. Fresh checkouts can build it from the bundled source, with its license and notices included.

## Profiles

| Profile | What it does |
| ------- | ------------ |
| `standard` (default) | 35 keyless providers with documented API, RSS or JSON endpoints: Wikimedia projects, Wikidata, MWMBL, Wiby, GitHub, Stack Overflow, crates.io, npm, arXiv, Crossref, Europe PMC, Semantic Scholar, OpenStreetMap, Openverse and others. No human-facing result HTML is fetched. |
| `clean` | Local crawl and Wikipedia-dump indexes only. No external provider requests. Requires prebuilt local indexes. |
| `full` | Adds HTML providers whose operators restrict automated access, plus key-gated providers such as Exa when configured. See [RustXNG's provider ledger](../vendor/rustxng/docs/PROVIDERS.md) for provider terms. |

RustXNG does not try to bypass CAPTCHAs or access-denied responses; blocked engines are suspended with exponential backoff and reported in `unresponsive_engines`.

Provider terms and data licenses vary by engine. The [provider ledger](../vendor/rustxng/docs/PROVIDERS.md) documents conditions for the sources included in each profile.

## Diagnosing intermittent empty results

Compare the same query directly against the RustXNG JSON endpoint and inspect `unresponsive_engines` alongside `results`. A healthy `/readyz` or HTTP 200 can coexist with an empty result set. The standard profile has a shared three-second search deadline. The [21 December live checks](RELEASE-2026-12-21.md#live-search) encountered this condition with image and news providers. The controlled throughput benchmark uses a local search fixture.

For a diagnostic run, mount a TOML override at `/app/settings.toml` in the RustXNG container. This increases the time available to slow providers and can increase latency. The standard defaults remain unchanged.

```toml
[search]
timeout_limit = 10.0

[outgoing]
request_timeout = 8.0
```

## Query parameters

RustCrawl keeps the upstream Firecrawl/SearXNG parameter order (`q`, `engines`, `categories`, `pageno`, `format`, `language`, `safesearch`) and adds RustXNG's additive parameters when applicable:

| Parameter | RustCrawl behavior |
| --------- | ------------------ |
| `max_results` | Sent as the requested result count clamped to `1..=200`; RustXNG returns up to that many in one page. Stock SearXNG ignores it. |
| `include_domains` / `exclude_domains` | Sent from the v2 request/operator domain filters; SearXNG ignores them and RustCrawl still re-filters results locally. |
| `time_range` | Mapped from `tbs` values `qdr:d`, `qdr:w`, `qdr:m`, `qdr:y` to `day`, `week`, `month`, `year`. |
| `timeout` | The v2 request timeout (default 60 s) is a shared budget across pagination, provider fallback and optional result scraping. Completed results are preserved when a later page or scrape fails. |
| `unresponsive_engines` | Logged (count at warn level, details at debug); not forwarded in the v2 response because the upstream schema has no field for it. |

Web, image and news searches use their own result groups. HTTP URLs and titles are validated, duplicate URLs are removed across pages, and each group is limited independently. Available image and news coverage depends on the configured provider profile. DuckDuckGo supplies web results only.

## Run locally without Compose

Build the bundled RustXNG source:

```sh
cargo build --release --locked --manifest-path vendor/rustxng/Cargo.toml
./vendor/rustxng/target/release/rustxng --profile standard --bind 127.0.0.1 --port 29483
```

Then point RustCrawl at it:

```sh
export SEARXNG_ENDPOINT=http://127.0.0.1:29483
cargo run --release --locked --bin firecrawl-api
```

Verify RustXNG directly:

```sh
curl --fail http://127.0.0.1:29483/healthz
curl --fail http://127.0.0.1:29483/readyz
curl --fail --get http://127.0.0.1:29483/search \
  --data-urlencode 'q=Attention Is All You Need' \
  --data 'format=json' --data 'max_results=5'
```

Run the integration checks (RustXNG API, optional RustCrawl `/v2/search`):

```sh
python scripts/parity/rustxng_check.py --rustxng http://127.0.0.1:29483
python scripts/parity/rustxng_check.py --rustxng http://127.0.0.1:29483 --api http://127.0.0.1:3002 --scrape
```

Run the ignored Rust integration test against a live RustXNG:

```sh
RUSTXNG_ENDPOINT=http://127.0.0.1:29483 cargo test -p firecrawl-search --locked rustxng_live -- --ignored
```
