# Upstream file coverage

The reference is [Firecrawl at `2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab`](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab). The [file ledger](upstream-file-ledger.csv) contains one row per tracked entry in that tree, with its Git object ID, scope, status, and counterpart or evidence. The upstream repository includes server source, a native Rust core, client SDKs, test fixtures, example apps, workflows, and assets.

The [38-commit review](UPSTREAM-REVIEW.md) explains the changes since the previous 1,573-entry snapshot. The [one subsequent change](https://github.com/firecrawl/firecrawl/compare/9d4422d...2d4c814) modified only the scrape evaluation workflow. The 21 December benchmark uses the identical application source at `9d4422d`. The later 57438ce and ebb46a3 pairs use a Firecrawl image whose embedded BUILD_SHA is 16d94e5, which includes subsequent PDF, search and document changes.

## Claim supported by the inventory

**Most in-scope server source files have Rust implementations or replacements.** In the `apps/api/src` tree, 226 entries remained after excluding supporting artifacts and seven upstream-specific integration entries. Of those, **223/226** have a reimplementation or replacement. The entries are file paths, so several upstream files can map to one Rust module.

| `apps/api/src` disposition | Paths |
| --- | ---: |
| Rust reimplementation | 167 |
| Replacement with a corresponding runtime role | 56 |
| Partial implementation | 3 |
| Identified gap | 0 |
| **In-scope total** | **226** |

A replacement can change observable behavior. For example, BullMQ on Redis is the default replacement for the NuQ backend; the optional FoundationDB NuQ backend is implemented separately for the native Linux build. File coverage measures the presence of implementations. [Benchmarks and fault tests](BENCHMARKS.md) supply separate evidence about behavior.

## Remaining gaps

[Implementation and verification plan for the remaining 3 partial files](REMAINING-GAPS.md)

The gap-closure pass revisited the 79 open files recorded at revision `fead3eb` (3 gaps and 76 partial files). Of those, 76 moved to `reimplemented` and 3 remain `partial`; the file ledger now records 223/226 in-scope files with a Rust implementation or replacement and no identified gap rows.

| Earlier status | Current status | Paths | What changed |
| --- | --- | ---: | --- |
| Gap | Reimplemented | 3 | FoundationDB transactional admission/promotion, backend registration/worker runtime, and worker loop. |
| Partial | Reimplemented | 73 | Scrape hooks/engines/transformers, structured extraction and images, PDF/browser/OCR, LLM extraction/metering, search providers/routing, validation/types, request context, uploads, metrics, NuQ/FDB operations, and the wired service registries/modules. |
| Partial | Partial | 3 | `service/modules.ts` (remaining limits/uploads/job_store/idempotency/webhooks module wiring), `service/request.ts` (crawl/batch/map translation) and `service/workers.ts` (worker-role registration). See the [remaining work ledger](REMAINING-GAPS.md). |

### NuQ and FoundationDB

The `nuq-wire` feature enables [key and record helpers](../crates/firecrawl-queue/src/nuq_wire.rs) and [external slot transactions](../crates/firecrawl-queue/src/nuq_slots.rs). The [63 reference vectors](../crates/firecrawl-queue/tests/nuq-key-vectors.json) were generated with Firecrawl's own `NuqFdbKeyspace` class at the pinned revision and its `fdb-tuple@1.0.0` dependency. They cover keys and range boundaries, embedded zero bytes, Unicode IDs, negative priority and large timestamps. Slot tests use a transaction double and include renewal between an expiry scan and release. The [native FoundationDB client](../crates/firecrawl-nuq-fdb/src/database.rs) now implements standalone and grouped jobs, transactional admission/promotion, external slots, sweeper passes, group accounting and readiness, and the worker/server support `NUQ_BACKEND=fdb` with a separate reconciler binary. Live disposable-FDB probes, pinned-Firecrawl interoperability and the live native API/worker HTTP E2E (`scripts/audit/fdb_e2e.py`, 7/7 steps) pass. Keep the deployed queues separate. Redis remains the default worker backend.

```sh
cargo test --locked -p firecrawl-queue --features nuq-wire
```

## Module boundaries

| Upstream source | Rust counterpart | Material difference |
| --- | --- | --- |
| [v2 API](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/controllers/v2) | [Axum routes](../crates/firecrawl-server/src/routes.rs), [controllers](../crates/firecrawl-server/src/controllers.rs), [request types](../crates/firecrawl-types/src/options.rs) | Validation and some error envelopes differ. Local upload storage has a smaller extension surface. |
| [Scrape engines and transformers](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/scraper/scrapeURL) | [Waterfall](../crates/firecrawl-scrape/src/lib.rs), [transforms](../crates/firecrawl-scrape/src/transformers.rs), [core DOM](../crates/firecrawl-core/src/html.rs) | Native HTTP, Chromium, and HTML transforms are present. Contributed engines, hooks and scrape/parse service wiring are implemented; crawl/batch/map translation and some service modules remain partial. |
| [Playwright sidecar](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/playwright-service-ts) and [Go converter](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/go-html-to-md-service) | [Rust Chromium service](../crates/firecrawl-scrape/src/browser_service.rs), [Rust Markdown converter](../crates/firecrawl-scrape/src/markdown.rs) | Chromium remains an external executable. The Rust converter has different punctuation, emphasis, and table formatting rules. |
| [PDF engine](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/scraper/scrapeURL/engines/pdf) | [PDF engine](../crates/firecrawl-scrape/src/pdf.rs), [native parser](../crates/firecrawl-core/src/parsers/pdf.rs), [OCR](../crates/firecrawl-scrape/src/ocr.rs) | Native parsing has bounded lopdf and Poppler text fallbacks, scanned and mixed-page OCR, and a shared upload/download extraction path. Incomplete direct downloads get one prefix-checked retry and browser-prefetch handoff recovery is wired; the fallback is lopdf, not isolated PDF.js. |
| [Crawler](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/scraper/WebScraper) and [crawl state](https://github.com/firecrawl/firecrawl/blob/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/lib/crawl-state-store.ts) | [Crawler](../crates/firecrawl-crawler/src/crawler.rs), [sitemap](../crates/firecrawl-crawler/src/sitemap.rs), [Redis crawl state](../crates/firecrawl-queue/src/crawl_store.rs) | Discovery and crawl state have native paths. Recovery and status behavior depend on the port’s queue model. |
| [NuQ and worker roles](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/services/worker) | [BullMQ queue](../crates/firecrawl-queue/src/queue.rs), [worker](../crates/firecrawl-worker/src/lib.rs), [team leases](../crates/firecrawl-worker/src/concurrency.rs), [FDB NuQ client](../crates/firecrawl-nuq-fdb/src/database.rs) | Rust workers share Redis-backed team limits, reconcile expired leases, and recover missing completion markers. PostgreSQL/RabbitMQ are absent; the optional FoundationDB NuQ backend and reconciler are implemented and pass live disposable-FDB E2E checks. |
| [Search](https://github.com/firecrawl/firecrawl/tree/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/search) and [provider registry](https://github.com/firecrawl/firecrawl/blob/2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab/apps/api/src/service/llm-providers.ts) | [Search](../crates/firecrawl-search/src/lib.rs), [LLM client](../crates/firecrawl-llm/src/client.rs), [structured extraction](../crates/firecrawl-llm/src/extract.rs) | Built-in providers, contributed service provider/LLM registries, extraction and title/body handling exist. Hosted search context/billing, exact tokenizer parity and some provider mode flags remain different. |

## Total repository inventory

| Recorded status | Entries |
| --- | ---: |
| Reimplemented | 170 |
| Replaced | 90 |
| Partial | 3 |
| Gap | 0 |
| Rust retained | 12 |
| Rust adapted | 3 |
| Parallel Rust | 9 |
| Supporting file | 351 |
| Outside server scope | 961 |
| **Total** | **1,599** |

**Reimplemented** means a Rust counterpart serves the upstream path’s role. **Replaced** means the port uses a substitute, such as a library, service, queue, or build. **Partial** means a specific contract differs or is missing. **Gap** records a known missing behavior or interface. **Rust retained** matches upstream file content after newline normalization. **Rust adapted** identifies a changed file inside the vendored core. **Parallel Rust** identifies a role in the upstream local app that was already written in Rust. Supporting and out-of-scope entries stay visible in the ledger.

The [reviewed mapping](../scripts/audit/source-map.tsv) supplies the counterpart and evidence for each source path or small related group. The [generator](../scripts/audit/upstream_inventory.py) reads the pinned Git tree directly, verifies that mapped target paths exist, compares carried-over files with upstream blobs, and checks for drift.

```sh
python scripts/audit/upstream_inventory.py ../firecrawl-original --check
```

Results apply to the pinned tree. A file count cannot establish byte-level equivalence for translated code, exhaustive runtime tests, or that outside-scope SDKs were converted.
