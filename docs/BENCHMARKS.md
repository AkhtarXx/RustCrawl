# Performance and correctness

## Latest Redis-based release candidate

[Candidate ebb46a3](VERIFICATION-EBB46A3.md) reran both 74-case profiles on the build with the corrected SearXNG deadline and external uploads. The report includes successful 100,000-request bursts and the gap between client pending counts and TCP overlap confirmations on Rust.

## 22 December candidate measurements

[Candidate 57438ce](VERIFICATION-57438CE.md) was tested with two 74-case profiles, a 511-page extraction comparison and verified 100,000 pending requests per stack. The report identifies the exact tested binaries and a later search deadline fix.

## Current release

The [1e12d9c comparison](VERIFICATION-1E12D9C.md) reports two 100k bursts with confirmed client overlap per stack, two unheld bursts, a 511-page extraction evaluation and two 74-case replays.

## Earlier comparisons

The [0121149 comparison](VERIFICATION-0121149.md) covers both Firecrawl images, the 511-page evaluation, the 30-minute run and the remaining API differences. The [previous release](RELEASE-2026-12-21.md) and the figures below describe earlier builds.

## Admission-control release

RustCrawl `077eeae` was compared with the same pinned self-hosted Firecrawl release. Both stacks returned **28/29** valid responses on the strict scrape corpus and **144/144** in the 48-client complex burst. The burst p95 was **1.76 s** for RustCrawl and **5.57 s** for Firecrawl. Both stacks returned all 32 batch documents, all 48 crawl documents, and all expected sitemap links. Both returned HTTP 500 for the empty-origin fixture.

The configured release passed **16/16** production edge tests and **11/11** overload and recovery checks. The API replay reproduced **47 of 74** normalized matches with the same case outcomes as the preceding release. Five cases had different HTTP statuses, eleven differed in HTTP 400 error wording, and eleven differed in successful response content or metadata. See the [capacity and overload report](LOAD-TEST.md) for admission, browser, and search results.

The [release measurements](benchmarks/cloudflare-2026-12-18-overload.json) include every compatibility difference and the per-case accuracy results.

## Previous paired release

**18 December 2026 · Rust build `d4e2db7` · Private Cloudflare Linux runner · Four vCPUs**

The tests compared the pinned self-hosted Firecrawl API image with a source-built Rust release on the same runner and fixture origin. The upstream runtime used PostgreSQL/RabbitMQ and its TypeScript Playwright sidecar. Rust used BullMQ on Redis and built-in Chromium. Both APIs used the same pinned RustXNG service for live search. Results measure both complete deployments. The [evaluation protocol](EVALUATION.md) describes the separate work needed for public ground-truth quality scores.

| Workload | Original Firecrawl | Rust |
| --- | ---: | ---: |
| Mixed scrape, 8 concurrent, p95 | 1.206 s | 0.391 s |
| Browser scrape, 6 concurrent, p95 | 0.582 s | 0.513 s |
| Mixed burst, 24 concurrent, p95 | 2.749 s | 0.981 s |
| Mixed burst, 48 concurrent, p95 | 5.347 s | 1.714 s |
| Mixed burst, 48 concurrent, valid results per second | 18.01 | 37.09 |
| 120-second mixed soak, 16 concurrent, valid results per second | 15.80 | 30.94 |
| 32-document batch, completion | 11.210 s | 1.997 s |
| 48-document crawl, completion | 15.065 s | 2.060 s |
| 48-link sitemap map, single request | 37.98 ms | 52.29 ms |

Both stacks passed all **144** checks in the 48-client burst. During the 120-second-minimum soak, upstream passed **1,920/1,920** and Rust passed **3,776/3,776**. Both passed **28 of 29** strict scrape cases, including an 8,000-record HTML page, 900-level nesting, legacy encodings, rendered JavaScript, and a 24-page PDF with and without a three-page cap. Both returned HTTP 500 for the empty-origin fixture. Both returned every expected batch and crawl document and found every expected sitemap link.

Batch, crawl, and map are individual workflow timings. The upstream batch took 2.519 seconds in the preceding run on the same runner with the prior Rust build. This spread limits what one run can establish about batch speed.

The [capacity and overload report](LOAD-TEST.md) records bursts through 50,000 clients, a 1,000-client mixed soak, and a separate 100,000-request HTTP test limited to 256 concurrent clients.

## Compatibility

The historical replay produced **47 normalized matches out of 74 cases**. Five cases returned different HTTP statuses. Eleven returned the same HTTP 400 status with different error wording. The remaining eleven differed in successful response bodies, including Markdown rendering, document HTML, duplicate robots metadata, and the time of the last successful scrape. The comparator normalizes volatile fields and formatting differences. Its match count measures API compatibility on those cases.

On 19 December 2026, a fresh Linux release build of RustCrawl `4ad46ca` reproduced all 74 case classifications and HTTP statuses against pinned Firecrawl. Both passed 28 of 29 strict scrape cases, 24 of 24 browser checks, and 144 of 144 complex checks at 48 clients. The complex burst p95 was 1.63 s for RustCrawl and 4.79 s for Firecrawl. Both completed the 32-document batch, 48-document crawl, and 48-link sitemap checks. [Final-build replay and binary hashes](benchmarks/cloudflare-2026-12-19-candidate-replay.json) · [Earlier `cf862a7` replay](benchmarks/cloudflare-2026-12-19-correctness-recheck.json)

