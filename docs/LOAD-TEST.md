# Capacity and overload testing

The [21 December comparison](RELEASE-2026-12-21.md) reports the latest sustained mixed run. The volume and overload tests below were measured on previous builds. They do not establish a current concurrency limit.

## Admission controls

RustCrawl build `077eeae` gives `/v2/scrape` and `/v2/search` a shared per-replica admission limit. The TCP backlog, number of active requests, waiting room size, and admission deadline are configurable. Browser processes have a separate cap on open pages and waiting page requests. See [Concurrency configuration](CONFIGURATION.md#concurrency).

The release passed **11 of 11** controlled fault checks. A refused origin connection returned HTTP 502. The API and browser returned HTTP 503 with `Retry-After: 1` when their queues filled. The browser also returned HTTP 503 after its queue deadline and HTTP 504 after a navigation timeout. Readiness remained HTTP 200 during API saturation. The browser health endpoint reported its single busy page slot and stayed HTTP 200 during saturation. Both services returned valid fixture content once capacity was available.

## Independent Cloudflare generators

The follow-up run compared RustCrawl `cf862a7` with the pinned Firecrawl deployment. Ten four-vCPU API replicas served the same controlled origin on loopback. Ten additional four-vCPU VMs each sent requests to one API replica through an authenticated Cloudflare Worker and Durable Object. The tests verified 20 distinct VM identities before launch and stored generator results outside the VMs.

The Rust API kept 256 active request slots per replica. In this deployment, each replica had 10,000 waiting slots, a 20-second admission deadline, and a listen backlog of 32,768. These are staging settings. The calibration sent 10,000 HTTP requests at 640 aggregate concurrency per stack. Both returned 10,000 valid results. RustCrawl completed the calibration in 2.04 seconds and Firecrawl took 6.61 seconds.

The Rust volume test recorded **9,999,488 valid responses out of 10,000,000 attempts** at up to 2,560 concurrent clients. The other 512 attempts returned transport errors. The first run stopped before all shards finished. Its checkpoints account for 7,524,955 attempts, and the continuation used distinct fixture IDs for the remaining 2,475,045. Throughput for the combined Rust volume is excluded because the interruptions changed the timing and the active shard count.

Pinned Firecrawl completed all **10,000,000 attempts** in one pass at the same concurrency, with **10,000,000 valid responses** and zero failed scrapes. It took **6,451.912 seconds** end to end and delivered **1,549.93 valid responses/s**. The valid-response p99 range across replicas was **1,221–2,082 ms**. All ten replicas passed readiness afterward.

Three Rust shards completed their full million attempts before the interruption. Each has a paired Firecrawl shard with the same 256-client workload. Both stacks validated every response in these six measurements.

| Replica | Firecrawl time | RustCrawl time | Valid throughput ratio | Firecrawl valid p99 | RustCrawl valid p99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2 | 3,928.97 s | 696.53 s | 5.64× | 1,267 ms | 407 ms |
| 4 | 4,058.50 s | 803.53 s | 5.05× | 1,322 ms | 488 ms |
| 6 | 4,549.67 s | 978.82 s | 4.65× | 1,452 ms | 546 ms |

| 100,000 offered HTTP/1.1 clients | Firecrawl | RustCrawl |
| --- | ---: | ---: |
| Valid responses | 23,742 | 28,204 |
| Client transport errors | 76,007 | 71,796 |
| HTTP 502 from container ingress | 251 | 0 |
| HTTP 503 or 500 responses observed | 0 | 0 |
| Replicas ready afterward | 10/10 | 10/10 |

Each generator scheduled one logical client per offered request. Both deployments lost most requests before a response reached the client. On the Firecrawl run, 76,001 of the 76,007 client transport errors were broken pipes. The experiment leaves end-to-end capacity at 100,000 simultaneous offers unverified.

A second paired burst offered the same 100,000 logical clients through HTTP/2, using a limit of 128 connections per generator. The clients recorded HTTP/2 for every received response.

| 100,000 offered HTTP/2 clients | Firecrawl | RustCrawl |
| --- | ---: | ---: |
| Valid responses | 59,561 | 72,515 |
| Client protocol errors | 40,437 | 18,376 |
| Edge HTTP 403 responses | 2 | 9,109 |
| HTTP 503 or 500 responses observed | 0 | 0 |
| End-to-end wall time | 40.36 s | 19.27 s |
| Replicas ready afterward | 10/10 | 10/10 |

The HTTP/2 run returned more valid responses for both deployments. The protocol errors and edge HTTP 403 responses still prevented full completion of the 100,000-request burst.

The separate paired accuracy run produced 47 of 74 normalized API matches. Both stacks passed 28 of 29 strict scrape cases, all 24 browser burst checks, and all 144 complex burst checks at 48 clients. The complex burst p95 was 1.92 seconds for RustCrawl and 5.71 seconds for Firecrawl.

[Independent-generator measurements and per-case validation](benchmarks/cloudflare-2026-12-18-independent.json)

### Measuring HTTP/2 requests in flight

The concurrency staircase reused the Rust release at `cf862a7` and the pinned self-hosted Firecrawl image from the [independent-generator run](benchmarks/cloudflare-2026-12-18-independent.json). The stacks took turns on ten four-vCPU API replicas. Ten additional, independently hosted generator VMs each offered 10,000 requests to their assigned replica through authenticated Cloudflare ingress. Stack order alternated. The dispatch cap increased while the offered count stayed at 100,000 per stack at each tier. Generators warmed the HTTP/2 sessions before timing and used zero retries. Validation required the expected content marker and any applicable table and end-of-document markers from the controlled HTTP fixture. Browser and search accuracy were measured in [separate runs](BENCHMARKS.md).

The generators record an open event after the HTTP/2 request headers have been written and a close event after the response body is read or the request fails. The [aggregator](../scripts/audit/summarize_http2_staircase.py) merges the VM timestamps into millisecond buckets. The reported peak is the largest count still pending at the end of a bucket. Same-millisecond start and finish ordering limits the precision, and timestamps across VMs may differ slightly. This client-side count excludes requests that are still waiting for dispatch and includes pending requests that may still be in transit to the API.

The table lists RustCrawl first in each pair. p99 is the range of per-generator measurements across all attempts, including time spent in the generator queue and failed attempts. The measurements also include valid-only p99 and p99 after dispatch. A drop in p99 at a tier where most requests fail quickly describes failure latency as well as scrape latency.

| Dispatch cap | Measured peak in flight | Valid of 100,000 | Valid responses/s | All-attempt p99 (s) |
| ---: | ---: | ---: | ---: | ---: |
| 2,560 | 2,560 / 2,560 | 100,000 / 100,000 | 7,575.30 / 2,841.89 | 10.46–12.90 / 29.14–34.88 |
| 5,120 | 5,117 / 5,120 | 100,000 / 100,000 | 6,956.77 / 2,763.16 | 10.60–13.94 / 31.39–35.97 |
| 10,000 | 10,000 / 10,000 | 100,000 / 96,434 | 6,385.23 / 2,241.86 | 11.26–15.34 / 28.42–34.36 |
| 20,000 | 20,000 / 20,000 | 100,000 / 72,496 | 6,075.47 / 1,121.94 | 12.04–15.95 / 27.17–64.13 |
| 40,000 | 39,653 / 23,199 | 31,426 / 1,566 | 2,865.90 / 192.74 | 7.82–10.21 / 4.74–7.36 |
| 60,000 | 59,998 / 60,000 | 8,566 / 4,515 | 749.81 / 369.06 | 8.58–10.40 / 7.12–11.00 |
| 80,000 | 77,028 / 75,681 | 2,921 / 3,951 | 353.00 / 338.13 | 5.75–7.44 / 5.81–10.65 |
| 100,000 | 38,827 / 83,721 | 7,165 / 23,004 | 701.98 / 1,637.68 | 4.98–9.65 / 8.72–13.29 |

| Dispatch cap | Client transport errors | Container ingress 502s | Edge 403s | Edge 500s | API 408s | Ready immediately after, of 10 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2,560 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 10 / 10 |
| 5,120 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 10 / 10 |
| 10,000 | 0 / 0 | 0 / 3,566 | 0 / 0 | 0 / 0 | 0 / 0 | 10 / 10 |
| 20,000 | 0 / 0 | 0 / 27,503 | 0 / 0 | 0 / 0 | 0 / 1 | 10 / 10 |
| 40,000 | 68,506 / 97,851 | 0 / 0 | 26 / 583 | 42 / 0 | 0 / 0 | 10 / 10 |
| 60,000 | 78,000 / 76,966 | 13,422 / 17,916 | 12 / 603 | 0 / 0 | 0 / 0 | 10 / 10 |
| 80,000 | 95,779 / 79,592 | 1,093 / 15,741 | 207 / 716 | 0 / 0 | 0 / 0 | 0 / 4 |
| 100,000 | 83,860 / 21,234 | 8,283 / 55,055 | 665 / 501 | 27 / 206 | 0 / 0 | 7 / 9 |

At 2,560 measured in flight, both stacks validated all 100,000 responses. RustCrawl finished in 13.20 s and Firecrawl finished in 35.19 s, a **2.67×** valid-throughput ratio. RustCrawl's highest fully valid tier was **20,000 measured in flight**. At that tier its valid p99 after dispatch was **3.92–5.20 s**, and Firecrawl's was **15.48–64.31 s** across its 72,496 valid responses. All ten replicas of each stack answered readiness before each tier.

Both deployments fell short of 100,000 measured in flight. The highest measured peaks across the staircase were **77,028** for RustCrawl at the 80,000 cap and **83,721** for Firecrawl at the 100,000 cap. At the final tier, RustCrawl's transport errors included 62,014 write errors and 21,639 connection terminations with HTTP/2 error code `0`. Firecrawl recorded 18,973 such terminations and 55,055 container-ingress 502s. The 403s lacked the challenge marker seen in the earlier diagnostic, and the staircase does not identify their exact edge rule. The experiment covers this ingress topology and fixture mix. Sustained capacity at the high tiers remains unverified.

[Per-generator results and stage summaries](benchmarks/cloudflare-2026-12-18-staircase.json) · [Compressed HTTP/2 wire event traces](benchmarks/cloudflare-2026-12-18-staircase-wire.json.gz)

### Paced HTTP/2 arrivals

On 19 December 2026, the ten-replica test repeated two tiers with paced arrivals through the same authenticated ingress and the same pinned releases and fixture mix. Each deployment received 12,500 scheduled arrivals/s at the 40,000 dispatch cap and 20,000 scheduled arrivals/s at the 100,000 cap. Generators recorded requests pending after the HTTP/2 headers were written. The table lists RustCrawl first in each pair. p99 is the range across generators for all attempts, including client queue time and failures.

| Dispatch cap | Offered per stack | Measured peak in flight | Valid responses | Valid responses/s | All-attempt p99 (s) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 40,000 | 100,000 | 35,999 / 40,000 | 100,000 / 58,542 | 6,106.85 / 1,699.65 | 5.53–9.32 / 17.18–26.81 |
| 100,000 | 200,000 | 99,036 / 99,688 | 15,680 / 86,255 | 273.22 / 1,871.43 | 13.26–51.82 / 23.55–33.06 |

The 40,000-cap run returned 41,458 container-ingress 502s for Firecrawl and zero failures for RustCrawl. The 100,000-cap run returned 184,036 client transport errors, 142 edge 403s, and 142 container-ingress 502s for RustCrawl. Firecrawl returned 108,170 container-ingress 502s, 4,884 edge 403s, and 691 edge 500s. Every paced-run 403 carried the Cloudflare challenge marker. All ten replicas of both deployments passed readiness afterward. Both fleets fell short of 100,000 measured in flight and lost most attempts at that tier. The largest fully valid RustCrawl peak was **35,999 in flight** under paced fixture traffic.

[Per-generator paced results](benchmarks/cloudflare-2026-12-19-paced.json) · [Compressed HTTP/2 wire event traces](benchmarks/cloudflare-2026-12-19-paced-wire.json.gz)

### 30-minute mixed soak

On 19 December 2026, the same pinned builds ran simultaneously on two four-vCPU Cloudflare API VMs, with one dedicated generator per API. Each generator kept up to 64 clients active for 30 minutes and drained its outstanding requests afterward. The schedule covered 64% ordinary HTML, 7% delayed HTML, 20% tables, 1% large pages, 6% search against a controlled backend, and 2% Chromium-rendered pages. Both generators used zero retries and validated each response against the fixture's expected content.

| Metric | RustCrawl | Pinned Firecrawl |
| --- | ---: | ---: |
| Valid responses | 2,145,333/2,145,333 | 440,670/440,670 |
| Valid responses/s | 1,191.64 | 244.78 |
| All-attempt p95 | 207 ms | 447 ms |
| All-attempt p99 | 395 ms | 595 ms |
| Verified Chromium responses | 42,908 | 8,814 |
| Verified search responses | 128,724 | 26,442 |
| Readiness probes during load | 357/357 HTTP 200 | 351/351 HTTP 200 |

RustCrawl sustained **4.87×** the valid throughput in this mixed fixture workload. Both APIs returned HTTP 200 on readiness after draining. The measured capacity applies to the controlled origins and search backend used in this test. [Run settings, counts by workload, and latency](benchmarks/cloudflare-2026-12-19-mixed-soak.json)

### HTTP/2 failure analysis and retest

The follow-up used the same pinned builds, ten API replicas, ten separate generator VMs, and controlled HTTP fixtures. A diagnostic run with one HTTP/2 client pool per generator returned 581 protocol errors for RustCrawl and 946 for Firecrawl. The drivers recorded `ConnectionTerminated` with error code `0` (`NO_ERROR`) and last stream ID `19999`, the 10,000th client stream. The generator treated these connection shutdowns as failures for requests still in progress. The earlier run stored exception classes only, so a per-error attribution for its original totals is unavailable. [HTTP/2 GOAWAY semantics](https://www.rfc-editor.org/rfc/rfc9113.html#section-6.8)

Limiting active dispatch alone still left 461 connection-termination errors and 172 client write errors on RustCrawl. The same run returned 7,849 edge HTTP 403 responses. Each carried `cf-mitigated: challenge` and a Cloudflare challenge page without the staging Worker marker. The available credentials returned HTTP 403 from Cloudflare Log Explorer, so the security rule that issued the challenges remains unverified. [Cloudflare challenge response detection](https://developers.cloudflare.com/cloudflare-challenges/challenge-types/challenge-pages/detect-response/)

The final retest distributed each generator's 10,000 attempts across four independent HTTP/2 pools, with at most 2,500 attempts per pool and 256 active dispatches per generator. It kept the same authenticated ingress and used zero retries. All 100,000 requests were offered together. The aggregate dispatch cap was 2,560, and the elapsed time includes waiting at the generators.

| Metric | Firecrawl | RustCrawl |
| --- | ---: | ---: |
| Valid responses | 100,000/100,000 | 100,000/100,000 |
| End-to-end wall time | 33.15 s | 16.68 s |
| Valid responses/s | 3,016.42 | 5,995.08 |
| Per-generator valid p99 including queue | 29.72–33.02 s | 10.74–15.93 s |
| Per-generator valid p99 after dispatch | 1.33–2.23 s | 0.93–1.14 s |
| Protocol errors and edge HTTP 403s | 0 | 0 |
| Replicas ready afterward | 10/10 | 10/10 |

The result establishes **1.99×** verified throughput on this 100,000-offer workload with bounded HTTP/2 dispatch. The challenge policy was unchanged, and the run supplies one observed zero-challenge result. [HTTP/2 stage results](benchmarks/cloudflare-2026-12-18-http2.json)

## Four-replica comparison

Each of four Cloudflare Containers ran the two pinned stacks against the same loopback fixture in an isolated network namespace. Each container had four vCPUs and 12 GiB of memory. The APIs were measured one stack at a time within each replica. The generators had separate processes and shared their replica's compute. Both stacks had a 65,536-file-descriptor limit and ten browser page slots. The tested Rust API had a listen backlog of 32,768, 256 active requests, 1,024 waiting requests, and a five-second admission deadline. The pinned Firecrawl listener had a backlog of 511. The kernel backlog ceiling was 32,768.

The fixed-volume workload assigned 255,000 requests to each replica with a maximum of 256 in flight. The burst workload used two synchronized processes per replica. Each burst included a fresh unique marker in every request. The evaluator required the expected Markdown and any applicable table or end-of-document markers. Burst concurrency is the offered logical client count. The kernel counters and API outcomes describe how much traffic the deployment admitted.

### Fixed volume at 1,024 concurrent clients

| Metric | Firecrawl | RustCrawl |
| --- | ---: | ---: |
| Content-verified responses | 1,020,000/1,020,000 | 1,020,000/1,020,000 |
| Wall time across four replicas | 1,092.701 s | 115.737 s |
| Valid responses per second | 933.47 | 8,813.08 |
| Per-replica valid p99 range | 1,210–1,372 ms | 291–314 ms |
| Replicas ready after the run | 4/4 | 4/4 |

RustCrawl delivered **9.44×** the verified HTTP throughput for this workload. Each stack returned all 10,200 large pages, 153,000 delayed pages, 204,000 tables, and 652,800 plain HTML responses. The wall interval starts at the first generator start and ends at the last generator completion. The generator starts were within 53 ms for Firecrawl and 3 ms for RustCrawl.

| Four-vCPU replica | Firecrawl valid responses/s | RustCrawl valid responses/s |
| --- | ---: | ---: |
| 1 | 239 | 2,203 |
| 2 | 233 | 2,226 |
| 3 | 271 | 2,552 |
| 4 | 238 | 2,226 |

Each runner validated 255,000 requests for each stack. RustCrawl also completed a separate 1,020,000-request staggered pilot, for **2,040,000 verified Rust responses** across the two runs. The synchronized run supplies the timing comparison.

### Per-replica concurrency sweep

Each RustCrawl replica served another 20,000 HTTP requests at each client level. Every stage returned **80,000/80,000** valid responses across the four replicas.

| Clients per replica | Median valid responses/s per replica | Valid p99 range across replicas |
| --- | ---: | ---: |
| 64 | 1,878 | 186–187 ms |
| 128 | 2,193 | 216–229 ms |
| 256 | 2,254 | 293–318 ms |
| 512 | 2,243 | 406–458 ms |
| 1,024 | 2,158 | 652–714 ms |

The median throughput leveled off around 128–256 clients per replica. Increasing concurrency to 1,024 roughly doubled valid-response p99 compared with 256 clients and reduced median goodput.

### Synchronized bursts

| Offered clients | Firecrawl valid | RustCrawl valid | Firecrawl wall time | RustCrawl wall time |
| --- | ---: | ---: | ---: | ---: |
| 50,000 | 17,166/50,000 | 5,120/50,000 | 38.05 s | 2.78 s |
| 100,000 | 0/100,000 | 5,120/100,000 | 30.68 s | 5.74 s |

RustCrawl returned 44,880 and 94,880 `API_OVERLOADED` responses, respectively. Its clients recorded zero transport errors and zero HTTP 500s in those bursts. All eight RustCrawl post-stage readiness probes succeeded each time. Firecrawl recorded 32,834 client timeouts at 50,000 clients. At 100,000 clients, all four Firecrawl API processes exited with code 134 and the clients recorded 100,000 server disconnects. The immediate readiness probes returned five HTTP 200 responses at 50,000 clients and zero at 100,000 clients.

The Rust network namespaces recorded zero listen drops. They recorded 12,795 and 21,068 `TCPAbortOnMemory` increments during the respective bursts. These counters include fixture and backend sockets as well as API traffic. Firecrawl recorded 2,947 and 4,615 listen drops. The results show the response behavior under overload and the capacity limit imposed by the tested admission settings.

The 5,120 Rust responses match the four replicas' combined admission capacity at the start of the burst. Each replica admitted 256 active requests and 1,024 waiting requests. Ten replicas with those settings have 12,800 such slots. For a larger burst, size the waiting room against the per-replica arrival distribution, then measure how much of that queue can drain within client deadlines. Repeat the comparison through the intended private ingress, since balancing and connection limits affect the distribution.

### Capacity planning for request volume

These estimates assume the same HTTP fixture mix and a balanced stream. The four-replica estimate uses the measured 8,813 valid responses/s. The ten-replica estimate assumes throughput scales linearly and uses 70% of the slowest measured Rust replica as a planning rate. Browser, live search, ingress, provider quotas, and shared backend capacity require their own measurements.

| Total HTTP requests | Four replicas at measured goodput | Ten replicas at the planning rate |
| --- | ---: | ---: |
| 1 million | 1 min 53 s | 1 min 5 s |
| 2 million | 3 min 47 s | 2 min 10 s |
| 10 million | 18 min 55 s | 10 min 48 s |

For a time target, divide the request volume by the allowed seconds, then divide by the valid responses per second budgeted for each replica and round up. At a planning rate of about 1,542 valid HTTP responses/s per replica, 10 million requests in 10 minutes calls for 11 replicas before redundancy. Run the load drivers on their own VMs through the intended ingress and use a steady arrival rate. Monitor valid responses/s, p99, capacity errors, disconnects, and queue depth while testing HTTP, search, and rendering separately.

## Browser, search, and mixed traffic

These runs used a separate four-vCPU evaluation container and ten page slots per stack. The tuned Rust run used an API queue of 4,096 with a 12-second admission deadline and a browser queue of 256 with a 20-second deadline. The search provider was a controlled SearXNG-compatible fixture. Every successful response had to contain the expected content.

| Burst | Firecrawl valid | RustCrawl valid | RustCrawl with larger queues |
| --- | ---: | ---: | ---: |
| Browser, 100 clients | 100/100 | 74/100 | 100/100 |
| Browser, 500 clients | 500/500 | 74/500 | 500/500 |
| Browser, 1,000 clients | 714/1,000 | 74/1,000 | 532/1,000 |
| Search, 1,000 clients | 1,000/1,000 | 1,000/1,000 | — |
| Search, 5,000 clients | 2,930/5,000 | 1,281/5,000 | 4,352/5,000 |
| Mixed, 1,000 clients | 1,000/1,000 | 1,000/1,000 | — |
| Mixed, 10,000 clients | 1,571/10,000 | 1,280/10,000 | — |

At 1,000 browser clients, the default Rust queue returned 926 retryable 503s and completed 74 renders. The larger queues accepted more work and increased valid-response p99 from 3.58 seconds to 22.84 seconds. At 1,000 mixed clients, all outputs validated and the all-response p99 was 0.95 seconds for RustCrawl and 4.96 seconds for Firecrawl. At 10,000 mixed clients, the default Rust API returned 8,720 retryable 503s.

## Single-runner baseline

The 18 December 2026 capacity run used one private four-vCPU Cloudflare Linux runner with a 12 GiB memory limit. It compared source-built RustCrawl `d4e2db7` with the same pinned self-hosted Firecrawl and browser images as the [paired release replay](BENCHMARKS.md). The API and browser launchers inherited the same 65,536-file-descriptor limit. The network namespace had loopback only. A controlled backend provided search results, so the load run measured the search API path without sending traffic to public search providers.

The scrape fixture checked a unique marker in every response. The workload included ordinary HTML, delayed origins, tables, and roughly 400 KiB pages with a required end marker. The browser profile required JavaScript-rendered text. The mixed profile included 10% search and 2% rendering requests. A valid search response had four distinct, correctly labeled fixture results. Each API request had a 30-second budget, and the load client allowed 35 seconds. Reported p99 includes failed requests. Client concurrency counts offered in-flight requests. Origin concurrency and actual successful throughput are recorded separately.

### Burst results

| Workload | Simultaneous clients | Firecrawl valid | RustCrawl valid | Firecrawl p99 | RustCrawl p99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| HTTP scrape | 5,000 | 5,000 | 5,000 | 23.06 s | 3.09 s |
| HTTP scrape | 10,000 | 5,895 | 10,000 | 35.99 s | 9.47 s |
| HTTP scrape | 20,000 | 0 | 16,468 | 38.64 s | 19.73 s |
| Mixed | 5,000 | 3,314 | 5,000 | 19.94 s | 6.09 s |
| Mixed | 10,000 | 1,000 | 10,000 | 36.10 s | 12.52 s |
| Browser | 500 | 500 | 500 | 23.72 s | 21.15 s |
| Browser | 1,000 | 751 | 821 | 35.87 s | 35.89 s |
| Controlled search | 5,000 | 3,085 | 5,000 | 4.44 s | 7.17 s |
| Controlled search | 10,000 | 10,000 | 9,110 | 14.35 s | 10.45 s |

At 20,000 HTTP clients, RustCrawl returned 3,532 `SCRAPE_ALL_ENGINES_FAILED` responses and stayed reachable after the stage. Firecrawl's 20,000 clients timed out, even though the fixture received 19,961 origin requests. Search outcomes varied with the burst level and included connection resets. For browser extraction, both stacks missed deadlines with 1,000 clients and ten renderer slots. These are finite bursts on one host. The results indicate where to investigate capacity and reliability under sustained traffic.

### 50,000-client overload

Four 12,500-client drivers started within 6 ms of one another on the same runner. Every driver recorded its full in-flight client count and completed its measurement. RustCrawl produced **194/50,000** usable responses, 46,071 HTTP 500s and 3,735 transport errors, then returned HTTP 200 to all four readiness probes. Firecrawl produced **0/50,000** usable responses, with 41,856 client timeouts, 3,686 HTTP 500s and 4,458 transport errors. Its four immediate readiness probes timed out. These results establish severe overload on this topology. Higher simultaneous tiers need independent load generators, isolated origins and multiple API replicas so the test can distinguish deployment limits from generator limits.

### Sustained mixed load

With 1,000 clients and a 60-second submission window, RustCrawl completed **77,358/77,653** valid results, including the drain period. Firecrawl completed **6,138/6,446**. Valid throughput over each full measured interval was **834.37/s** and **85.89/s**, respectively. All **295** RustCrawl failures were browser timeouts. RustCrawl's p95 was **846 ms** and p99 was **35.02 s**, reflecting the difference between the common HTTP path and the browser queue. Both readiness endpoints recovered after the stage.

### Fixed-volume test

Both stacks completed **100,000/100,000** HTTP scrapes with a maximum of 256 in-flight requests. Each stack returned all 1,000 large pages, all 15,000 delayed pages, and every table and ordinary HTML response.

| Metric | Firecrawl | RustCrawl |
| --- | ---: | ---: |
| Completion time | 514.677 s | 45.405 s |
| Valid responses/s | 194.30 | 2,202.38 |
| p95 | 1,546.65 ms | 288.80 ms |
| p99 | 1,625.26 ms | 315.52 ms |
| Mean runner CPU usage | 1.72 cores | 3.63 cores |

### Bottlenecks identified in the baseline

- **Connection admission.** Linux reported a listen backlog of 128 for the Rust API, 511 for Firecrawl, and 2,048 for the fixture. The namespace recorded 201,422 listen overflows and 1,791 TCP aborts under memory pressure during the combined run. Those counters are cumulative across sockets. Test a configurable API listen backlog and bounded overload responses with per-stage counter deltas before assigning the connection failures to a specific listener.
- **Browser queue.** Track time waiting for a renderer separately from rendering time. Re-run the 500 and 1,000 client browser profiles after introducing a bounded wait and scaling renderer slots independently.
- **Origin pool and deadlines.** Capture transport causes and origin connection counts per stage. Test bounded per-origin work at the 20,000-client tier and check that early rejection keeps readiness responsive and preserves throughput for accepted requests.

## Reproduce

Run both pinned deployments and the load generator in an isolated loopback network. Use the same file-descriptor limits and browser page capacity for each deployment. Set `ALLOW_LOCAL_WEBHOOKS=true` in each test API and set `SEARXNG_ENDPOINT=http://127.0.0.1:18200` for the controlled search and mixed runs. The generator requires `aiohttp`.

```sh
python scripts/parity/concurrency.py \
  --original http://127.0.0.1:13004 --rust http://127.0.0.1:13092 \
  --profile mixed --levels 1000 2500 5000 10000 --hold 0 \
  --output mixed.json
```

Use the `browser`, `search`, or `http` profile to isolate each path. `--requests 100000 --levels 256` is a volume test with at most 256 in-flight requests. Before increasing an instantaneous burst, check the socket-watch limit, open-file limit, ephemeral port range, and available memory for the driver and both APIs.

The first diagnostic run exposed a launcher error. `runuser` lowered RustCrawl's effective file limit to 1,024 and its fetch engine logged `Too many open files`. The same diagnostic also exhausted the load generator's socket-watch allowance at 20,000 clients. Those two observations describe the test setup. The published comparison uses checked, equal API file limits and a separate load-generator user.

The [recorded results](benchmarks/cloudflare-2026-12-18-load.json) include outcomes by workload, successful and all-response latency, fixture hits, readiness, runner resource use, and per-shard counts. The single-driver 50,000-client attempt saturated its own event loop and was replaced with the synchronized run above.

The [four-replica release results](benchmarks/cloudflare-2026-12-18-overload.json) include the pinned image digests, Rust binary checksums, generator timestamps, individual replica results, per-stage network counters, and the accuracy replay. Regenerate the capacity figure with `python scripts/audit/render_benchmark.py --capacity docs/benchmarks/cloudflare-2026-12-18-overload.json`.
