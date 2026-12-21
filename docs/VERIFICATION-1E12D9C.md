# Scrape performance and compatibility, 21 December 2026

[RustCrawl 1e12d9c](https://github.com/AkhtarXx/RustCrawl/commit/1e12d9c10980ce5b53d77fd44c9c813b7700b719) completed two 100,000-request bursts per stack with confirmed client overlap. It also completed two unheld bursts per stack. Both implementations returned the expected content in every burst. These results describe a private, controlled workload. The evidence does not establish sustained capacity at 100,000 clients, public ingress capacity or complete API compatibility.

[Per-runner timing and outcomes](benchmarks/cloudflare-2026-12-21-1e12d9c-9d4422d-burst.json) · [Compatibility and workflow results](benchmarks/cloudflare-2026-12-21-1e12d9c-9d4422d-release.json) · [511 individual extraction scores](benchmarks/cloudflare-2026-12-21-1e12d9c-9d4422d-wcxb.json)

## Reference builds

The original API used the Linux amd64 image tagged `sha-9d4422dcd4fd-linux-amd64`. Its digest matched the amd64 entry of `latest` at the start of the test. The next [upstream commit](https://github.com/firecrawl/firecrawl/commit/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab) touched only `.github/workflows/scrape-evals.yml`. Both revisions have the same Git tree for `apps`, `83f29ed3d832cd26aefed90191bc0e8908fe5f8e`. The [file inventory](PORTING.md) uses the newer revision.

The reports identify the API and Playwright images by digest and include the Rust Git revision, source archive checksum and checksums of the API, worker and browser binaries. One Linux release build ran on all ten replicas. The optional offline NuQ helpers added after this build were excluded from the runtime and from the benchmark. All measurements here used Redis for RustCrawl.

## 100,000 requests per trial

Each of ten Cloudflare standard-4 containers ran both self-hosted stacks, a private [fixture](../scripts/parity/loopback_origin.py) and a [separate Python generator process](../scripts/parity/loopback_burst.py). Each generator and API shared a four-vCPU host. Only one stack received load at a time. Both stacks used preconnected HTTP/1.1 over loopback with one request per connection. The timer starts with payload writes, excluding connection creation, and ends after response validation. Latency includes client scheduling and validation. The generators made no retries.

Each trial used 64,000 HTML pages, 20,000 tables, 15,000 responses with an additional 175 ms delay and 1,000 large pages with 5,000 paragraphs. A response counted only with HTTP 200, a true success flag, metadata status 200, its unique token and expected Markdown. Tables also had to contain the sensor and its count. The large document had to include its end marker. The workload used fast-mode scrape requests. Search, browser rendering and OCR were outside the 100k tests.

| Trial | Stack | Peak pending | Valid | Seconds | p99 |
| --- | --- | ---: | ---: | ---: | ---: |
| Unheld 1 | RustCrawl | 97,651 | 100,000 | 5.388 | 4.646 s |
| Unheld 1 | Firecrawl | 100,000 | 100,000 | 37.102 | 33.487 s |
| Unheld 2 | Firecrawl | 100,000 | 100,000 | 35.280 | 34.050 s |
| Unheld 2 | RustCrawl | 96,112 | 100,000 | 5.428 | 4.565 s |
| Held 1 | Firecrawl | 100,000 | 100,000 | 34.003 | 31.166 s |
| Held 1 | RustCrawl | 100,000 | 100,000 | 9.652 | 8.758 s |
| Held 2 | RustCrawl | 100,000 | 100,000 | 9.724 | 8.800 s |
| Held 2 | Firecrawl | 100,000 | 100,000 | 33.634 | 31.378 s |

**Unheld trials** allowed the fixture to answer immediately, subject to the workload delays. Across the pair RustCrawl delivered 18,491.12 valid responses/s and Firecrawl delivered 2,763.12/s, a 6.69× ratio. RustCrawl finished some requests before all clients had submitted. Pooled p99 was 4.629 s and 34.040 s respectively.

**Held trials** delayed the first wave until 4.5 s after the scheduled launch. Each generator checked for established TCP connections with zero output backlog, no unacknowledged segments and no response buffered in its reader. The checks covered all 100,000 requests in each trial. The interval between last write and first completion was 4.130 s and 4.117 s for RustCrawl, and 21.149 s and 21.365 s for Firecrawl. With the delay included, valid throughput was 10,322.05/s and 2,956.96/s respectively, a 3.49× ratio. Pooled p99 was 8.768 s and 31.355 s. The tests used different launch orders. The held fixture changes arrival patterns and cannot serve as a baseline for ordinary latency.

The verifier combines timestamped write and completion histograms across replicas, rounding writes up and completions down to whole milliseconds. Measurements depend on host clock alignment. TCP acknowledgement confirms delivery to the local TCP stack. A client can be pending while the request is waiting in an OS buffer, the API admission queue or a worker. RustCrawl ran with 256 active slots and 10,000 queued slots per replica, a 60 s queue deadline and 32,768 listen backlog. At most 2,560 requests could occupy active API slots across ten replicas. Default admission settings differ.

All 800,000 responses across the eight large trials passed, with zero HTTP errors, drops or validation failures. All ten health checks returned 200 before and after every trial. Each stack separately passed a 10,000-request pilot. The earlier [edge and remote generator failures](LOAD-TEST.md#independent-cloudflare-generators) remain relevant to public deployments. This setup bypassed the public edge, TLS, HTTP/2 and remote network. Two repetitions cannot estimate a production error rate.

## Compatibility

The unchanged [74-case replay](../scripts/parity/replay_74.py) matched 65/74 on the normal Rust renderer, up from 63/74 in the [prior run](VERIFICATION-0121149.md). Both DOCX cases now match and no matching case regressed. A second run with `RUSTCRAWL_PDF_OUTPUT=source` and the original Playwright microservice matched 71/74. This second profile changes two settings at once. Its results apply only to that combination.

| Previously different case | Normal Rust profile | Source PDF and shared Playwright |
| --- | --- | --- |
| DOCX URL and DOCX upload | Both match after the HTML serialization change | Both match |
| PDF URL, PDF upload and uppercase extension | Rich Markdown differs | All three match |
| PDF with grouped table headers | Formatting differs | The first two headers read “Sales Region” instead of “Region Sales” |
| Screenshot | Rust returned 200, upstream 500 | Match |
| Browser actions | Rust returned 500, upstream 400 | Match |
| Unresolvable host | Rust reported a site error with 500, upstream returned a synthetic “Not Found” page with 200 | Match |
| Localhost | Rust rejected the target with 400, upstream returned “Connection Refused” as a 200 document | Same difference |
| Queue status | Two valid UTC timestamps from independent queues differed | Same difference |

The comparison counts the timestamp difference in both profiles. Keeping the destination check avoids weakening request validation. A matching error response or synthetic page does not establish that a scrape retrieved useful content.

## Quality and smaller workloads

Both stacks matched all 511 per-page WCXB status and scoring records. Both returned nonempty text on 506 pages and achieved macro F1 **0.853320** against archived reference text. The [scorer](../scripts/parity/wcxb.py) measures word overlap. It does not verify layout, reading order or visual fidelity. Each stack passed 28/29 strict tasks, with HTTP 500 on the empty response. Both passed 24/24 browser assertions, 32/32 batch documents, 48/48 crawl documents and all expected sitemap links. The Rust-only regression and extension suites passed 21/21 and 22/22.

Four alternating 48-client [complex trials](../scripts/parity/repeat.py) tested Unicode, nested HTML, large lists, plain text, Markdown, gzip and delay. Each service returned 576/576 valid responses. RustCrawl completed the trials in 14.635 s at 39.36 valid/s, with a median trial p95 of 1.683 s. Firecrawl took 31.054 s at 18.55 valid/s, with a median trial p95 of 5.318 s. The throughput ratio was 2.12×.

## Verification

Run the following from the repository root. The first command recomputes the tables from checked-in reports. The second verifies the ledger against the pinned Firecrawl checkout.

```sh
python scripts/audit/verify_burst.py
python scripts/audit/upstream_inventory.py ../firecrawl-original --check
```

For an isolated rerun use ten synchronized Linux hosts with a 65,536 file descriptor limit. Start the API replicas on loopback ports 13092 (RustCrawl) and 13004 (Firecrawl) and run `python3 scripts/parity/loopback_origin.py` with aiohttp installed on each. Use isolated test settings that permit the local fixture. Keep these settings off public servers. Give all ten generator processes a common Unix launch time in milliseconds at least 25 seconds ahead and a unique index from 0 to 9.

```sh
python3 scripts/parity/loopback_burst.py held-rust "$REPLICA_INDEX" "$START_MS"
```

Switch between `pilot`, `natural`, `held`, `natural2` and `held2` and between the `-rust` and `-original` suffixes. Collect each host's stage JSON separately. The `summarize` function in [verify_burst.py](../scripts/audit/verify_burst.py) takes ten records for the same stage. Histograms are zlib-compressed JSON pairs encoded as Base64. The trial JSON preserves the timing bins without hostnames or credentials.
