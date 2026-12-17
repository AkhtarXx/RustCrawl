# Performance and correctness

**17 December 2026 · Final Rust build `6c8f788` · Private Cloudflare Linux runner · Four vCPUs**

The tests compared the original Firecrawl API image with a source-built Rust release on the same runner and fixture origin. The upstream runtime used PostgreSQL/RabbitMQ and its TypeScript Playwright sidecar. Rust used BullMQ on Redis and built-in Chromium. Results measure both complete deployments.

| Workload | Original Firecrawl | Rust |
| --- | ---: | ---: |
| Mixed scrape, 8 concurrent, p95 | 1.310 s | 0.436 s |
| Browser scrape, 6 concurrent, p95 | 0.607 s | 0.503 s |
| Mixed burst, 24 concurrent, p95 | 2.794 s | 1.104 s |
| Mixed burst, 48 concurrent, p95 | 5.754 s | 1.775 s |
| Mixed burst, 48 concurrent, valid results per second | 17.20 | 34.53 |
| Mixed soak, 16 concurrent, valid results per second | 15.36 | 29.43 |
| 32-document batch, completion | 5.241 s | 1.790 s |
| 48-document crawl, completion | 14.809 s | 2.001 s |
| 48-link sitemap map, single request | 33.14 ms | 53.45 ms |

The replay checked actual content, metadata, status, and completed documents. Both stacks passed all **144** checks in the 48-client burst. In the 60-second-minimum soak, upstream passed **960/960** and Rust passed **1,792/1,792**. Both passed **28 of 29** strict scrape cases, including an 8,000-record HTML page, 900-level nesting, legacy encodings, rendered JavaScript, and a 24-page PDF with and without a three-page cap. Both returned HTTP 500 for the empty-origin fixture. Both returned every expected document in the batch and crawl and found every expected sitemap link.

## Compatibility

The historical replay produced **47 normalized matches out of 74 cases**. Five cases returned different HTTP statuses. Eleven returned the same HTTP 400 status with different error wording. The remaining eleven differed in successful response bodies, including Markdown rendering, document HTML, duplicate robots metadata, and the time of the last successful scrape. The comparator normalizes volatile fields and formatting differences. Its match count measures API compatibility on those cases.

## Live source checks

Both stacks passed **5/5** checks against public sources. The corpus checked JavaScript-rendered quotes, product names and prices, section headings in two long technical documents, and extraction from a 15-page multi-column paper. Both returned the expected markers and reported all 15 pages for the paper. Throughput and latency comparisons use the controlled fixture rather than public network timing. [Quotes to Scrape](https://quotes.toscrape.com/js/) · [Books to Scrape](https://books.toscrape.com/) · [Python PEP 8](https://peps.python.org/pep-0008/) · [PostgreSQL documentation](https://www.postgresql.org/docs/17/transaction-iso.html) · [Research PDF](https://arxiv.org/pdf/1706.03762)

## Extraction changes

- **Raw Markdown.** The initial API runs found HTTP 200 responses that changed Markdown tables and code fences. The fix preserves the raw body. The subsequent paired run, Rust sidecar, and separate Chromium regression passed.
- **Multi-page PDF.** The earlier paired test found that the native parser discarded numbered text on 23 of 24 pages. The final release preserved all 24 markers through the API and honored the three-page cap.

The final workspace passed **707 tests** locally, with the live-browser and Redis integration tests gated in the default suite. The live Chromium regression passed separately. Workspace-wide Clippy passed with warnings denied.

## Recovery and replica tests

| Scenario | Observed behavior |
| --- | --- |
| Worker killed during a 24-document batch | All 24 distinct documents recovered in 95.41 seconds. The origin saw one retry. |
| Redis process paused | On the final build, readiness returned HTTP 503 after 1.01 seconds while liveness stayed HTTP 200. Readiness returned HTTP 200 after Redis resumed. A fixture scrape then succeeded. |
| One worker, configured team limit 5 | Five simultaneous origin requests. |
| Two workers, configured team limit 5 | Five simultaneous origin requests on the final build, down from ten in the previous run. All 28 expected documents returned in both replica configurations. |

The replica and readiness tests used one Redis instance. Replicated Redis failover, longer soaks, scanned-document OCR, and model accuracy require separate validation.

## Reproduce

Start isolated test instances of both APIs on a common host. Configure the instances to accept the loopback fixture by setting `ALLOW_LOCAL_WEBHOOKS=true` in their test environments.

```sh
python scripts/parity/hardening.py \
  --original http://127.0.0.1:13004 \
  --rust http://127.0.0.1:13092 \
  --pdf scripts/parity/fx/parse-text.pdf \
  --multipage-pdf scripts/parity/fx/parse-multipage.pdf \
  --soak-seconds 60 \
  --output results.json
```

For the historical replay, start `HITS=/tmp/rustcrawl-fixture-hits.log node scripts/parity/site.js` and run the paired comparator against its loopback fixture.

```sh
python scripts/parity/replay_74.py \
  --original http://127.0.0.1:13004 \
  --rust http://127.0.0.1:13092 \
  --fixture http://127.0.0.1:8099 \
  --output parity74.json

python scripts/parity/live_corpus.py \
  --original http://127.0.0.1:13004 \
  --rust http://127.0.0.1:13092 \
  --output live-sources.json
```

The [final recorded results](benchmarks/cloudflare-2026-12-17-final.json) contain the per-case outcomes, release binary hashes, upstream image digests, and failure exercises. The [previous run](benchmarks/cloudflare-2026-12-17.json) records the behavior before the Redis and worker fixes. Regenerate the README figure from the final JSON with `python scripts/audit/render_benchmark.py` and Matplotlib.
