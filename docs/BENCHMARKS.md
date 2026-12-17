# Performance and correctness

**17 December 2026 · Private Cloudflare Linux runner · Four vCPUs**

The tests compared the original Firecrawl API image with a source-built Rust release on the same runner and fixture origin. The upstream runtime used PostgreSQL/RabbitMQ and its TypeScript Playwright sidecar. Rust used BullMQ on Redis and built-in Chromium. Results measure both complete deployments.

| Workload | Original Firecrawl | Rust |
| --- | ---: | ---: |
| Mixed scrape, 8 concurrent, p95 | 1.278 s | 0.425 s |
| Browser scrape, 6 concurrent, p95 | 0.560 s | 0.535 s |
| Mixed burst, 24 concurrent, p95 | 2.945 s | 0.965 s |
| Mixed burst, 48 concurrent, p95 | 5.155 s | 1.755 s |
| Mixed burst, 48 concurrent, valid results per second | 19.10 | 36.89 |
| Mixed soak, 16 concurrent, valid results per second | 16.28 | 31.48 |
| 32-document batch, completion | 7.460 s | 1.992 s |
| 48-document crawl, completion | 15.177 s | 1.798 s |

The replay checked actual content, metadata, status, and completed documents. Both stacks passed all **144** checks in the 48-client burst. In the soak, upstream passed **1,024/1,024** and Rust passed **1,920/1,920**. Both passed **26 of 27** strict scrape cases, including an 8,000-record HTML page, 900-level nesting, malformed markup, legacy encodings, and rendered JavaScript. Both returned HTTP 500 for the empty-origin fixture.

## Extraction changes

- **Raw Markdown.** The initial API runs found HTTP 200 responses that changed Markdown tables and code fences. The fix preserves the raw body. The subsequent paired run, Rust sidecar, and separate Chromium regression passed.
- **Multi-page PDF.** The paired document test found that the native parser discarded the numbered text on 23 of 24 pages. A later correction restored all 24 markers and retained the three-page cap in the local regression. Cloud timings are from the build before this PDF correction.

The workspace passed **711 tests** after the PDF change. The Chromium regression ran separately. Clippy passed for the core and scrape crates with warnings denied.

## Recovery and replica tests

| Scenario | Observed behavior |
| --- | --- |
| Worker killed during a 24-document batch | All 24 distinct documents recovered in 65.63 seconds. The origin saw one retry. |
| Redis process paused | Public readiness returned HTTP 200 while a real batch submission timed out at the three-second client deadline. A fixture scrape succeeded after Redis resumed. |
| One worker, configured team limit 5 | Five simultaneous origin requests. |
| Two workers, configured team limit 5 | Ten simultaneous origin requests. |

Use these measurements to evaluate the tested deployment. Public rollout needs dependency-aware readiness and a team limit shared across replicas. Redis failover, longer soaks, scanned-document OCR, and model accuracy require separate validation.

## Reproduce

Start isolated test instances of both APIs on a common host. Configure the instances to accept the loopback fixture by setting `ALLOW_LOCAL_WEBHOOKS=true` in their test environments.

```sh
python scripts/parity/hardening.py \
  --original http://127.0.0.1:13004 \
  --rust http://127.0.0.1:13092 \
  --pdf scripts/parity/fx/parse-text.pdf \
  --soak-seconds 60 \
  --output results.json
```

Add `--multipage-pdf scripts/parity/fx/parse-multipage.pdf` to check all 24 text markers and the cap. The [recorded results](benchmarks/cloudflare-2026-12-17.json) contain the per-case outcomes, release binary hashes, upstream image digest, and the failure exercises. Regenerate the README figure from that JSON with `python scripts/audit/render_benchmark.py` and Matplotlib.
