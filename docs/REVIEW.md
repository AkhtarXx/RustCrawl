# Review RustCrawl

RustCrawl is an AGPL-3.0-only port of Firecrawl’s self-hosted server and services. It preserves the v2 API shape where the implemented behavior matches the upstream contract. The [source audit](UPSTREAM-REVIEW.md) covers Firecrawl `2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab`. The [candidate report](VERIFICATION-DE55093.md) records the separate image digest used for paired runtime tests. The [upstream attribution](../NOTICE.md) identifies the native Rust code carried over from Firecrawl and the separate RustXNG dependency.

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
| What was ported? | The file ledger covers all 1,599 tracked upstream entries. Among 226 in-scope API source files, all 226 have a Rust implementation or replacement (170 reimplementations, 56 replacements). [File coverage and source map](PORTING.md) |
| How close is the API contract? | `de55093` matched 65/74 cases with the normal Rust renderer and 72/74 with source-order PDFs and shared Playwright. Localhost status and queue timestamps differ in the shared profile. [Case breakdown](VERIFICATION-DE55093.md#api-and-extraction-quality) |
| What does the speed comparison cover? | `de55093` delivered 3.96× valid throughput in a paired 100k burst and 2.03× median valid throughput across four alternating 48-client complex-page trials. The workloads used private fixtures. [Results](VERIFICATION-DE55093.md) |
| How did extraction score? | Both stacks passed 28/29 strict candidate checks. An earlier runtime reached 0.8533 macro F1 on 511 archived HTML pages for both stacks. [Protocol and limits](EVALUATION.md) |
| What affects migration? | Job state uses BullMQ on Redis by default, with an optional FoundationDB NuQ backend. Hosted image storage and a few PDF/validation details remain different; cross-origin/OOPIF frames and built-in Chrome PDF handoff are implemented and live-tested. Live search availability depends on the providers. [Review of 38 changes](UPSTREAM-REVIEW.md) |
| Is 100,000 in flight supported? | One candidate trial per stack confirmed 100,000 in flight and 100,000 valid responses. The ten generator processes shared hosts with the APIs. The count includes queues. Public ingress and sustained capacity remain open. [Details](VERIFICATION-DE55093.md#100000-concurrent-requests) |

The [configuration reference](CONFIGURATION.md) covers API admission, renderer limits and backend selection. [Recovery tests](BENCHMARKS.md#recovery-and-replica-tests) document earlier two-worker failover exercises.
