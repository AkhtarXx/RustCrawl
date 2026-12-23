# Gap-closure verification, 22–23 December 2026

Baseline: `fead3eb` (`Bound and preserve transported queue failures`). The
integrated `main` branch contains two parallel gap-closure passes, integration
fixes and expert-review hardening. Source inventory remains pinned to Firecrawl
`2d4c814`. The previous ledger had 3 missing and 76 partial rows in
`apps/api/src`; the updated [file ledger](upstream-file-ledger.csv) records
**167 reimplementations, 56 replacements, 3 partial files and 0 gap rows**
(223/226 implemented or replaced). [Remaining work ledger](REMAINING-GAPS.md)

## Workstreams and scope

Phase 1 (11 worktrees from `fead3eb`): `fdb-core` (7 rows), `fdb-runtime` (3),
`scrape-pipeline` (10), `scrape-structured` (7), `pdf-browser` (7), `llm` (8),
`search` (9), `service-registry` (16), `server-contracts` (7),
`upload-contracts` (1), `metrics` (4).

Phase 2 (12 worktrees from `c600863`): `svc-scrape`, `svc-context`,
`svc-search-llm`, `validation-types`, `pdf-browser2`, `fdb-e2e`,
`fdb-atomicity`, `ssrf-proxy`, `security-misc`, `zdr-plumbing`, `scrape-misc`,
`verify-docs`. Each worktree wrote a report under `worktrees/reports/` with
per-row status, files, commands and caveats.

## Verification

- `cargo test --workspace --locked --no-fail-fast -j2`: **1,192 passed, 0
  failed, 13 ignored** (exit 0) on the final integrated tree. (Phase-1 run:
  1,101 passed; phase-2 pre-stack-fix run: 1,188 passed with
  `service_core_wiring` debug-test threads overflowing the default 2 MiB stack.)
  `.cargo/config.toml` now sets `RUST_MIN_STACK=16777216` for cargo-run test
  binaries; `service_core_wiring` passes 4/4 without an explicit environment
  override.
- `cargo fmt --all -- --check`: clean.
- `python scripts/audit/upstream_inventory.py ../firecrawl-original --check`:
  `Verified 1599 tracked entries at 2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab`.
- Live disposable-FoundationDB probe on the merged phase-1 tree
  (`scripts/audit/probe_nuq_fdb.py --with-original`, exit 0): readiness
  offline/pause/recovery 4/4, diagnostics and standalone lifecycle 32/32,
  groups 6/6, ops admission/lowering/key gate/conflict 12/12, external results
  3/3, grouped enqueue/claims/counters/completion/cancel 20/20, sweeper 16/16,
  external slots 10/10, and pinned Firecrawl ↔ Rust interoperability 2/2 in
  each of standalone, group metadata, grouped queue and external slot
  directions.
- Live native FoundationDB E2E (`scripts/audit/fdb_e2e.py`, Linux amd64
  `firecrawl-api` + `firecrawl-worker` built with `fdb-native` against
  disposable FDB 7.3.69 + Redis): **7/7 steps passed** on the final merged tree
  after fixing native-feature merge drift (duplicate `enqueue_job_if_absent`
  and `add_jobs_atomic` return/type), adding `WORKER_OPS_HOST=0.0.0.0` for the
  containerized worker ops endpoint, and giving the API/worker/reconciler
  binaries a 16 MiB Tokio thread stack (debug async futures overflowed the
  default 2 MiB stack on `/v2/scrape`). Steps: health/readiness, duplicate
  enqueue contract, direct `/v2/scrape`, FDB scrape job → worker → status,
  `/v2/crawl` completion + group completion, `/v2/batch/scrape` completion,
  and drained `/admin/ops/nuq-fdb-metrics` with worker counters
  (`claimed=6 completed=6 sweeps=19 finish_failures=0`).
- Live Chrome tests (built-in Chromium): **3 passed** — same-site cross-origin
  frames (built-in + sidecar), screenshots/actions/action failure, raw text
  pipeline. Tests run with a 64 MB thread and test-only runtime leak to avoid a
  debug chromiumoxide drop stack overflow.
- Redis-backed ignored integration checks run locally: `/admin/ops/metrics`
  and admin route mount (1 passed), hosted upload local/fixture/S3-mock flow
  (2 passed), reconciler Redis repair/idempotence, worker/server metrics
  endpoints.

Ignored tests (13): local Chrome tests (3), Poppler fallback (1), live RustXNG
(3), Redis-backed lease/reconciler/upload/metrics tests (5), internal child
helper (1).

## Integration and review fixes

- Resolved `transformers.rs` conflicts by keeping structured contact/parse
  derivation and lifecycle hooks together; switched `markdownSource`,
  `partial`/`timedOutFormats` and `etag` to typed `DocumentMetadata` fields.
- Made stalled/failed `scrape.html.clean` transform hooks fall back to the
  original plan.
- Worked around rustc's higher-ranked `Send` auto-trait leak (`rust#89976`) by
  moving worker entry points/scrape-job helpers to owned arguments and boxed
  `Send` futures (`CrawlState` methods, `finish_with_winner`, image uploader
  stream).
