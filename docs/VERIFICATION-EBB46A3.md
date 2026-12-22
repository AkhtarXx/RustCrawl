# RustCrawl ebb46a3 paired release candidate

The Linux release was built from [ebb46a3](https://github.com/AkhtarXx/RustCrawl/commit/ebb46a37e9b3a1ef07915983646834fe42727251) with the corrected SearXNG deadline behavior and external staged-upload support. The published Firecrawl Linux amd64 image was pinned by digest. Inspection of the pinned image's embedded BUILD_SHA identifies [Firecrawl 16d94e5](https://github.com/firecrawl/firecrawl/commit/16d94e5b2d984ff905b1bc32662c96d380799db0). The [raw replay and load reports](benchmarks/cloudflare-ebb46a3-release.json) contain the exact image digests, archive digest and Rust binary checksums.

The later f626056 commit changes the separately built FoundationDB diagnostic executable and test tooling. The production API, worker and browser implementation measured here is the ebb46a3 candidate. This paired run exercises the Redis-based deployment.

## Burst replay

| Trial | Valid | Peak pending | TCP confirmed | Valid/s | p99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Unheld RustCrawl | 100,000 | 92,077 | — | 19,175.46 | 4.443 s |
| Unheld Firecrawl | 100,000 | 100,000 | — | 2,646.13 | 35.551 s |
| Held RustCrawl, best observed overlap | 100,000 | 100,000 | 96,601 | 11,052.17 | 8.379 s |
| Held Firecrawl, paired attempt | 100,000 | 100,000 | 100,000 | 2,857.39 | 32.099 s |

The unheld trial measured 7.25× valid throughput for RustCrawl. Its peak pending count was lower than Firecrawl's. Across all completed 100,000-request bursts, both services returned valid content and HTTP 200 for every request. Two Firecrawl held runs passed the full timing and TCP overlap check. None of the three Rust held runs passed both checks. On the second Rust attempt the aggregate histogram reached 100,000 pending, but the acknowledgement sample confirmed 96,601. One replica returned responses before the fixture hold ended in each of the three Rust attempts. Cloudflare control-plane errors while scheduling subsequent attempts blocked completing another paired held trial. The raw report retains every completed burst.

[Machine-readable burst results](benchmarks/cloudflare-ebb46a3-burst.json) · [Per-page extraction](benchmarks/cloudflare-ebb46a3-wcxb.json)

The stacks ran in turn on ten private Cloudflare replicas. Each generator ran as a separate process on its API host and communicated using loopback HTTP/1.1. Controlled fixtures checked the unique response marker and expected Markdown, including the table and large-page content. The held workload adds a 4.5-second fixture delay to establish overlap. Client overlap includes pending work. Public edge ingress, cross-host generator behavior and sustained production capacity remain unverified.

## API and extraction

The unchanged 74-case replay matched **65/74** on the normal profile and **72/74** with source-order PDF and the shared original Playwright service. The grouped PDF header matched in the second profile. Its two differing cases were local target rejection and independent queue timestamps. The four alternating 48-client trials per stack each passed all 144 responses, with 37.96 valid responses/s on Rust and 17.81/s on Firecrawl when aggregated. Strict accuracy was 28/29 on both. Both scored 0.853320 macro F1 and returned 506 nonempty results on the 511-page WCXB split.

## Database and hosted integration

The separately built FoundationDB 7.3 diagnostic passed five live checks against a disposable cluster. These covered read version, missing record, incomplete record, completed job metadata and deadline on an unreachable coordinator. The production worker still requires a transactional NuQ producer, lease owner, group reconciler and sweeper before it can run on FoundationDB.

The external upload fixture used real Redis with a trusted test storage driver. It exercised upload target creation, reading through the parse API, cleanup, replay of a deleted reference and failure to prepare an upload. Real hosted cloud storage and the remaining hosted service contracts require their own provider-specific tests.

Recompute the results with `python scripts/audit/verify_candidate.py ebb46a3`. See the [remaining work ledger](REMAINING-GAPS.md) for current scope.
