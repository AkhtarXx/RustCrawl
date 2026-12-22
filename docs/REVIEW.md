# Review RustCrawl

RustCrawl is an AGPL-3.0-only port of Firecrawl’s self-hosted server and services. It preserves the v2 API shape where the implemented behavior matches the upstream contract. The [source audit](UPSTREAM-REVIEW.md) covers Firecrawl `2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab`. The paired benchmark uses a source-tagged image with the same application tree. The 30-minute run uses the previous pinned API image. The [upstream attribution](../NOTICE.md) identifies the native Rust code carried over from Firecrawl and the separate RustXNG dependency.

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
| What was ported? | The file ledger covers all 1,599 tracked upstream entries. Among 226 in-scope API source files, 205 have a Rust implementation or replacement and 21 remain partial. [File coverage and source map](PORTING.md) |
| How close is the API contract? | 65/74 normalized matches on the normal Rust profile. The source PDF and shared Playwright profile matched 71/74. [Case breakdown](VERIFICATION-1E12D9C.md#compatibility) |
| What does the speed comparison cover? | Two 100k bursts per profile and four alternating 48-client trials. The 48-client workload returned 576/576 valid responses per stack with 2.12× the throughput on RustCrawl. [Results](VERIFICATION-1E12D9C.md) |
| How did extraction score? | Both stacks achieved 0.8533 macro F1 on 511 archived pages. These scores cover extracted HTML text. [Protocol and limits](EVALUATION.md) |
| What affects migration? | Job state uses BullMQ on Redis by default, with an optional FoundationDB NuQ backend. Hosted image storage, cross-origin browser frames and a few PDF/validation details remain different. Live search availability depends on the providers. [Review of 38 changes](UPSTREAM-REVIEW.md) |
| Is 100,000 in flight supported? | Verified twice per stack on ten private hosts with a 4.5 s initial hold. The count includes queues. Public ingress and sustained capacity remain open. [Details](VERIFICATION-1E12D9C.md#100000-requests-per-trial) |

The [configuration reference](CONFIGURATION.md) covers API admission, renderer limits and backend selection. [Recovery tests](BENCHMARKS.md#recovery-and-replica-tests) document earlier two-worker failover exercises.
