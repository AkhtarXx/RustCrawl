# Upstream file coverage

The reference is [Firecrawl at `9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0`](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0). The [file ledger](upstream-file-ledger.csv) contains one row per tracked entry in that tree, with its Git object ID, scope, status, and counterpart or evidence. The upstream repository includes server source, a native Rust core, client SDKs, test fixtures, example apps, workflows, and assets.

The [38-commit review](UPSTREAM-REVIEW.md) explains the changes since the previous 1,573-entry snapshot. This source pin is independent of the container digest used for speed and compatibility testing.

## Claim supported by the inventory

**Most in-scope server source files have Rust implementations or replacements.** In the `apps/api/src` tree, 226 entries remained after excluding supporting artifacts and seven upstream-specific integration entries. Of those, **141/226** have a reimplementation or replacement. The entries are file paths, so several upstream files can map to one Rust module.

| `apps/api/src` disposition | Paths |
| --- | ---: |
| Rust reimplementation | 87 |
| Replacement with a corresponding runtime role | 54 |
| Partial implementation | 71 |
| Identified gap | 14 |
| **In-scope total** | **226** |

A replacement can change observable behavior. For example, BullMQ on Redis replaces the NuQ backend. File coverage measures the presence of implementations. [Benchmarks and fault tests](BENCHMARKS.md) supply separate evidence about behavior.

## Remaining gaps

Seven entries moved from gap to partial in [0121149](https://github.com/AkhtarXx/RustCrawl/commit/01211491340bf895c6159b5f9e2117103f58777a). These cover image enrichment and analysis, Markdown options, request context, DNS caching, PDF recovery and optional JSON scalar fields. The count of reimplemented or replaced paths stays at 141.

| Missing contract | Entries | Consequence |
| --- | ---: | --- |
| NuQ on FoundationDB | 9 | No FoundationDB queue, groups, slots or sweeper. Deploy the Redis workers with a separate queue. |
| Scrape lifecycle and search planning hooks | 2 | Upstream plugins cannot be loaded. |
| Agent interop | 1 | Internal billing, cache and concurrency hints have no equivalent contract. |
| Bull Board registry | 1 | JSON queue status is available. The Node dashboard is absent. |
| Node runtime metrics | 1 | Application metrics are available. Node event-loop and GC series are absent. |

The 71 partial paths carry additional behavioral differences. See the [ledger](upstream-file-ledger.csv) for the exact upstream path and available Rust code. Count only the in-scope API source entries when calculating coverage.

## Module boundaries

| Upstream source | Rust counterpart | Material difference |
| --- | --- | --- |
| [v2 API](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/controllers/v2) | [Axum routes](../crates/firecrawl-server/src/routes.rs), [controllers](../crates/firecrawl-server/src/controllers.rs), [request types](../crates/firecrawl-types/src/options.rs) | Validation and some error envelopes differ. Local upload storage has a smaller extension surface. |
| [Scrape engines and transformers](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/scraper/scrapeURL) | [Waterfall](../crates/firecrawl-scrape/src/lib.rs), [transforms](../crates/firecrawl-scrape/src/transformers.rs), [core DOM](../crates/firecrawl-core/src/html.rs) | Native HTTP, Chromium, and HTML transforms are present. Contributed cache engines and hooks have gaps. |
| [Playwright sidecar](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/playwright-service-ts) and [Go converter](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/go-html-to-md-service) | [Rust Chromium service](../crates/firecrawl-scrape/src/browser_service.rs), [Rust Markdown converter](../crates/firecrawl-scrape/src/markdown.rs) | Chromium remains an external executable. The Rust converter has different punctuation, emphasis, and table formatting rules. |
| [PDF engine](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/scraper/scrapeURL/engines/pdf) | [PDF engine](../crates/firecrawl-scrape/src/pdf.rs), [native parser](../crates/firecrawl-core/src/parsers/pdf.rs), [OCR](../crates/firecrawl-scrape/src/ocr.rs) | Native parsing has a bounded isolated Poppler text fallback, scanned and mixed-page OCR, and a shared upload/download extraction path. Incomplete direct downloads get one prefix-checked retry. Browser handoff and isolated PDF.js remain different. |
| [Crawler](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/scraper/WebScraper) and [crawl state](https://github.com/firecrawl/firecrawl/blob/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/lib/crawl-state-store.ts) | [Crawler](../crates/firecrawl-crawler/src/crawler.rs), [sitemap](../crates/firecrawl-crawler/src/sitemap.rs), [Redis crawl state](../crates/firecrawl-queue/src/crawl_store.rs) | Discovery and crawl state have native paths. Recovery and status behavior depend on the port’s queue model. |
| [NuQ and worker roles](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/services/worker) | [BullMQ queue](../crates/firecrawl-queue/src/queue.rs), [worker](../crates/firecrawl-worker/src/lib.rs), [team leases](../crates/firecrawl-worker/src/concurrency.rs) | Rust workers share Redis-backed team limits, reconcile expired leases, and recover missing completion markers from completed BullMQ documents. PostgreSQL/RabbitMQ and optional FoundationDB remain different backend contracts. |
| [Search](https://github.com/firecrawl/firecrawl/tree/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/search) and [provider registry](https://github.com/firecrawl/firecrawl/blob/9d4422dcd4fd8894a565bffa9d9dfecc3dff73c0/apps/api/src/service/llm-providers.ts) | [Search](../crates/firecrawl-search/src/lib.rs), [LLM client](../crates/firecrawl-llm/src/client.rs), [structured extraction](../crates/firecrawl-llm/src/extract.rs) | Built-in providers, extraction, and title/body handling exist. Plugin contracts and token/schema handling differ. |

## Total repository inventory

| Recorded status | Entries |
| --- | ---: |
| Reimplemented | 90 |
| Replaced | 88 |
| Partial | 71 |
| Gap | 14 |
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
