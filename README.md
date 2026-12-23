# RustCrawl

**A self-hosted Rust port of Firecrawl for web scraping, crawling, and document extraction.** RustCrawl uses a v2 HTTP API, Redis-backed jobs, and Chromium rendering. [Upstream Firecrawl](https://github.com/firecrawl/firecrawl)

[Quickstart](#quickstart) · [Review guide](docs/REVIEW.md) · [Benchmarks](docs/BENCHMARKS.md) · [Port coverage](docs/PORTING.md) · [Configuration](docs/CONFIGURATION.md) · [License](LICENSE)

## Performance

**[21 December 2026 measurements](docs/VERIFICATION-1E12D9C.md)** · [Rust runtime `1e12d9c`](https://github.com/AkhtarXx/RustCrawl/commit/1e12d9c10980ce5b53d77fd44c9c813b7700b719) · [Firecrawl `9d4422d`](https://github.com/firecrawl/firecrawl/commit/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0)

Across ten private Cloudflare replicas, both stacks returned **400,000/400,000 valid responses each** in four 100k bursts. Two bursts per stack confirmed 100,000 simultaneous pending HTTP requests using a 4.5-second delay on the first wave. The generators shared hosts with the APIs and used loopback connections.

| Workload | RustCrawl | Firecrawl | Valid throughput ratio |
| --- | ---: | ---: | ---: |
| 100k requests per burst, no added hold | 18,491/s | 2,763/s | **6.69×** |
| 100k confirmed in flight, initial hold included | 10,322/s | 2,957/s | **3.49×** |
| Complex pages, 48 clients on one host | 39.36/s | 18.55/s | **2.12×** |

| Quality and latency | RustCrawl | Firecrawl |
| --- | ---: | ---: |
| p99 without the hold | 4.629 s | 34.040 s |
| p99 with 100k confirmed in flight | 8.768 s | 31.355 s |
| WCXB text extraction F1 on 511 archived pages | 0.8533 | 0.8533 |
| Strict scrape cases | 28/29 | 28/29 |
| Browser assertions | 24/24 | 24/24 |

**What 100k means here** is the number of client requests awaiting completion, including queued work. RustCrawl had 2,560 active API slots across the ten replicas. Without the hold, RustCrawl peaked at 97,651 and 96,112 pending requests. The tests used controlled HTML, tables, delayed responses and large documents. Public ingress, browser rendering and search at this concurrency remain unverified. [Trial data and limits](docs/VERIFICATION-1E12D9C.md#100000-requests-per-trial) · [Earlier edge failures](docs/LOAD-TEST.md#independent-cloudflare-generators)

**65/74 normalized API cases matched** using the normal Rust renderer. With source-order PDF output and Firecrawl’s Playwright service, 71/74 matched. The three remaining differences involve a grouped PDF header, local target rejection and queue timestamps. [Case breakdown](docs/VERIFICATION-1E12D9C.md#compatibility)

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

Redis readiness returned HTTP 503 during primary loss and recovered to HTTP 200. Two controlled Sentinel failovers preserved all completed and in-flight test documents with two workers. The shared team limit of five held in a separate two-worker test. The optional FoundationDB NuQ backend, provider extension layer, independent bounded PDF fallback, service modules/request/worker-role wiring, true cross-site OOPIF frames and live built-in-Chrome PDF handoff are implemented; hosted S3/R2 upload verification and a fresh 100k burst remain open. [Recovery and replica tests](docs/BENCHMARKS.md#recovery-and-replica-tests)

## Contributing and licensing

Start with the [contribution guide](CONTRIBUTING.md). This project carries over and modifies Firecrawl’s native Rust core and ports its self-hosted orchestration. The workspace uses [AGPL-3.0-only](LICENSE). See [NOTICE](NOTICE.md) for upstream attribution and source provenance.
