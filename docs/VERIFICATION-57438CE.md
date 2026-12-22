# RustCrawl candidate verification, 22 December 2026

Runtime [57438ce](https://github.com/AkhtarXx/RustCrawl/commit/57438ce8a87e2ded8c92a9ce541a2277a98bb00e) was compared with the published Firecrawl Linux amd64 API image under the latest tag at test time. The API and Playwright manifest digests and the Rust binary checksums are in the reports. The upstream checkout was at 25528c1. The pinned image's embedded BUILD_SHA identifies the measured upstream runtime as [Firecrawl 16d94e5](https://github.com/firecrawl/firecrawl/commit/16d94e5b2d984ff905b1bc32662c96d380799db0).

The benchmarked Rust binary precedes [a3df1b1](https://github.com/AkhtarXx/RustCrawl/commit/a3df1b1f93643616f75d39b2ec6ce95e5406db3f), which corrects a Linux CI regression where the outer search deadline could discard partial SearXNG results. Repeating the paired verification on a3df1b1 or a later release candidate is still required before attributing these figures to that build.

## Burst results

| Trial and stack | Valid | Peak pending | Verified TCP overlap | Valid/s | p99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Unheld RustCrawl | 100,000 | 96,959 | — | 17,479.46 | 4.827 s |
| Unheld Firecrawl | 100,000 | 100,000 | — | 2,579.05 | 37.190 s |
| Held RustCrawl | 100,000 | 100,000 | 100,000 | 10,696.33 | 8.591 s |
| Held Firecrawl | 100,000 | 100,000 | 100,000 | 2,681.18 | 34.437 s |

Both stacks returned 200 for every request in both measured trials. The two pilots returned 10,000/10,000 valid responses per stack. Held throughput was 3.99× and unheld throughput was 6.78×. There was one paired trial per profile. Each replica shared its host with a generator using preconnected loopback HTTP/1.1. All ten replicas passed readiness before and after the bursts. The 4.5-second first-wave fixture delay established overlap for the held test. The pending count includes queued work. Public ingress and sustained capacity need separate evidence. [Harness and measurement procedure](VERIFICATION-1E12D9C.md#100000-requests-per-trial)

## API and extraction

The unchanged 74-case replay matched **65/74** in the default profile and **72/74** with source-order PDFs and the shared original Playwright service. Grouped table headers now match in the second profile. Its remaining differences are the localhost rejection (Rust HTTP 400, original HTTP 200) and independent most-recent-success timestamps. The default renderer still differs on four PDF cases, two browser cases, the localhost check, the unresolvable-host response and the timestamp.

Both stacks scored **0.853320 macro F1** on 511 archived HTML pages, with 506 nonempty results each. Both passed 28/29 strict scrape fixtures and 576/576 alternating 48-client requests. Rust answered 39.12 valid responses/s and Firecrawl answered 18.28/s in those smaller trials. These fixtures remain separate from the burst cohort.

## Reproduce the checks

Run `python scripts/audit/verify_candidate.py` to recompute the reported counts from the checked-in [load results](benchmarks/cloudflare-57438ce-burst.json), [API replay](benchmarks/cloudflare-57438ce-release.json) and [WCXB scores](benchmarks/cloudflare-57438ce-wcxb.json).

The [remaining work ledger](REMAINING-GAPS.md) records four partial files and no identified gap rows after the 22 December gap-closure pass. FoundationDB admission, promotion, sweeper and worker runtime are implemented and pass live disposable-FDB probes; live native API-to-worker HTTP end-to-end runs and live hosted S3/R2 verification remain unverified. [Gap-closure verification](VERIFICATION-2026-12-22-GAPS.md)
