# RustCrawl

**A self-hosted Rust port of Firecrawl for web scraping, crawling, and document extraction.** RustCrawl uses a v2 HTTP API, Redis-backed jobs, and Chromium rendering. [Upstream Firecrawl](https://github.com/firecrawl/firecrawl)

[Quickstart](#quickstart) · [Review guide](docs/REVIEW.md) · [Benchmarks](docs/BENCHMARKS.md) · [Port coverage](docs/PORTING.md) · [Configuration](docs/CONFIGURATION.md) · [License](LICENSE)

## Performance

With ten Cloudflare API replicas and ten separate generator VMs, RustCrawl validated **9,999,488 of 10,000,000 HTTP attempts**, and pinned Firecrawl validated **10,000,000 of 10,000,000**. RustCrawl delivered **4.65–5.64×** Firecrawl's valid throughput on three completed, matched one-million-request shards. The Rust volume run used a checkpointed continuation. [Independent-generator results](docs/LOAD-TEST.md#independent-cloudflare-generators)

In a follow-up with **100,000 offered HTTP/2 requests** and a **2,560 active-dispatch cap**, both stacks returned **100,000 valid responses**. RustCrawl finished in **16.68 s** and pinned Firecrawl finished in **33.15 s**. [HTTP/2 failure analysis and retest](docs/LOAD-TEST.md#http2-failure-analysis-and-retest)

[![Four-replica capacity test. Both stacks validated 1.02 million HTTP scrapes. RustCrawl delivered 8,813 valid responses per second and pinned Firecrawl delivered 933. Burst results show successful response shares at 50,000 and 100,000 offered clients.](docs/assets/capacity.png)](docs/LOAD-TEST.md)

Both stacks validated every response in a **1,020,000-request** HTTP run at **1,024 concurrent clients** across four private Cloudflare replicas. RustCrawl completed the run in **1 min 56 s** and pinned self-hosted Firecrawl completed it in **18 min 13 s**, a **9.44×** difference in verified throughput for this workload. At 100,000 offered clients, RustCrawl returned 5,120 valid responses and 94,880 capacity responses while all four replicas stayed ready. Firecrawl returned zero valid responses and all four API processes exited. [Capacity tests, per-runner results, and limitations](docs/LOAD-TEST.md)

Both stacks passed **144/144** checks at 48 concurrent requests and **28/29** strict scrape cases. The API compatibility replay recorded **47/74** normalized matches. [Accuracy tests and per-case differences](docs/BENCHMARKS.md)

## Quickstart

Run from the repository root with Docker Compose v2 and BuildKit.

```sh
cp .env.example .env
docker compose up -d --build --wait
```

```sh
curl --fail-with-body http://127.0.0.1:3002/v2/scrape \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com","formats":["markdown"]}'
```

This publishes the API on `127.0.0.1:3002` and starts a Redis-backed worker, a Chromium sidecar, and the bundled RustXNG search service. Check `/health/readiness` to verify the API can reach Redis. Set `API_PUBLISH_HOST` to an explicit address for clients on other machines. If you set `TEST_API_KEY` in `.env`, send `Authorization: Bearer <your key>` with each API request. See [configuration and source builds](docs/CONFIGURATION.md) and the [RustXNG integration notes](docs/RUSTXNG.md).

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
