# RustXNG search integration

RustCrawl uses [RustXNG](https://github.com/sahenjp/RustXNG) as its built-in Rust metasearch backend for `POST /v2/search`. RustXNG is a separate AGPL-3.0-or-later project based on SearXNG's design. It exposes a SearXNG-compatible JSON API, so RustCrawl's existing SearXNG provider talks to it without a second provider path.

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

- Compose starts `rustxng` from `ghcr.io/sahenjp/rustxng:0.41.0` and sets `SEARXNG_ENDPOINT=http://rustxng:29483` for the API.
- `RUSTXNG_PROFILE` selects the RustXNG provider profile (`standard` by default).
- The pinned RustXNG source checkout is available as a git submodule at `vendor/rustxng` for local builds and reference.

## Profiles

| Profile | What it does |
| ------- | ------------ |
| `standard` (default) | 35 keyless providers with documented API, RSS or JSON endpoints: Wikimedia projects, Wikidata, MWMBL, Wiby, GitHub, Stack Overflow, crates.io, npm, arXiv, Crossref, Europe PMC, Semantic Scholar, OpenStreetMap, Openverse and others. No human-facing result HTML is fetched. |
| `clean` | Local crawl and Wikipedia-dump indexes only. No external provider requests. Requires prebuilt local indexes. |
| `full` | Adds HTML providers whose operators restrict automated access, plus key-gated providers such as Exa when configured. Review [RustXNG's provider ledger](https://github.com/sahenjp/RustXNG/blob/main/docs/PROVIDERS.md) before enabling; a private instance does not override provider terms. |

RustXNG does not try to bypass CAPTCHAs or access-denied responses; blocked engines are suspended with exponential backoff and reported in `unresponsive_engines`.

Provider terms and data licenses are separate from RustXNG's code license. RustXNG's [provider ledger](https://github.com/sahenjp/RustXNG/blob/main/docs/PROVIDERS.md) records the reviewed conditions per engine. The `standard` profile includes Mwmbl (its result data is CC BY-NC-SA 4.0) and Semantic Scholar; review those terms if you deploy RustCrawl commercially.

## Query parameters

RustCrawl keeps the upstream Firecrawl/SearXNG parameter order (`q`, `engines`, `categories`, `pageno`, `format`, `language`, `safesearch`) and adds RustXNG's additive parameters when applicable:

| Parameter | RustCrawl behavior |
| --------- | ------------------ |
| `max_results` | Sent as the requested result count clamped to `1..=200`; RustXNG returns up to that many in one page. Stock SearXNG ignores it. |
| `include_domains` / `exclude_domains` | Sent from the v2 request/operator domain filters; SearXNG ignores them and RustCrawl still re-filters results locally. |
| `time_range` | Mapped from `tbs` values `qdr:d`, `qdr:w`, `qdr:m`, `qdr:y` to `day`, `week`, `month`, `year`. |
| `timeout` | The v2 request timeout (default 60 s) is applied to each backend HTTP request. |
| `unresponsive_engines` | Logged (count at warn level, details at debug); not forwarded in the v2 response because the upstream schema has no field for it. |

## Run locally without Compose

Use a RustXNG release binary or build the pinned submodule:

```sh
git submodule update --init vendor/rustxng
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
