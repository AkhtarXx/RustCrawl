# RustCrawl

**A self-hosted Rust port of Firecrawl for web scraping, crawling, and document extraction.** RustCrawl uses a v2 HTTP API, Redis-backed jobs, and Chromium rendering. [Upstream Firecrawl](https://github.com/firecrawl/firecrawl)

[Quickstart](#quickstart) · [Review guide](docs/REVIEW.md) · [Benchmarks](docs/BENCHMARKS.md) · [Port coverage](docs/PORTING.md) · [Configuration](docs/CONFIGURATION.md) · [License](LICENSE)

## Performance

The numbers below describe previous releases. For the current source coverage and remaining API differences, see the [38-commit review](docs/UPSTREAM-REVIEW.md).

Ten Cloudflare API replicas and ten independent generators ran eight matched HTTP/2 tiers against controlled scrape fixtures. Each tier offered 100,000 requests per stack. p99 is the per-generator range across all attempts, including client queue time.

| Measured in flight | RustCrawl | Pinned Firecrawl |
| ---: | --- | --- |
| 2,560 | 100,000 valid · 13.20 s · p99 10.46–12.90 s | 100,000 valid · 35.19 s · p99 29.14–34.88 s |
| 20,000 | 100,000 valid · 16.46 s · p99 12.04–15.95 s | 72,496 valid · 64.62 s · p99 27.17–64.13 s |

RustCrawl delivered **2.67×** the valid throughput at 2,560 in flight, where both stacks validated every response. A paced retest raised RustCrawl's fully valid peak to **35,999 measured in flight** with all 100,000 responses valid. With 200,000 offered requests per stack at the 100,000 cap, RustCrawl peaked at **99,036 in flight** with **15,680 valid responses**, and Firecrawl peaked at **99,688 in flight** with **86,255 valid responses**. [Paced retest and failure counts](docs/LOAD-TEST.md#paced-http2-arrivals)

In a **30-minute mixed soak** with 64 concurrent clients per stack, RustCrawl validated **2,145,333** responses and pinned Firecrawl validated **440,670**, with zero failures on either stack. RustCrawl sustained **4.87×** the valid throughput, with p99 at **395 ms** compared with **595 ms**. The workload included controlled search and Chromium rendering. [Mixed soak settings and results](docs/LOAD-TEST.md#30-minute-mixed-soak)

With ten Cloudflare API replicas and ten separate generator VMs, RustCrawl validated **9,999,488 of 10,000,000 HTTP attempts**, and pinned Firecrawl validated **10,000,000 of 10,000,000**. RustCrawl delivered **4.65–5.64×** Firecrawl's valid throughput on three completed, matched one-million-request shards. The Rust volume run used a checkpointed continuation. [Independent-generator results](docs/LOAD-TEST.md#independent-cloudflare-generators)

[![Four-replica capacity test. Both stacks validated 1.02 million HTTP scrapes. RustCrawl delivered 8,813 valid responses per second and pinned Firecrawl delivered 933. Burst results show successful response shares at 50,000 and 100,000 offered clients.](docs/assets/capacity.png)](docs/LOAD-TEST.md)

In the separate four-replica run, both stacks validated every response across **1,020,000 requests** at **1,024 concurrent clients**. RustCrawl finished in **1 min 56 s** and Firecrawl finished in **18 min 13 s**, a **9.44×** valid-throughput ratio for that workload. [Four-replica capacity results](docs/LOAD-TEST.md#four-replica-comparison)

Both stacks passed **144/144** checks at 48 concurrent requests and **28/29** strict scrape cases. The API compatibility replay recorded **47/74** normalized matches. [Accuracy tests and per-case differences](docs/BENCHMARKS.md)

Both stacks scored **0.8533 macro F1** on 511 held-out WCXB pages served from archived HTML. Each extracted nonempty text from **506/511** pages. [Dataset, per-category scores, and evaluator](docs/EVALUATION.md#held-out-wcxb-results)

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
