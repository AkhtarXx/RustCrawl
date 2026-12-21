# Review RustCrawl

RustCrawl is an AGPL-3.0-only port of Firecrawl’s self-hosted server and services. It preserves the v2 API shape where the implemented behavior matches the upstream contract. The [source audit](UPSTREAM-REVIEW.md) covers Firecrawl `9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0`. Runtime benchmarks use a separately pinned image. The [upstream attribution](../NOTICE.md) identifies the native Rust code carried over from Firecrawl and the separate RustXNG dependency.

## Run the stack

From a fresh checkout with Docker Compose v2 and BuildKit, start the stack and confirm readiness.

```sh
cp .env.example .env
docker compose up -d --build --wait
curl -fsS http://127.0.0.1:13092/health/readiness
curl -fsS http://127.0.0.1:13092/v2/scrape \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com","formats":["markdown"]}'
docker compose down
```

The API is published on loopback by default. The [CI workflow](../.github/workflows/ci.yml) builds the API and browser images, checks Redis interruption and recovery, and starts the full stack with search and OCR enabled.

## Evidence and open gaps

| Review question | Evidence |
| --- | --- |
| What was ported? | The file ledger covers all 1,599 tracked upstream entries. Among 226 in-scope API source files, 141 have a Rust implementation or replacement, 64 are partial, and 21 have a known gap. [File coverage and source map](PORTING.md) |
| How close is the API contract? | The previous Linux release replay reproduced 47 of 74 normalized matches. The other 27 comprise five HTTP status differences, eleven HTTP 400 wording differences, and eleven differences in content or metadata. Both stacks passed all 144 complex fixture checks at 48 clients. [Accuracy and parity results](BENCHMARKS.md#compatibility) |
| What does the speed comparison cover? | With ten API replicas and ten independent generators, RustCrawl validated all 100,000 responses at a paced peak of 35,999 in flight. At the 100,000 dispatch cap, both reached more than 99,000 in flight and failed most of 200,000 attempts. The report includes p99, failure counts, and readiness by tier. [HTTP/2 capacity results](LOAD-TEST.md#paced-http2-arrivals) |
| How did extraction and sustained load score? | On 511 held-out WCXB pages, both stacks scored 0.8533 macro F1. In the 30-minute mixed soak, both validated every response and RustCrawl sustained 4.87× the valid throughput. [Archived-page evaluation](EVALUATION.md#held-out-wcxb-results) · [Mixed soak](LOAD-TEST.md#30-minute-mixed-soak) |
| What affects deployment or migration? | The port uses Redis-backed jobs in place of NuQ. The upstream provider extension points and truncated PDF handoff have gaps. Two controlled Redis Sentinel failovers recovered all test documents through a stable primary endpoint. [Behavior by module](PORTING.md#module-boundaries) · [Recovery evidence](BENCHMARKS.md#recovery-and-replica-tests) |

The [evaluation protocol](EVALUATION.md) describes the fixtures, scoring, and limits of the comparisons. Use the [configuration reference](CONFIGURATION.md) for API admission, renderer limits, and backend selection.
