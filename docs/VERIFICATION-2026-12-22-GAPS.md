# Gap-closure verification, 22 December 2026

Baseline: `fead3eb` (`Bound and preserve transported queue failures`). Integrated
result: `842d08f` plus the review-hardening follow-up on `main` (11 workstream
branches merged, integration fixes and expert-review fixes). Source inventory
remains pinned to Firecrawl `2d4c814`. The previous ledger had 3 missing and 76
partial rows in `apps/api/src`; the updated [file ledger](upstream-file-ledger.csv)
records **149 reimplementations, 56 replacements, 21 partial files and 0 gap
rows** (205/226 implemented or replaced). [Remaining work ledger](REMAINING-GAPS.md)

## Workstreams and scope

Eleven independent git worktrees branched from `fead3eb` covered all 79 open
rows: `fdb-core` (7), `fdb-runtime` (3), `scrape-pipeline` (10),
`scrape-structured` (7), `pdf-browser` (7), `llm` (8), `search` (9),
`service-registry` (16), `server-contracts` (7), `upload-contracts` (1) and
`metrics` (4). Each worktree wrote a report under `worktrees/reports/` with
per-row status, files, commands and caveats.

## Integration verification

- `cargo test --workspace --locked --no-fail-fast -j2`: **1,101 passed, 0
  failed, 13 ignored** (exit 0) before the review-hardening follow-up.
- `cargo fmt --all -- --check`: clean at integration commit `842d08f`.
- `python scripts/audit/upstream_inventory.py ../firecrawl-original --check`:
  `Verified 1599 tracked entries at 2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab`.
- Live disposable-FoundationDB probe on the merged tree
  (`scripts/audit/probe_nuq_fdb.py --with-original`, diagnostic image rebuilt
  from the merged tree, exit 0):
  - readiness offline/pause/recovery **4/4**
  - diagnostics and standalone lifecycle **32/32**
  - group creation, reads and cancellation **6/6**
  - ops admission, limit lowering, key gate and conflict retry **12/12**
  - external result handling **3/3**
  - grouped enqueue, claims, counters, completion and cancel sweep **20/20**
  - sweeper leases, max stalls, delayed, backlog and retention **16/16**
  - external slots acquire, renew, expiry sweep and pending promotion **10/10**
  - pinned Firecrawl ↔ Rust interoperability **2/2** in each of standalone
    queue, group metadata, grouped queue and external slot directions.
- Earlier workstream evidence is preserved in the workstream reports: FDB
  portable tests 8/8, NuQ wire/slot tests 39+1, LLM 146 unit + 4 public scrape
  paths, scrape 191 unit + 10 pipeline-gap + 4 LLM-path integration tests,
  search 113 unit + 14 integration tests, server 177 tests, hosted upload 30
  parse tests + 2 Redis-backed integration tests, metrics Redis-backed
  worker/server endpoint tests.

Ignored tests (13): local Chrome browser tests (3, including two new live
frame/screenshot tests), Poppler fallback (1), live RustXNG (3), Redis-backed
integration/lease/reconciler/upload/metrics tests (5), and an internal child
helper (1).

## Integration fixes made while merging

- Resolved `transformers.rs` conflicts by keeping structured contact/parse
  derivation and lifecycle hooks together; switched `markdownSource` and
  `partial`/`timedOutFormats` to the typed `DocumentMetadata` fields added by
  the server-contracts workstream and updated the affected assertions.
- Made stalled/failed `scrape.html.clean` transform hooks fall back to the
  original plan instead of failing the scrape.
- Worked around rustc's higher-ranked `Send` auto-trait leak (`rust#89976`)
  exposed by the merged worker/metrics/FDB call graph: worker entry points and
  scrape-job helpers take owned values (`Arc<WorkerState>`, owned job data and
  `Arc<dyn JobDelay>`), `CrawlState` async methods return boxed `Send` futures,
  `finish_with_winner` is boxed, and the image uploader stream uses an owned
  snapshot. Behavior is unchanged and the full workspace suite passes.
