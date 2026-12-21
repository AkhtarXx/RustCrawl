# RustCrawl

**A self-hosted Rust port of Firecrawl for web scraping, crawling, and document extraction.** RustCrawl uses a v2 HTTP API, Redis-backed jobs, and Chromium rendering. [Upstream Firecrawl](https://github.com/firecrawl/firecrawl)

[Quickstart](#quickstart) · [Review guide](docs/REVIEW.md) · [Benchmarks](docs/BENCHMARKS.md) · [Port coverage](docs/PORTING.md) · [Configuration](docs/CONFIGURATION.md) · [License](LICENSE)

## Performance

**[21 December release comparison](docs/RELEASE-2026-12-21.md)** · [Rust runtime `0ff6a89`](https://github.com/AkhtarXx/RustCrawl/commit/0ff6a89b80bb93589c5c73daffe6db088fc16b63) · [Firecrawl image pins and trial results](docs/benchmarks/cloudflare-2026-12-21-release.json)

| Controlled workload | RustCrawl | Pinned Firecrawl | RustCrawl result |
| --- | ---: | ---: | ---: |
| 48 clients, four alternating trials | 576/576 in 13.99 s | 576/576 in 29.10 s | **2.08×** throughput |
| 64 clients per stack, 30 minutes | 1,347,528 valid | 414,770 valid | **3.25×** throughput |
| p99 across all mixed attempts | 403 ms | 624 ms | **35% lower** |

The mixed test ran separate API and load-generator containers for each stack on Cloudflare. It included rendered pages, a controlled search backend, tables, delayed responses and large HTML. Both stacks validated every response in this run. [Workload and limitations](docs/RELEASE-2026-12-21.md#sustained-mixed-traffic)

| Quality measure | RustCrawl | Pinned Firecrawl |
| --- | ---: | ---: |
| WCXB macro F1 on 511 archived pages | 0.8533 | 0.8533 |
| Nonempty text | 506/511 | 506/511 |
| Strict scrape cases | 28/29 | 28/29 |
| Browser checks | 24/24 | 24/24 |

**60/74 normalized API cases matched**, up from 47/74. Eleven gains were validation responses. The other two were metadata and combined raw file output. [All 14 remaining differences](docs/RELEASE-2026-12-21.md#api-compatibility) · [Live search caveats](docs/RELEASE-2026-12-21.md#live-search)

Both stacks failed on empty responses. Earlier overload tests had substantial failures near 100,000 simultaneous requests. The release measurements above cover 48 and 64 clients per stack. [Historical volume and overload tests](docs/LOAD-TEST.md#independent-cloudflare-generators)

## Quickstart

Run from the repository root with Docker Compose v2 and BuildKit.

```sh
cp .env.example .env
docker compose up -d --build --wait
```

```sh
curl --fail-with-body http://127.0.0.1:13092/v2/scrape \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com","formats":["markdown"]}'
```

This publishes the API on `127.0.0.1:13092` and starts a Redis-backed worker, a Chromium sidecar, and the bundled RustXNG search service. Check `/health/readiness` to verify the API can write to Redis. Set `API_PUBLISH_HOST` to an explicit address for clients on other machines. If you set `TEST_API_KEY` in `.env`, send `Authorization: Bearer <your key>` with each API request. See [configuration and source builds](docs/CONFIGURATION.md) and the [RustXNG integration notes](docs/RUSTXNG.md).

## What runs in Rust

| Capability | Implementation |
| --- | --- |
| Scrape and browser rendering | HTTP fetch, Chromium over CDP, extraction, and Markdown conversion |
| Crawl and map | Discovery, scope, robots rules, sitemaps, batches, and job status |
| Documents | PDF and document parsing, isolated PDF text recovery, OCR for scanned PDFs and opt-in raster image OCR |
| Search and extraction | Built-in RustXNG metasearch service (SearXNG-compatible JSON), SearXNG/DDG fallback, and OpenAI-compatible or Ollama model backends |
| Job processing | Rust workers and BullMQ on Redis |

The audit covers **1,599 tracked upstream entries** at [Firecrawl 9d4422d](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0). Of **226 in-scope files under `apps/api/src`**, 87 have a Rust reimplementation, 54 have a replacement, 64 are partial, and 21 have an identified gap. The port also retains or adapts 15 files from Firecrawl’s existing native Rust crate. [How the files were counted and where each maps](docs/PORTING.md)

### Deployment status

Redis readiness returned HTTP 503 during primary loss and recovered to HTTP 200. Two controlled Sentinel failovers preserved all completed and in-flight test documents with two workers. The shared team limit of five held in a separate two-worker test. Upstream NuQ compatibility, provider extension points, and the isolated PDF.js fallback remain open. [Recovery and replica tests](docs/BENCHMARKS.md#recovery-and-replica-tests)

## Contributing and licensing

Start with the [contribution guide](CONTRIBUTING.md). This project carries over and modifies Firecrawl’s native Rust core and ports its self-hosted orchestration. The workspace uses [AGPL-3.0-only](LICENSE). See [NOTICE](NOTICE.md) for upstream attribution and source provenance.
