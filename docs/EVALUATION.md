# Evaluation protocol

RustCrawl's [paired benchmark](BENCHMARKS.md) measures performance and correctness against a pinned self-hosted Firecrawl on controlled workloads. Its strict checks, public-source smoke tests, and API compatibility replay cover different behaviors. The datasets below provide ground truth for a broader quality evaluation. RustCrawl has yet to publish scores on those datasets.

| Area | Dataset or test | Report |
| --- | --- | --- |
| Main-content extraction | Run the 511 held-out WCXB pages from archived HTML, using its development split to diagnose and tune. | Precision, recall, and macro F1 by page type. [WCXB paper and dataset](https://arxiv.org/abs/2605.21097) |
| Markdown and structure | Run the 545 annotated Markdown samples from WebMainBench with the same evaluator settings for each system. | Text, code, formula and table scores, including table TEDS. [WebMainBench protocol](https://github.com/opendatalab/WebMainBench/#evaluation-metrics) |
| Live scrape coverage | Use a frozen, stratified public URL list informed by Firecrawl's 1,000-URL scrape evaluation. Keep the held-out extraction corpus offline. | Usable content per attempted URL, extraction F1 where labels exist, latency, and separate origin, timeout, and extraction failure counts. [Firecrawl's published methodology](https://www.firecrawl.dev/benchmarks) |
| Crawl completeness | Run known link graphs with cycles, deduplication, redirects, sitemaps, scope rules, and robots exclusions. | Expected URL recall, unexpected and duplicate pages, correct robots decisions, and completion latency. [Robots Exclusion Protocol](https://www.rfc-editor.org/rfc/rfc9309.html) |
| PDF and OCR | Evaluate a fixed OmniDocBench research sample and known image-only fixtures. Report born-digital, scanned, and mixed PDFs separately. | Text edit distance or character error rate, table TEDS, reading order, missing pages, and processing time. [OmniDocBench](https://github.com/opendatalab/OmniDocBench) |
| Search relevance | Use the same dated query set and manually judged pooled results for both APIs. Label web, image and news independently. | nDCG@10, Recall@10 against the judged pool, empty-response rate, and duplicate rate. [BEIR evaluation metrics](https://github.com/beir-cellar/beir) |
| Operational reliability | Test fixed concurrency and arrival-rate sweeps, a 30-minute soak, worker loss, and Redis interruption. | Successful documents/s, p50/p95/p99, queue wait, CPU, memory, error rate, and recovery time. [Google SRE monitoring guidance](https://sre.google/sre-book/monitoring-distributed-systems/) |

## Fair comparison

- Pin both versions, image digests, fixtures, browser, hardware, worker limits, allowed retries, timeout budgets, and evaluator versions. Measure default product settings and matched settings as separate runs when they materially differ.
- Alternate execution order. Serve identical archived HTML for extraction comparisons and use paired time windows for live coverage. Keep cold and warm runs distinct. Include failed and empty responses in quality denominators.
- Report per-category counts, paired confidence intervals across domains or queries, and per-case outcomes. Score required API contracts separately from output formatting differences.
- Use crawl scope violations, robots violations, lost completed documents, and exceeded configured concurrency limits as regression gates. Set quality tolerances before opening held-out results. Compare speed at similar output quality and publish the workloads and limits with the numbers.

Start with WCXB and the annotated Markdown subset. Inspect large per-page quality differences to decide whether the next change belongs in main-content selection, table and code conversion, browser rendering, or a document parser. Use the development data to iterate and the held-out set for the release score.