| Case | Pinned Firecrawl | RustCrawl | Observed difference |
| --- | ---: | ---: | --- |
| Screenshot with the configured engines | 500 | 200 | RustCrawl returned an image from its Chromium path. |
| Browser actions with the configured engines | 400 | 500 | Firecrawl returned `SCRAPE_ACTIONS_NOT_SUPPORTED`. RustCrawl returned `SCRAPE_ALL_ENGINES_FAILED`. |
| Localhost connection-refused fixture | 200 | 400 | Firecrawl included an upstream error in the document. RustCrawl rejected the URL. |
| `rawBase64` with Markdown | 200 | 400 | Firecrawl returned Markdown. RustCrawl rejects `rawBase64` combined with other formats. |
| Unresolvable host fixture | 200 | 500 | Firecrawl represented the failure in the document. RustCrawl returned `SCRAPE_SITE_ERROR`. |

## Live source checks

Both stacks passed **5/5** checks against public sources. The corpus checked JavaScript-rendered quotes, product names and prices, section headings in two long technical documents, and extraction from a 15-page multi-column paper. Both returned the expected markers and reported all 15 pages for the paper. Throughput and latency comparisons use the controlled fixture rather than public network timing. [Quotes to Scrape](https://quotes.toscrape.com/js/) · [Books to Scrape](https://books.toscrape.com/) · [Python PEP 8](https://peps.python.org/pep-0008/) · [PostgreSQL documentation](https://www.postgresql.org/docs/17/transaction-iso.html) · [Research PDF](https://arxiv.org/pdf/1706.03762)

## Extraction changes

- **Raw Markdown.** The initial API runs found HTTP 200 responses that changed Markdown tables and code fences. The fix preserves the raw body. The subsequent paired run, Rust sidecar, and separate Chromium regression passed.
- **Multi-page PDF.** The earlier paired test found that the native parser discarded numbered text on 23 of 24 pages. The final release preserved all 24 markers through the API and honored the three-page cap.
- **Local OCR.** RustCrawl recovered the expected text from a scanned PDF, a raster upload, and a mixed text-and-image PDF. It honored a two-page scanned PDF cap. The pinned self-hosted Firecrawl configuration missed those checks. HTTP responses and extracted text are in the edge results.

RustCrawl passed **16/16** controlled API edge checks, including preserving partial search results under a deadline, deduplicating pages, rejecting malformed hits, and idempotent Redis lease repair. Both stacks passed **3/3** live web-search checks against the shared RustXNG instance. RustCrawl also returned five usable hits each for the live image and news queries and passed **17/17** RustXNG integration checks. Live provider latency is sensitive to network and cache state.

The default workspace suite passed **715 tests**. External-tool and live integration tests are gated in that suite. The three live RustXNG integration tests ran separately.

## Recovery and replica tests

| Scenario | Observed behavior |
| --- | --- |
| Worker killed during a 24-document batch | All 24 distinct documents recovered in 95.28 seconds. The origin saw one retry. |
| Redis process paused | Readiness returned HTTP 503 after 1.01 seconds while liveness stayed HTTP 200. Readiness returned HTTP 200 after Redis resumed. A fixture scrape then succeeded. |
| One worker, configured team limit 5 | Five simultaneous origin requests. |
| Two workers, configured team limit 5 | Five simultaneous origin requests on the final build, down from ten in the previous run. All 28 expected documents returned in both replica configurations. |

The checks above used one Redis instance. A separate 19 December test stopped the primary in a two-node Redis deployment monitored by three Sentinels. RustCrawl used a stable HAProxy endpoint that routed to the writable primary. A read-only node still answered `PING`, so the original readiness probe returned HTTP 200. The write probe returned HTTP 503 and liveness stayed HTTP 200.

The initial failover runs could return completed batches with missing documents. RustCrawl now records terminal crawl-member status after BullMQ persists the result, propagates Redis read errors during crawl status assembly, and retries transient crawl-member failures before marking them terminal. Both two-worker retests on `4ad46ca` preserved the eight documents completed before the outage, recovered all sixteen in flight, and completed eight new documents after promotion. No duplicate documents were returned. The origins saw two additional attempts in the first trial and one in the second. Readiness recovered in **6.58 s** and **29.14 s**. [Failover trials, binary hashes, and topology](benchmarks/local-2026-12-19-redis-failover.json)

The tests covered a stable-primary endpoint and synchronized test data. Redis replication is asynchronous by default. Recovery time and how much data a failover can lose depend on the deployment. [Redis replication and failover behavior](https://redis.io/docs/latest/operate/oss_and_stack/management/replication/)

## Reproduce

Start isolated test instances of both APIs on a common host. Configure the instances to accept the loopback fixture by setting `ALLOW_LOCAL_WEBHOOKS=true` in their test environments.

```sh
python scripts/parity/hardening.py \
  --original http://127.0.0.1:13004 \
  --rust http://127.0.0.1:13092 \
  --pdf scripts/parity/fx/parse-text.pdf \
  --multipage-pdf scripts/parity/fx/parse-multipage.pdf \
  --soak-seconds 120 \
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

The [18 December recorded results](benchmarks/cloudflare-2026-12-18-final.json) contain the per-case outcomes, release binary hashes, upstream image digests, and failure exercises. The [17 December release run](benchmarks/cloudflare-2026-12-17-final.json) and [initial comparison](benchmarks/cloudflare-2026-12-17.json) provide earlier baselines. Regenerate the historical capacity figure with `python scripts/audit/render_benchmark.py` and Matplotlib.
