# RustCrawl

**A self-hosted Rust port of Firecrawl for web scraping, crawling, and document extraction.** RustCrawl uses a v2 HTTP API, Redis-backed jobs, and Chromium rendering. [Upstream Firecrawl](https://github.com/firecrawl/firecrawl)

[Quickstart](#quickstart) · [Review guide](docs/REVIEW.md) · [Benchmarks](docs/BENCHMARKS.md) · [Port coverage](docs/PORTING.md) · [Configuration](docs/CONFIGURATION.md) · [License](LICENSE)

## Performance

**[23 December 2026 verification](docs/VERIFICATION-DE55093.md)** · RustCrawl `de55093` against a digest-pinned, self-hosted Firecrawl release

Each stack completed a burst of **100,000 TCP-confirmed concurrent requests** across ten private Cloudflare replicas. Both returned **100,000/100,000 valid responses**. RustCrawl delivered **3.96×** the valid throughput in this paired run.

| Metric | RustCrawl | Firecrawl |
| --- | ---: | ---: |
| Valid responses/s at 100k in flight | **9,975.06** | 2,518.32 |
| p99 at 100k in flight | **9.321 s** | 38.624 s |
| HTTP errors and connection failures at 100k | 0 | 0 |
| Complex pages, 48 clients, median valid responses/s | **38.41** | 18.91 |
| Strict scrape cases | 28/29 | 28/29 |
| Browser assertions | 24/24 | 24/24 |

**What 100k means here** is the number of client requests awaiting completion, including queued work. RustCrawl had 2,560 active API slots across ten replicas. A generator process on each API host sent requests over loopback, with a 4.5-second hold on the first wave. Public ingress, off-host generators, browser rendering and search at this concurrency remain unverified. [Burst protocol and per-replica data](docs/VERIFICATION-DE55093.md#100000-concurrent-requests) · [Earlier release benchmarks](docs/VERIFICATION-1E12D9C.md)

Build `de55093` matched **65/74** normalized API cases with the normal Rust renderer and **72/74** with source-order PDF output and Firecrawl’s Playwright service. The two differences in the source-PDF profile were localhost rejection and a queue timestamp. [Case breakdown and reference image](docs/VERIFICATION-DE55093.md#api-and-extraction-quality)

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

This publishes the API on `127.0.0.1:13092` and starts a Redis-backed worker, a Chromium sidecar, and the bundled RustXNG search service. Check `/health/readiness` to verify the API can reach its queue backend and write to Redis (when `NUQ_BACKEND=fdb` is selected, FDB health is checked first). Set `API_PUBLISH_HOST` to an explicit address for clients on other machines. If you set `TEST_API_KEY` in `.env`, send `Authorization: Bearer <your key>` with each API request. See [configuration and source builds](docs/CONFIGURATION.md) and the [RustXNG integration notes](docs/RUSTXNG.md).

## What runs in Rust

| Capability | Implementation |
| --- | --- |
| Scrape and browser rendering | HTTP fetch, Chromium over CDP, extraction, and Markdown conversion |
| Crawl and map | Discovery, scope, robots rules, sitemaps, batches, and job status |
| Documents | PDF and document parsing, isolated PDF text recovery, OCR for scanned PDFs and opt-in raster image OCR |
| Search and extraction | Built-in RustXNG metasearch service (SearXNG-compatible JSON), SearXNG/DDG fallback, and OpenAI-compatible or Ollama model backends |
| Job processing | Rust workers with BullMQ on Redis (default) or the optional FoundationDB NuQ backend and reconciler |

The audit covers **1,599 tracked upstream entries** at [Firecrawl 2d4c814](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab). Of **226 in-scope files under `apps/api/src`**, 170 have a Rust reimplementation and 56 have a replacement. The port also retains or adapts 15 files from Firecrawl’s existing native Rust crate. [How the files were counted and where each maps](docs/PORTING.md)

### Deployment status

Redis readiness returned HTTP 503 during primary loss and recovered to HTTP 200. Two controlled Sentinel failovers preserved all completed and in-flight test documents with two workers. The shared team limit of five held in a separate two-worker test. Build `de55093` passed native FoundationDB end-to-end checks and a live Cloudflare R2 presigned upload, parse and cleanup check. [Recovery and replica tests](docs/BENCHMARKS.md#recovery-and-replica-tests) · [Worker and storage checks](docs/VERIFICATION-DE55093.md#worker-and-storage-checks)

## Contributing and licensing

Start with the [contribution guide](CONTRIBUTING.md). This project carries over and modifies Firecrawl’s native Rust core and ports its self-hosted orchestration. The workspace uses [AGPL-3.0-only](LICENSE). See [NOTICE](NOTICE.md) for upstream attribution and source provenance.
