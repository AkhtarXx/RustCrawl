# Capacity and overload testing

The 18 December 2026 capacity run used one private four-vCPU Cloudflare Linux runner with a 12 GiB memory limit. It compared source-built RustCrawl `d4e2db7` with the same pinned self-hosted Firecrawl and browser images as the [paired release replay](BENCHMARKS.md). The API and browser launchers inherited the same 65,536-file-descriptor limit. The network namespace had loopback only. A controlled backend provided search results, so the load run measured the search API path without sending traffic to public search providers.

The scrape fixture checked a unique marker in every response. The workload included ordinary HTML, delayed origins, tables, and roughly 400 KiB pages with a required end marker. The browser profile required JavaScript-rendered text. The mixed profile included 10% search and 2% rendering requests. A valid search response had four distinct, correctly labeled fixture results. Each API request had a 30-second budget, and the load client allowed 35 seconds. Reported p99 includes failed requests. Client concurrency counts offered in-flight requests. Origin concurrency and actual successful throughput are recorded separately.

## Burst results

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

## Sustained mixed load

With 1,000 clients and a 60-second submission window, RustCrawl completed **77,358/77,653** valid results, including the drain period. Firecrawl completed **6,138/6,446**. Valid throughput over each full measured interval was **834.37/s** and **85.89/s**, respectively. All **295** RustCrawl failures were browser timeouts. RustCrawl's p95 was **846 ms** and p99 was **35.02 s**, reflecting the difference between the common HTTP path and the browser queue. Both readiness endpoints recovered after the stage.

## Fixed-volume test

Both stacks completed **100,000/100,000** HTTP scrapes with a maximum of 256 in-flight requests. Each stack returned all 1,000 large pages, all 15,000 delayed pages, and every table and ordinary HTML response.

| Metric | Firecrawl | RustCrawl |
| --- | ---: | ---: |
| Completion time | 514.677 s | 45.405 s |
| Valid responses/s | 194.30 | 2,202.38 |
| p95 | 1,546.65 ms | 288.80 ms |
| p99 | 1,625.26 ms | 315.52 ms |
| Mean runner CPU usage | 1.72 cores | 3.63 cores |

## Bottlenecks to verify next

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
