# Evaluation protocol

RustCrawl's [paired benchmark](BENCHMARKS.md) measures performance and correctness against a pinned self-hosted Firecrawl on controlled workloads. Its strict checks, public-source smoke tests, API compatibility replay, and held-out WCXB run cover different behaviors.

| Area | Dataset or test | Report |
| --- | --- | --- |
| Main-content extraction | Replay the 511 held-out WCXB pages from archived HTML. | [Word precision, recall, and macro F1 by page type](#held-out-wcxb-results) |
| Markdown and structure | Run the 545 annotated Markdown samples from WebMainBench with the same evaluator settings for each system. | Text, code, formula and table scores, including table TEDS. [WebMainBench protocol](https://github.com/opendatalab/WebMainBench/#evaluation-metrics) |
| Live scrape coverage | Use a frozen, stratified public URL list informed by Firecrawl's 1,000-URL scrape evaluation. Keep the held-out extraction corpus offline. | Usable content per attempted URL, extraction F1 where labels exist, latency, and separate origin, timeout, and extraction failure counts. [Firecrawl's published methodology](https://www.firecrawl.dev/benchmarks) |
| Crawl completeness | Run known link graphs with cycles, deduplication, redirects, sitemaps, scope rules, and robots exclusions. | Expected URL recall, unexpected and duplicate pages, correct robots decisions, and completion latency. [Robots Exclusion Protocol](https://www.rfc-editor.org/rfc/rfc9309.html) |
| PDF and OCR | Evaluate a fixed OmniDocBench research sample and known image-only fixtures. Report born-digital, scanned, and mixed PDFs separately. | Text edit distance or character error rate, table TEDS, reading order, missing pages, and processing time. [OmniDocBench](https://github.com/opendatalab/OmniDocBench) |
| Search relevance | Use the same dated query set and manually judged pooled results for both APIs. Label web, image and news independently. | nDCG@10, Recall@10 against the judged pool, empty-response rate, and duplicate rate. [BEIR evaluation metrics](https://github.com/beir-cellar/beir) |
| Operational reliability | Test fixed concurrency and arrival-rate sweeps, a 30-minute soak, worker loss, and Redis interruption. | [30-minute mixed soak](LOAD-TEST.md#30-minute-mixed-soak) · [Recovery and replica tests](BENCHMARKS.md#recovery-and-replica-tests) · [Google SRE monitoring guidance](https://sre.google/sre-book/monitoring-distributed-systems/) |

## Fair comparison

- Pin both versions, image digests, fixtures, browser, hardware, worker limits, allowed retries, timeout budgets, and evaluator versions. Measure default product settings and matched settings as separate runs when they materially differ.
- Alternate execution order. Serve identical archived HTML for extraction comparisons and use paired time windows for live coverage. Keep cold and warm runs distinct. Include failed and empty responses in quality denominators.
- Report per-category counts, paired confidence intervals across domains or queries, and per-case outcomes. Score required API contracts separately from output formatting differences.
- Use crawl scope violations, robots violations, lost completed documents, and exceeded configured concurrency limits as regression gates. Set quality tolerances before opening held-out results. Compare speed at similar output quality and publish the workloads and limits with the numbers.

## Held-out WCXB results

See the [21 December replication](RELEASE-2026-12-21.md) and [per-page measurements](benchmarks/cloudflare-2026-12-21-wcxb.json). The following table records the 19 December baseline.

On 19 December 2026, both APIs received the same 511 archived pages from a loopback fixture. The run requested the `html` format in fast mode with `onlyMainContent` enabled. The evaluator projected the returned HTML to plain text with the same parser for both stacks. It scored every page with WCXB's word-overlap metric and counted empty outputs in the denominator. No public websites were scraped in this run. [WCXB paper](https://arxiv.org/abs/2605.21097) · [Pinned dataset and evaluator](https://github.com/Murrough-Foley/web-content-extraction-benchmark/tree/c039d5ee9f5a3a984a0e167e63aacd04e76e78a9)

Both builds returned HTTP 200 on all 511 pages and extracted nonempty text from **506**. Both scored **0.8010 macro precision**, **0.9659 macro recall**, and **0.8533 macro F1**. The three metrics were equal on every page. This run measures text extracted from saved HTML through the `html` response format. Markdown structure, live browsing, and OCR use separate evaluation protocols.

| Page type | Pages | Macro F1, both stacks |
| --- | ---: | ---: |
| Article | 257 | 0.9040 |
| Collection | 34 | 0.7169 |
| Documentation | 42 | 0.9536 |
| Forum | 51 | 0.7645 |
| Listing | 40 | 0.7921 |
| Product | 28 | 0.7169 |
| Service | 59 | 0.8228 |

[Per-page scores, image pins, and configuration](benchmarks/cloudflare-2026-12-19-wcxb.json) · [Evaluation script](../scripts/parity/wcxb.py)