- Fixed integration drift: `InternalOptions` fields in the worker, async
  priority context in the FDB enqueue path, `SearchKind::Papers` handling in
  the service search registry, `SearchQuery` test initializers, and the
  BullMQ job accessor used by worker metric tests.

## Independent expert review and follow-up fixes

Three read-only review agents (claims audit, architecture, security/ops)
reviewed the integrated tree. Reports:
`worktrees/reports/review-claims.md`, `review-architecture.md`,
`review-security-ops.md`.

### Fixed in the follow-up commit

- **Admin route mount (architecture blocker):** the service-registry merge
  conflict had registered admin routes as `/admin/ops/...` inside a router
  nested under `/admin`, producing `/admin/admin/ops/*`; the inner paths are
  back to `/ops/...` so documented `/admin/ops/*` endpoints resolve again.
- **Contributed route auth (security blocker for extensions):** core API/admin
  auth is now enforced on contributed routes under `/v2` and `/admin` even when
  they shadow core routes (excluding the signed `PUT /v2/parse/upload/{id}`).
- **HTTP metric cardinality:** raw HTTP method labels are normalized to a fixed
  allowlist (`GET/POST/PUT/DELETE/PATCH/HEAD/OPTIONS/other`).
- **Direct upload DoS:** `PUT /v2/parse/upload/{uploadId}` verifies the signed
  `uploadRef`, driver and team before reading the request body.
- **Contact extraction DoS:** email scanning rejects `@` without a local-part
  predecessor (linear on pathological runs) and visible-text DOM traversal is
  iterative instead of recursive.
- **PDF fallback bounds:** lopdf fallback holds a 2-permit semaphore for the
  lifetime of the blocking task, including after a caller timeout.
- **Image enrichment blocking work:** dimension/fingerprint analysis runs in
  `spawn_blocking` with deadline checks between images.
- **FDB worker bugs:** the `crawl_finished` loop now renews its own queue lease
  (not the scrape queue), FDB dispatch records `job_duration_seconds`, and the
  terminal observer runs only after the terminal outcome is committed
  (`Ok(true)`), preventing Redis marker mutation for an uncommitted lease.
- **Image enrichment policy:** production enrichment now respects
  `lockdown`/`agentIndexOnly` (disabling network fetches and enabling ZDR
  policy) and keeps `imageDetails` for `detailed: false` with non-empty
  `enrich`, matching upstream coercion.
- **Search metrics:** papers results now count as `served` in provider outcomes.
- **Ledger honesty:** the 14 `service/*` rows, request-context rows and
  `search/scrape.ts` were downgraded to `partial` because core `/v2/*`
  controllers still bypass the service registries/hooks/request translation and
  `/v2/search` uses default scrape retention.

### Remaining review findings (documented, not fixed in this pass)

- `PROXY_SERVER` still delegates destination DNS resolution to the upstream
  proxy (pre-existing SSRF/DNS-rebinding caveat); local pre-resolution for proxy
  paths needs a follow-up.
- Minor hardening items: error-body >1 MB preservation in `request_timing`,
  redacted `Debug` for `LlmClient`/`LlmModel`/`UploadTarget`/`ParseUpload`,
  LLM/sidecar response body caps and error-text sanitization, worker/reconciler
  metrics endpoint binding/auth, FDB graceful-shutdown delayed sleep, S3
  plaintext-endpoint/bucket validation, service env/stop-hook lifecycle in
  `serve()`, and remaining `.env.example`/configuration variable docs.
- Service registry core-controller wiring, request-context propagation into
  core controllers/workers, FDB live native HTTP E2E, batch FDB group records,
  hosted R2/S3 live verification, Poppler/Tesseract local verification,
  tiktoken parity and the four original partial rows remain open.

## Remaining open rows (21 partial)

Four original partial rows plus 16 service-registry/request-context rows and
`search/scrape.ts` remain open and are documented in
[REMAINING-GAPS.md](REMAINING-GAPS.md).
