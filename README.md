# RustCrawl

**A self-hosted Rust port of Firecrawl for web scraping, crawling, and document extraction.** RustCrawl uses a v2 HTTP API, Redis-backed jobs, and Chromium rendering. [Upstream Firecrawl](https://github.com/firecrawl/firecrawl)

[Quickstart](#quickstart) · [Review guide](docs/REVIEW.md) · [Benchmarks](docs/BENCHMARKS.md) · [Port coverage](docs/PORTING.md) · [Configuration](docs/CONFIGURATION.md) · [License](LICENSE)

## Performance

**[21 December 2026 measurements](docs/VERIFICATION-0121149.md)** · [Rust runtime `0121149`](https://github.com/AkhtarXx/RustCrawl/commit/01211491340bf895c6159b5f9e2117103f58777a) · [Firecrawl `9d4422d`](https://github.com/firecrawl/firecrawl/commit/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0)

On four alternating 48-client trials, RustCrawl delivered **2.04× the valid throughput** of the Firecrawl image tagged for the audited source. Both returned all 576 expected responses. The workloads used a controlled origin on one four-vCPU Cloudflare container.

| Measured workload | RustCrawl | Firecrawl 9d4422d |
| --- | ---: | ---: |
| Valid responses per second | **33.54** | 16.45 |
| Total time for 576 requests | **17.17 s** | 35.01 s |
| Median trial p95 | **2.02 s** | 5.79 s |
| WCXB macro F1 on 511 archived pages | 0.8533 | 0.8533 |
| Nonempty text | 506/511 | 506/511 |
| Strict scrape cases | 28/29 | 28/29 |
| Browser assertions | 24/24 | 24/24 |

**63/74 normalized API cases matched.** Eleven differences remain across error handling, browser behavior, document formatting and a queue timestamp. Both services returned HTTP 500 for an empty page. [Case breakdown](docs/VERIFICATION-0121149.md#compatibility)

A separate 30-minute run against the [earlier pinned Firecrawl image](docs/VERIFICATION-0121149.md#sustained-traffic) validated **1,285,836 RustCrawl responses** and **388,480 Firecrawl responses** at 64 clients per stack. Each stack had a separate load generator. The test used controlled pages and search results. Earlier [overload tests](docs/LOAD-TEST.md#independent-cloudflare-generators) had substantial failures near 100,000 simultaneous requests. This build has no verified capacity at that concurrency.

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

The audit covers **1,599 tracked upstream entries** at [Firecrawl 9d4422d](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0). Of **226 in-scope files under `apps/api/src`**, 87 have a Rust reimplementation, 54 have a replacement, 71 are partial, and 14 have an identified gap. The port also retains or adapts 15 files from Firecrawl’s existing native Rust crate. [How the files were counted and where each maps](docs/PORTING.md)

### Deployment status

Redis readiness returned HTTP 503 during primary loss and recovered to HTTP 200. Two controlled Sentinel failovers preserved all completed and in-flight test documents with two workers. The shared team limit of five held in a separate two-worker test. Upstream NuQ compatibility, provider extension points, and the isolated PDF.js fallback remain open. [Recovery and replica tests](docs/BENCHMARKS.md#recovery-and-replica-tests)

## Contributing and licensing

Start with the [contribution guide](CONTRIBUTING.md). This project carries over and modifies Firecrawl’s native Rust core and ports its self-hosted orchestration. The workspace uses [AGPL-3.0-only](LICENSE). See [NOTICE](NOTICE.md) for upstream attribution and source provenance.
