# RustCrawl

**A self-hosted Rust port of Firecrawl for web scraping, crawling, and document extraction.** RustCrawl uses a v2 HTTP API, Redis-backed jobs, and Chromium rendering. [Upstream Firecrawl](https://github.com/firecrawl/firecrawl)

[Quickstart](#quickstart) · [Benchmarks](docs/BENCHMARKS.md) · [Port coverage](docs/PORTING.md) · [Configuration](docs/CONFIGURATION.md) · [License](LICENSE)

## Performance

[![Paired Firecrawl benchmark. At 48 concurrent clients, p95 latency was 5.75 seconds for upstream and 1.78 seconds for RustCrawl. A 48-document crawl took 14.81 seconds for upstream and 2.00 seconds for RustCrawl.](docs/assets/benchmark.png)](docs/BENCHMARKS.md)

Both stacks passed **144/144** checks at 48 concurrent requests, **28/29** strict scrape cases, and **5/5** live source checks. Both returned every expected document in the batch and crawl tests. The historical API replay recorded **47/74** normalized matches. The 17 December 2026 comparison used a private four-vCPU Linux runner, the same fixture origin, and each stack’s own queue and browser configuration. [Exact measurements, reproduction, and limits](docs/BENCHMARKS.md)

## Quickstart

Run from the repository root with Docker Compose v2 and BuildKit.

```sh
cp .env.example .env
git submodule update --init vendor/rustxng
docker compose up -d --build --wait
```

```sh
curl --fail-with-body http://127.0.0.1:3002/v2/scrape \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com","formats":["markdown"]}'
```

This starts the API on port 3002, a Redis-backed worker, a Chromium sidecar, and the built-in [RustXNG](https://github.com/sahenjp/RustXNG-old) metasearch service for `/v2/search`. The example assumes a trusted development network. If you set `TEST_API_KEY` in `.env`, include `Authorization: Bearer <your key>` in each API request. See [configuration and source builds](docs/CONFIGURATION.md) and the [RustXNG integration notes](docs/RUSTXNG.md).

## What runs in Rust

| Capability | Implementation |
| --- | --- |
| Scrape and browser rendering | HTTP fetch, Chromium over CDP, extraction, and Markdown conversion |
| Crawl and map | Discovery, scope, robots rules, sitemaps, batches, and job status |
| Documents | PDF and document parsing, isolated PDF text recovery, OCR for scanned PDFs and opt-in raster image OCR |
| Search and extraction | Built-in RustXNG metasearch service (SearXNG-compatible JSON), SearXNG/DDG fallback, and OpenAI-compatible or Ollama model backends |
| Job processing | Rust workers and BullMQ on Redis |

The audit covers **1,573 tracked upstream entries** at a pinned commit. Of **215 in-scope files under `apps/api/src`**, 94 have a Rust reimplementation, 54 have a replacement, 50 are partial, and 17 have an identified gap. The port also retains or adapts 15 files from Firecrawl’s existing native Rust crate. [How the files were counted and where each maps](docs/PORTING.md)

### Deployment status

Redis readiness returned HTTP 503 during a Redis interruption and recovered to HTTP 200. The shared team limit of five held with two workers. Upstream NuQ compatibility, provider extension points, the isolated PDF.js fallback, and replicated Redis failover remain separate work. [Verification and remaining work](docs/BENCHMARKS.md#recovery-and-replica-tests)

## Contributing and licensing

Start with the [contribution guide](CONTRIBUTING.md). This project carries over and modifies Firecrawl’s native Rust core and ports its self-hosted orchestration. The workspace uses [AGPL-3.0-only](LICENSE). See [NOTICE](NOTICE.md) for upstream attribution and source provenance.
