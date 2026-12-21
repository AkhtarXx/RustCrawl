# Review RustCrawl

RustCrawl is an AGPL-3.0-only port of Firecrawl’s self-hosted server and services. It preserves the v2 API shape where the implemented behavior matches the upstream contract. The [source audit](UPSTREAM-REVIEW.md) covers Firecrawl `9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0`. The paired benchmark uses the matching source-tagged API image. The 30-minute run uses the previous pinned API image. The [upstream attribution](../NOTICE.md) identifies the native Rust code carried over from Firecrawl and the separate RustXNG dependency.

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
| What was ported? | The file ledger covers all 1,599 tracked upstream entries. Among 226 in-scope API source files, 141 have a Rust implementation or replacement, 71 are partial, and 14 have a known gap. [File coverage and source map](PORTING.md) |
| How close is the API contract? | The release matched 63/74 normalized cases, up from 60/74 against the previous image. Four HTTP statuses, six document outputs and one timestamp differ. Both stacks failed the empty-body fixture. [Case breakdown](VERIFICATION-0121149.md#compatibility) |
| What does the speed comparison cover? | At 48 clients, four alternating trials produced 576/576 valid responses per stack. RustCrawl delivered 2.04 times the valid throughput of the reviewed image. [Paired runs and separate sustained test](VERIFICATION-0121149.md) |
| How did extraction score? | Both stacks achieved 0.8533 macro F1 on 511 archived pages. These scores cover extracted HTML text. [Protocol and limits](EVALUATION.md) |
| What affects migration? | Job state uses BullMQ on Redis. NuQ, provider hooks, hosted image storage and some PDF and browser behavior differ. Live search availability depends on the providers. [Review of 38 changes](UPSTREAM-REVIEW.md) |
| Is 100,000 in flight supported? | The earlier [overload tests](LOAD-TEST.md#paced-http2-arrivals) recorded large failure counts near this level. This release has no verified capacity at that concurrency. |

The [configuration reference](CONFIGURATION.md) covers API admission, renderer limits and backend selection. [Recovery tests](BENCHMARKS.md#recovery-and-replica-tests) document earlier two-worker failover exercises.
