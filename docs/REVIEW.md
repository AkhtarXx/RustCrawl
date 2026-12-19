# Review RustCrawl

RustCrawl is an AGPL-3.0-only port of Firecrawl’s self-hosted server and services. It preserves the v2 API shape where the implemented behavior matches the upstream contract. The reference implementation is pinned to Firecrawl `182a014c39a5d240762404e0072726900a31ba31`. The [upstream attribution](../NOTICE.md) identifies the native Rust code carried over from Firecrawl and the separate RustXNG dependency.

## Run the stack

From a fresh checkout with Docker Compose v2 and BuildKit, start the stack and confirm readiness.

```sh
cp .env.example .env
docker compose up -d --build --wait
curl -fsS http://127.0.0.1:3002/health/readiness
curl -fsS http://127.0.0.1:3002/v2/scrape \
  -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com","formats":["markdown"]}'
docker compose down
```

The API is published on loopback by default. The [CI workflow](../.github/workflows/ci.yml) builds the API and browser images, checks Redis interruption and recovery, and starts the full stack with search and OCR enabled.

## Evidence and open gaps

| Review question | Evidence |
| --- | --- |
| What was ported? | The file ledger covers all 1,573 tracked upstream entries. Among 215 in-scope API source files, 148 have a Rust implementation or replacement, 50 are partial, and 17 have a known gap. [File coverage and source map](PORTING.md) |
| How close is the API contract? | The historical replay has 47 of 74 normalized matches. The other 27 comprise five HTTP status differences, eleven HTTP 400 wording differences, and eleven differences in content or metadata. [Accuracy and parity results](BENCHMARKS.md) |
| What does the speed comparison cover? | With ten API replicas and ten independent generators, RustCrawl validated 100,000 of 100,000 requests at 20,000 measured in flight. Firecrawl validated 72,496 at the same tier. Both fell short of 100,000 measured in flight. The report includes p99, failure counts, and readiness by tier. [HTTP/2 capacity results](LOAD-TEST.md#measuring-http2-requests-in-flight) |
| What affects deployment or migration? | The port uses Redis-backed jobs in place of NuQ. The upstream provider extension points and truncated PDF handoff have gaps. Replicated Redis failover remains unverified. [Behavior by module](PORTING.md#module-boundaries) |

The [evaluation protocol](EVALUATION.md) describes the fixtures, scoring, and limits of the comparisons. Use the [configuration reference](CONFIGURATION.md) for API admission, renderer limits, and backend selection.
