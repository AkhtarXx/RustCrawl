# RustCrawl verification for `de55093`

The candidate source was `de5509362ff16fcf036a4ec775b1aaebc159cc7e`. The paired reference was self-hosted Firecrawl pinned by the image digest `ghcr.io/firecrawl/firecrawl@sha256:2c4391853529d581af5f961d492353c755ba5b1d78b3aa994480cbb42c595f4f`. Both used isolated local fixture traffic. The image digest for this run differs from the [December 21 benchmark](VERIFICATION-1E12D9C.md).

## 100,000 concurrent requests

Ten private Cloudflare replicas ran the same pinned stacks in sequence. All ten Rust replicas matched the recorded release digests. One generator process per host used loopback to the API, with 10,000 requests per host and a 4.5-second first-wave hold. Both stacks passed a 10,000-request pilot before their 100,000-request burst.

| Metric | RustCrawl | Firecrawl |
| --- | ---: | ---: |
| TCP-confirmed concurrent requests | 100,000 | 100,000 |
| Valid responses | 100,000 | 100,000 |
| HTTP errors and connection failures | 0 | 0 |
| Valid responses/s | 9,975.06 | 2,518.32 |
| p99 latency | 9.321 s | 38.624 s |
| Wall time | 10.025 s | 39.709 s |
| Window with all 100,000 requests pending | 4.092 s | 26.074 s |

Throughput includes the first-wave hold. Response validation checked markers for 64,000 HTML pages, 20,000 table pages, 15,000 delayed pages and 1,000 large documents per stack. RustCrawl used 256 active API slots per replica. Both stacks were healthy before and after the burst on all ten replicas. Public TLS and HTTP/2 ingress, generators on separate hosts, sustained capacity, and browser and search workloads at 100k remain unverified. [Per-replica inputs and histograms](benchmarks/cloudflare-de55093-burst.json) · [Aggregation code](../scripts/audit/verify_burst.py)

Recompute the burst results from the repository root.

```sh
python -c "import json, sys; sys.path.insert(0, 'scripts/audit'); from verify_burst import summarize; print(json.dumps({stage: summarize(rows) for stage, rows in json.load(open('docs/benchmarks/cloudflare-de55093-burst.json')).items()}, indent=2))"
```

## API and extraction quality

The same Cloudflare release matched **65/74** normalized responses with the normal Rust renderer and **72/74** with source-order PDF output and the shared upstream Playwright service. A separate Linux development build reproduced the 72/74 result. [Release digests, replay rows and trial timings](benchmarks/cloudflare-de55093-release.json)

| Difference | Normal renderer | Source-PDF and shared Playwright |
| --- | --- | --- |
| Screenshot and actions error handling | Screenshot returned 200 versus reference 500. Actions returned 500 versus reference 400. | Matched |
| PDF URL, basic PDF upload, table PDF upload and uppercase `.PDF` upload | HTTP 200 on both stacks with Markdown differences | Matched |
| Unresolvable target | HTTP 200 on both stacks with differing Markdown, metadata and warnings | Matched |
| `localhost` target | RustCrawl returned 400 and Firecrawl returned 200 | Same difference |
| Queue status | `mostRecentSuccess` timestamp differed | Same difference |

On the Cloudflare release, both stacks passed **28/29** strict scrape checks, **24/24** browser assertions and the sitemap, crawl and batch workflows. Both returned HTTP 500 for the zero-byte fixture, which the strict suite expected to succeed. Across four additional alternating 48-client runs both validated **576/576** responses. Median valid throughput was **38.41/s** for RustCrawl and **18.91/s** for Firecrawl (**2.03×**). The Rust-only upgrade and extension suites passed **21/21** and **22/22**, respectively.

## Worker and storage checks

- Strict Clippy passed with `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- The Windows workspace run with `cargo test --workspace --locked --no-fail-fast -j 2` completed with **1,243 passed, zero failures and 17 ignored**. The ignored cases include dependency-specific Chrome, Poppler, Redis and live search tests and subprocess entry points.
- The native Linux FoundationDB run passed **7/7** end-to-end checks covering readiness, queue counters, and worker completion through scrape, crawl and batch. It recorded six claims and six completions with zero finish failures.
- The Windows API build generated a presigned PUT for a test object in Cloudflare R2. The upload succeeded, `/v2/parse` returned the expected marker, the object was deleted, and a parse replay was rejected.
- Worker service wiring dispatches custom webhooks, uses the custom team concurrency resolver when configured, and records committed scrape outcomes in a custom job store. Per-request queue backend selection and service LLM providers for queued scrapes and uploads remain open.

Source inventory and compatibility measure different things. The inventory verifies the mapped upstream paths. The replay records observable differences that still matter to clients. See [remaining gaps](REMAINING-GAPS.md) and the [paired replay harness](../scripts/parity/replay_74.py).
