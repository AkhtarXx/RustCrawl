# Release verification, 21 December 2026

[Runtime 0121149](https://github.com/AkhtarXx/RustCrawl/commit/01211491340bf895c6159b5f9e2117103f58777a) is ready for review as a self-hosted Rust implementation of selected Firecrawl workflows. The tests support a workload-specific throughput improvement and equal text extraction scores. They leave API differences and capacity limits that preclude a drop-in compatibility claim.

## Which builds ran

Rust 1.100.1 built the API, browser and worker for Linux x86_64 with the lockfile and release profile. The two Cloudflare comparisons used the same three Rust binaries. Their SHA-256 checksums and the full upstream image digests are in each report. Both used the same pinned upstream browser image.

| Firecrawl API reference | Paired trials and replay | Text extraction | Sustained load |
| --- | --- | --- | --- |
| [Audited source 9d4422d](https://github.com/firecrawl/firecrawl/commit/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0), registry tag `sha-9d4422dcd4fd-linux-amd64` | [95bbb6864880](benchmarks/cloudflare-2026-12-21-0121149-9d4422d-release.json) | [511 pages](benchmarks/cloudflare-2026-12-21-0121149-9d4422d-wcxb.json) | Not run |
| Earlier image used by the [previous release](RELEASE-2026-12-21.md) | [dcebec7b3940](benchmarks/cloudflare-2026-12-21-0121149-legacy-release.json) | [511 pages](benchmarks/cloudflare-2026-12-21-0121149-legacy-wcxb.json) | [30 minutes](benchmarks/cloudflare-2026-12-21-0121149-legacy-soak.json) |

## Controlled tasks

On each four-vCPU Cloudflare runner, the [trial harness](../scripts/parity/repeat.py) alternated the order of services over four 144-request trials at 48 clients. The seven inputs cover Unicode, deep HTML, large lists, plain text, Markdown, gzip and delays. Throughput divides all validated responses by the sum of trial durations. The latency figure is the median of the four trial p95s.

| Reference and service | Valid | Total seconds | Valid/s | Median trial p95 |
| --- | ---: | ---: | ---: | ---: |
| Audited Firecrawl | 576/576 | 35.014 | 16.45 | 5,790 ms |
| RustCrawl in the same run | 576/576 | 17.171 | 33.54 | 2,025 ms |
| Earlier Firecrawl | 576/576 | 31.526 | 18.27 | 5,259 ms |
| RustCrawl in the same run | 576/576 | 14.923 | 38.60 | 1,714 ms |

The ratios were **2.04×** against the audited image and **2.11×** against the earlier image. The runs used repeated local fixtures. Live sites, network latency and model calls have different costs.

Both services in the audited run passed 24/24 browser assertions, 64/64 mixed assertions and 120/120 and 144/144 burst assertions. Both returned 32/32 batch and 48/48 crawl documents. Both sitemap checks found all 48 expected links and one extra. Both failed the zero-byte case with HTTP 500, leaving **28/29** strict checks each.

Each [WCXB evaluation](EVALUATION.md) measured macro F1 **0.853320** with 506/511 nonempty outputs for both services. This covers extracted HTML text. These scores provide no evidence of improved OCR, search relevance, model accuracy or identical Markdown formatting.

## Compatibility

The unchanged [74-case replay](../scripts/parity/replay_74.py) matched 63 cases against each image. Against the same earlier image, the previous runtime matched 60. Three cases now match after the Markdown emphasis change, covering rich HTML, full content and excluded tags. No previously matching case regressed on that baseline.

| Remaining cases | Count | Observed difference |
| --- | ---: | --- |
| Screenshot, actions | 2 | Firecrawl returned 500 and 400. Rust returned 200 and 500. The configured renderers have different capabilities. The historical case names include “no browser” even though rendering was available. |
| Localhost, unresolvable URL | 2 | Firecrawl returned 200 for both. Rust rejected the local destination with 400 and reported the unresolved site with 500. Keep destination checks enabled. |
| PDF URL, PDF upload, table PDF, uppercase extension | 4 | Both returned 200 with different Markdown structure. |
| DOCX URL and upload | 2 | Both returned 200 with different HTML serialization. |
| Queue status | 1 | The most recent success timestamp differed between independent queues. |

The [21 existing](../scripts/parity/upgrade.py) and [22 additional checks](../scripts/parity/extensions.py) all passed on Rust in both comparisons. Running the latter Rust-specific assertions against the audited Firecrawl stack yielded 14/22. PDF retry, network capture, frame content, modal handling and action checks accounted for the differences. Several assertions share a request. These are implementation checks, not a neutral accuracy score.

## Sustained traffic

The **earlier** Firecrawl digest was used for this run. Each stack had a dedicated API container and a separate load generator, each with four vCPUs. Both generators admitted requests for 1,800 seconds at 64 clients per stack with no retries. Checks included content markers and four distinct token-matched search results. The search provider and origins were controlled.

| Metric | RustCrawl | Earlier Firecrawl |
| --- | ---: | ---: |
| Valid / attempted | 1,285,836 / 1,285,836 | 388,480 / 388,480 |
| Valid/s | 714.20 | 215.80 |
| p50 / p95 / p99 | 66 / 246 / 413 ms | 286 / 488 / 650 ms |
| Browser attempts | 25,718 | 7,770 |
| Search attempts | 77,154 | 23,310 |

The valid throughput ratio was **3.31×**. The request totals accumulated over 30 minutes. [Prior overload failures](LOAD-TEST.md) remain relevant. No 100,000-in-flight or 10-million-request capacity claim follows from this test.

## Additional checks and remaining work

The [runtime CI run](https://github.com/AkhtarXx/RustCrawl/actions/runs/50738959787) passed the test and Docker jobs. The Windows workspace ran 737 passing tests and six environment-dependent skips. Five of the skipped tests passed separately with Chrome, two Redis worker limiters and live RustXNG. CI exercised the isolated Poppler fallback on Linux. An isolated Redis run passed 14 integration tests.

The [Windows checks](benchmarks/windows-2026-12-21-0121149.json) include 11/11 [stub provider assertions](../scripts/parity/provider_contracts.py) for search dates, null handling and model timeouts. The separate RustXNG check passed 17/17. Provider availability can vary. On the first live scrape pass, four of five tasks passed. The arXiv PDF exceeded the 35-second client deadline. A retry returned all four markers and 15 pages in 11.50 seconds. A direct download took 7.12 seconds. Serving those bytes locally passed both with and without the PDF suffix. The original timeout cause is unresolved.

The [file inventory](PORTING.md) lists 71 partial and 14 missing paths. The main migration risks include queue interoperability, hosted hooks, document formatting and browser errors. Image classification is heuristic. The model fixture checks the response contract only. A contribution should describe its tested scope and include a regression case for each proposed change.

## Recalculate

From the repository root, run the following checks on the published records. The second command requires a local upstream Git repository containing the audited revision.

```sh
python scripts/audit/verify_release.py --build 0121149
python scripts/audit/upstream_inventory.py ../firecrawl-original --check
```

To rerun the workload, follow the [fixture instructions](RELEASE-2026-12-21.md#reproduce) with the corresponding image digest above. The [CI workflow](../.github/workflows/ci.yml) shows the isolated API, browser and provider setup. Do not enable access to local test targets in a public deployment.