- Fixed the admin route double-prefix (`/admin/admin/ops/*` → `/admin/ops/*`),
  verified by the Redis-backed `metrics_endpoint` test.
- Enforced core API/admin auth on contributed `/v2` and `/admin` routes even
  when they shadow core routes (excluding signed `PUT /v2/parse/upload/{id}`).
- Hardened direct uploads: signed `uploadRef`, driver and team are verified
  before reading the request body.
- Bounded HTTP metric method labels, preserved >1 MiB error bodies in
  `request_timing`, redacted secret-bearing `Debug`/`Serialize`, capped LLM and
  sidecar response bodies, sanitized provider/sidecar errors, and hardened
  `redact_url`/trust-proxy base URL handling.
- Fixed `PROXY_SERVER` and guard-proxy SSRF/DNS gaps: hostnames are locally
  resolved/validated before proxy dispatch, always-blocked metadata/link-local
  answers are rejected, and validated upstream IPs are pinned for CONNECT.
- Fixed contact extraction quadratic `@` scanning and recursive DOM traversal;
  bounded the lopdf PDF fallback with a semaphore and remaining-time budget;
  moved image dimension/fingerprint analysis to `spawn_blocking` with deadline
  checks; moved image upload buffers instead of cloning.
- Fixed FDB worker bugs: `crawl_finished` renews its own queue lease, FDB
  dispatch records `job_duration_seconds`, terminal observers run only after a
  committed terminal outcome, shutdown interrupts delayed sleeps without
  finishing the job, native open/drop are non-blocking, and native enqueue
  reports the real duplicate boolean.
- Added FDB batch groups, atomic batch enqueue (`enqueue_batch`), duplicate-id
  rejection in batch core, and wired `zeroDataRetention` from `/v2/scrape`
  through `InternalOptions` into image enrichment (blocking uploads/warnings).
- Wired service engines, hooks, auth/policy/billing/messages modules, request
  translation, request context and search/LLM providers into core
  `/v2/scrape`, `/v2/parse` and `/v2/search`; wired full validation aggregation
  (crawl/batch/map/search) and the 250-entry country table plus
  `ScrapeResponse.tools`.
- Wired the browser-prefetch PDF handoff producer and CDP cross-origin iframe
  extraction; added `fdb_e2e.py` and configuration documentation updates
  (`.env.example`, `docs/CONFIGURATION.md`).

## Final independent phase-2 review

A read-only reviewer audited `c600863..087a377` plus the working-tree fixes
(`worktrees/reports/review-phase2-final.md`). Confirmed clean: ledger counts
(167/56/3/0), inventory check, full workspace suite (1,192 passed, 0 failed, 13
ignored) and formatting. Findings addressed before finalizing:

- Native FDB feature compile blocker at `087a377` (duplicate
  `enqueue_job_if_absent`, `add_jobs_atomic` type/return) — fixed and verified
  by the Docker native build + live E2E above.
- `fdb_e2e.py` worker ops bind after security hardening — fixed with
  `WORKER_OPS_HOST=0.0.0.0`.
- `/v2/search` child scrapes now propagate `zero_data_retention` into
  `InternalOptions`; ledger/docs wording corrected.
- Service wiring claims narrowed to the actual entry points (engines/hooks/
  modules/translation in `/v2/scrape` and `/v2/parse`; providers/retention/
  context in `/v2/search`; crawl/batch/map only share auth/context).
- `docs/CONFIGURATION.md` and `.env.example` aligned with security-hardening
  behavior (`WORKER_OPS_*`, S3 validation/`ALLOW_INSECURE`, trust-proxy base
  URL, FDB E2E status).
- Disclosed residual caveats: redirects followed through `PROXY_SERVER` are not
  locally DNS-validated (sync redirect policy); multi-chunk FDB batches use
  best-effort compensation; contributed routes bypass core admission/body-limit/
  timing layers.

## Remaining open rows (3 partial)

1. `service/modules.ts` — limits, uploads, job_store, idempotency and webhooks
   modules are not yet called by core controllers (auth, policy, billing and
   messages are wired).
2. `service/request.ts` — crawl, batch and map request translation still
   bypasses the service request registry (scrape, parse and search are wired).
3. `service/workers.ts` — worker-role registration is not yet used by core
   worker/API startup.

Residual caveats on implemented rows (live R2/S3, Poppler/Tesseract, tiktoken,
hosted billing, true cross-site OOPIF frames, live built-in-Chrome PDF handoff,
`/v2/parse` ZDR forwarding, unmatched `/v2` 404 timing, queue-full live path,
Sitemap typed cause, etc.) are listed in [REMAINING-GAPS.md](REMAINING-GAPS.md).

## Final workspace test result

`cargo test --workspace --locked --no-fail-fast -j2`: **1,192 passed, 0 failed,
13 ignored** (exit 0). The 13 ignored tests are the local-Chrome, Poppler,
live-RustXNG, Redis-backed integration and internal-child-helper suites listed
above.
