# Configuration

Core settings are read in [Config::from_env](../crates/firecrawl-types/src/config.rs). Feature modules (parse uploads, FoundationDB runtime, reconciler, LLM abstention/grounding and telemetry) read their own environment variables directly; the main ones are documented below. Compose supplies additional defaults through [docker-compose.yaml](../docker-compose.yaml).

## Build from source

Start Redis, then use the workspace's Rust toolchain to build the API and worker.

```sh
cargo build --release --locked --bin firecrawl-api --bin firecrawl-worker
export REDIS_URL=redis://127.0.0.1:6379
export FIRECRAWL_LOCAL_BROWSER=auto
```

Run `./target/release/firecrawl-api` and `./target/release/firecrawl-worker` in separate terminals with the same environment. Built-in rendering requires an installed Chrome or Chromium. An alternative is the standalone `firecrawl-browser` binary and `PLAYWRIGHT_MICROSERVICE_URL`. Native OCR requires Poppler and Tesseract. The Compose images include the browser and OCR packages in their respective services. For `/v2/search` without Compose, start RustXNG locally and set `SEARXNG_ENDPOINT=http://127.0.0.1:29483` (see [Search with RustXNG](#search-with-rustxng)).

### Core

| Variable | Default | Purpose |
| -------- | ------- | ------- |
| `PORT` | `3002` | Direct HTTP listen port. Compose publishes port 13092 on the host by default and uses 3002 internally. Existing .env files override the default. |
| `HOST` | `localhost` (compose: `0.0.0.0`) | Bind address |
| `API_PUBLISH_HOST` | `127.0.0.1` | Host interface for the API port published by Compose. Set an explicit address for clients on other machines. |
| `REDIS_URL` | unset | Redis for crawl state, team leases, upload quota and (unless FoundationDB NuQ is selected) BullMQ queues; still required when `NUQ_BACKEND=fdb` |
| `REDIS_RATE_LIMIT_URL` | unset | Checked by the admin health route; nothing is rate limited, as in self-hosted upstream |
| `PLAYWRIGHT_MICROSERVICE_URL` | unset | Browser service endpoint (compose: `http://playwright-service:3000/scrape`) |
| `LOGGING_LEVEL` | unset | `NONE`, `ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE` |
| `ENV` | unset | Environment tag (compose sets `local`) |

For a custom Rust browser service, set `RUSTCRAWL_BROWSER_EXTENSIONS=true` in the API and worker process environments to forward the extended selector, screenshot and viewport options. The bundled Compose endpoint enables these automatically. A third-party sidecar must support these fields. Set `JSON_GROUNDING_PROMPT=true` to opt into additional grounding instructions for JSON extraction for every team, or scope it with `JSON_GROUNDING_PROMPT_TEAM_IDS` (comma-separated) and `JSON_GROUNDING_PROMPT_ROLLOUT_PERCENT` (stable team hash share, `0`–`100`). This applies to the whole process and requires a configured model. It does not guarantee factual output.

### Optional scrape behavior

| Option | Behavior and limits |
| --- | --- |
| Markdown format object | Set `includeLinks` or `includeImages` to false to strip markup. `sourcePreference` controls the HTTP Accept header when the caller provides none. Restricting the source to `markdown-direct` when the server returns HTML produces HTTP 422. |
| Images format object | `detailed` adds `imageDetails`. Enrichment can include dimensions and heuristic classification. Visual deduplication checks shape, difference hash and mean color. The first 50 URLs are eligible for fetching with a shared budget of up to 12 seconds. Decoding is limited to 16,777,216 pixels and 5 MiB per image. Unsupported images can lack dimensions. File hosting returns a warning. |
| Network format object | Specify 1 to 10 HTTP(S) URL patterns in `urls`. The Rust browser returns at most 32 matching bodies, with 1 MiB per returned body and 4 MiB in aggregate. Oversized and unfinished responses can be omitted. URLs and bodies may contain private data. Restrict the patterns to the endpoints you need. |
| `includeFrames` | True includes accessible same-origin frame content. False excludes frame elements. Auto uses the default rendering path. |
| `dismissCookies` and `dismissPopups` | Remove matching modal elements on the transient page. No agreement or subscription is submitted. These heuristics can hide useful content. |
| `timeoutBehavior` | The default is `fail`. With `return-partial`, a completed requested output can survive timeout of a secondary transformation. Inspect `metadata.partial` and `metadata.timedOutFormats`. A primary timeout can still fail the scrape. |

Set `JSON_OPTIONAL_ABSTENTION_MODE` on both API and worker to `off` (default), `shadow` or `enforce`. `enforce` lets the model omit optional top-level string, integer and number fields: RustCrawl makes eligible fields nullable in the model request and strips only synthetic nulls from the result, while explicitly nullable fields and required fields remain untouched. `shadow` leaves the served result untouched and, for eligible requests sampled at `JSON_OPTIONAL_ABSTENTION_SHADOW_SAMPLE_RATIO` (default `0.01`, clamped to `0`–`1`), runs a detached candidate call with the widened schema and logs shape-only telemetry. Eligibility is fail-closed and blocks zero-data-retention, Safe Mode/lockdown, restricted data policy and unresolved org/database-auth requests. `off` sends no shadow requests.

The `date` filter for search includes both calendar bounds and excludes hits without a usable publication date. The endpoint may return an empty group when the configured provider supplies no dates. Live search providers can also time out.

### Concurrency

| Variable | Default | Purpose |
| -------- | ------- | ------- |
| `NUM_WORKERS_PER_QUEUE` | `8` | Jobs each worker process handles per queue |
| `CRAWL_CONCURRENT_REQUESTS` | `10` | Sizes the Compose browser service's open pages (`MAX_CONCURRENT_PAGES`); workers use `NUM_WORKERS_PER_QUEUE` |
| `MAX_CONCURRENT_JOBS` | `5` | Team-wide limit for queued scrape jobs across workers sharing Redis (`0` = unlimited) |
| `BROWSER_POOL_SIZE` | `5` | Pages the built-in browser keeps open at once |
| `API_LISTEN_BACKLOG` | `4096` | TCP listen backlog, subject to the OS limit |
| `API_MAX_ACTIVE_REQUESTS` | `256` | Active `/v2/scrape` and `/v2/search` requests combined, per API replica |
| `API_MAX_QUEUED_REQUESTS` | `1024` | Waiting requests per API replica (`0` disables waiting) |
| `API_QUEUE_TIMEOUT_MS` | `5000` | Maximum API admission wait |
| `BROWSER_MAX_QUEUED_PAGES` | `64` | Waiting page opens per browser process (`0` disables waiting) |
| `BROWSER_QUEUE_TIMEOUT_MS` | `5000` | Maximum wait for a browser page slot, within the scrape's remaining browser budget |
| `WORKER_PORT` | `3005` | Fallback worker ops port for `/health`, `/liveness` and `/metrics` (not published). Ops endpoints bind `WORKER_OPS_HOST` (default `127.0.0.1`), with `WORKER_OPS_PORT` override and optional `WORKER_OPS_TOKEN` bearer protection for `/metrics`. |

When the API or browser waiting queue fills or an admission deadline expires, the caller receives HTTP 503 with `Retry-After`. Health and job-status routes bypass the scrape and search admission queue. The API admission wait precedes the request's scrape or search timeout.

Worker and reconciler ops endpoints bind to `WORKER_OPS_HOST` (default `127.0.0.1`), with `WORKER_OPS_PORT` overriding the role port (`WORKER_PORT`/`NUQ_RECONCILER_WORKER_PORT`). `/health` and `/liveness` are unauthenticated and cheap; `/metrics` (and the reconciler's `/ready`) require `Authorization: Bearer $WORKER_OPS_TOKEN` when `WORKER_OPS_TOKEN` is set, and probe results are cached for about one second. Binding a non-loopback host without a token logs a warning.

### Feature backends

| Variable | Default | Purpose |
| -------- | ------- | ------- |
| `OPENAI_API_KEY` / `OPENAI_BASE_URL` / `MODEL_NAME` | unset | LLM features (JSON extraction, summary) via an OpenAI-compatible API |
| `OLLAMA_BASE_URL` | unset | Use Ollama instead of OpenAI |
| `SEARXNG_ENDPOINT` / `SEARXNG_ENGINES` / `SEARXNG_CATEGORIES` | compose: `http://rustxng:29483` | SearXNG-compatible search backend for `/v2/search` (RustXNG by default in Compose) |
| `RUSTXNG_PROFILE` | compose: `standard` | RustXNG provider profile (`standard`, `clean`, `full`); read by Compose when starting the `rustxng` service |
| `BULL_AUTH_KEY` / `BULL_AUTH_KEY_PREVIOUS` | unset | Enables key-protected admin routes |
| `PROXY_SERVER` / `PROXY_USERNAME` / `PROXY_PASSWORD` | unset | Proxy for scraping, pages in the browser included (`http://` only) |
| `FIRECRAWL_LOCAL_BROWSER` | unset | `auto` or `always` enables the built-in Chrome engine when no browser service is configured |
| `FIRECRAWL_CHROME_PATH` | found automatically | Chrome or Chromium to use |
| `CHROME_NO_SANDBOX` | `false` (`true` in the browser image) | Runs Chrome without its sandbox; only for containers |
| `BLOCK_MEDIA` | unset | Block media requests in playwright-service to save proxy bandwidth |
| `WIKIPEDIA_ENTERPRISE_USERNAME` / `WIKIPEDIA_ENTERPRISE_PASSWORD` | unset | Scrapes Wikimedia sites through their Enterprise API (free account) |
| `RESTRICTED_COUNTRIES` | unset | ISO codes whose callers may not send `headers` or `actions` |
| `GEOIP_COUNTRY_DB` | unset (set in the image) | Country MMDB file `RESTRICTED_COUNTRIES` needs |
| `EXPRESS_TRUST_PROXY` | `0` | Reverse proxies in front of the API to trust for `X-Forwarded-For` country lookup and for `X-Forwarded-Proto`/`X-Forwarded-Host` when building the local parse-upload base URL fallback (`0` trusts only `Host`/scheme) |
| `RUSTCRAWL_PDF_OUTPUT` | `markdown` | `source` uses source-order text for eligible text PDFs, up to 1,000 pages or the requested lower limit. Markdown preserves inferred headings and tables. OCR and fallback parsing use their own output. |
| `OCR_LANGUAGES` | `eng` | Tesseract languages for scanned PDFs and raster images, e.g. `eng+urd` |
| `IMAGE_OCR_ENABLED` | `false` | Enable local OCR for supported raster-image scrape URLs and parse uploads. Requires Tesseract and the requested language packs. |
| `FORCED_ENGINE_DOMAINS` | unset | JSON map of domains to the engine(s) that must scrape them |
| `PARSE_UPLOAD_STORAGE_DRIVER` | `local` | Parse upload storage driver: `local`, `s3`, or a host-registered driver name (see [Parse uploads](#parse-uploads)) |

### Webhooks, scrape tuning, testing, telemetry

| Variable | Default | Purpose |
| -------- | ------- | ------- |
| `SELF_HOSTED_WEBHOOK_URL` / `SELF_HOSTED_WEBHOOK_HMAC_SECRET` | unset | Webhook for finished crawl/batch jobs, HMAC-signed |
| `ALLOW_LOCAL_WEBHOOKS` | `false` | Allow webhooks **and scrapes** to reach localhost / private addresses |
| `SCRAPEURL_ENGINE_WATERFALL_DELAY_MS` | `0` | Delay between engine attempts in the waterfall |
| `SCRAPE_MAX_ATTEMPTS` | `6` | Max engine attempts per scrape |
| `SCRAPE_MAX_FEATURE_TOGGLES` / `SCRAPE_MAX_FEATURE_REMOVALS` | `3` / `3` | Retry-tracker limits for feature toggling |
| `JOB_LOCK_EXTEND_INTERVAL` / `JOB_LOCK_EXTENSION_TIME` | `10000` / `60000` | Job lock renewal (ms) |
| `TEST_API_KEY` | unset | Bearer key the API requires when set |
| `TEST_SUITE_SELF_HOSTED` | `false` | Test-suite marker |
| `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_SERVICE_NAME` | unset | OTLP trace export |

`.env.example` is the commented template; compose interpolates from a `.env`
file next to `docker-compose.yaml`.

## Health checks and worker replicas

Use `GET /health/liveness` to check that the API can respond. `GET /health/readiness` sends a write to the crawl-state Redis (`bull:firecrawl:readiness`, expiring after five seconds) with a one-second deadline. When the FoundationDB queue is selected (`NUQ_BACKEND=fdb` or a non-empty `FDB_CLUSTER_FILE`), readiness checks the FDB queue first (one-second deadline) and then the Redis crawl store. Readiness returns HTTP 503 with `{"status":"unready","dependency":"fdb"}` or `{"status":"unready","dependency":"redis"}` when the corresponding dependency fails; Redis is unready when unreachable, read-only, or unable to write the readiness key. A replicated deployment should point `REDIS_URL` at a stable endpoint that routes to the writable primary.

Workers in one deployment should use the same Redis database and `MAX_CONCURRENT_JOBS` value. Every replica must run a release that uses Redis leases to participate in the same team limit. The limit applies to queued scrape jobs handled by those workers on either queue backend.

## Search with RustXNG

Docker Compose builds the pinned RustXNG `v0.41.0` source included in `vendor/rustxng` and sets `SEARXNG_ENDPOINT=http://rustxng:29483` for the API. RustXNG is a Rust metasearch engine with a SearXNG-compatible JSON API. The API's existing SearXNG provider talks to it directly, and DuckDuckGo remains the web-search fallback while the request budget allows.

RustXNG profiles (`RUSTXNG_PROFILE`, default `standard`):

| Profile | Sources |
| ------- | ------- |
| `standard` | 35 keyless open APIs, RSS and JSON providers (Wikimedia, GitHub, Stack Overflow, arXiv, Crossref, Europe PMC, MWMBL, crates.io and others) |
| `clean` | Local crawl and Wikipedia-dump indexes only; no external search requests |
| `full` | Adds HTML providers whose terms restrict automated access; review RustXNG's provider ledger before enabling |

The RustCrawl search client sends RustXNG's additive query parameters when they apply: `max_results`, `include_domains`, `exclude_domains` and `time_range` (mapped from `tbs` values `qdr:d|w|m|y`). A stock SearXNG instance ignores unknown parameters, so pointing `SEARXNG_ENDPOINT` at an external SearXNG service still works.

To run without Compose, use a RustXNG release binary or build the pinned source checkout in `vendor/rustxng`:

```sh
cargo build --release --locked --manifest-path vendor/rustxng/Cargo.toml
./vendor/rustxng/target/release/rustxng --profile standard --bind 127.0.0.1 --port 29483
export SEARXNG_ENDPOINT=http://127.0.0.1:29483
```

See [docs/RUSTXNG.md](RUSTXNG.md) for the integration contract, profiles, and verification commands.

## Parse uploads

`POST /v2/parse/upload-url` requires a shared signing secret and selects a
storage driver:

| Variable | Default | Meaning |
| --- | --- | --- |
| `PARSE_UPLOAD_REF_SECRET` | unset | HMAC-SHA256 secret for signed `uploadRef` values. `/v2/parse/upload-url` returns HTTP 503 with code `PARSE_UPLOAD_REF_SECRET_MISSING` when unset; upload-ref parses and direct uploads fail without it. Use the same value on every API replica. |
| `PARSE_UPLOAD_PUBLIC_BASE_URL` | unset | Base URL for the `uploadUrl` returned by `/v2/parse/upload-url` when the `local` driver is selected (a trailing `/` is trimmed). When unset, the URL is built from `Host`; `X-Forwarded-Proto`/`X-Forwarded-Host` are honored only when `EXPRESS_TRUST_PROXY` is greater than zero. The `s3` driver returns its presigned endpoint URL instead. |
| `PARSE_UPLOAD_STORAGE_DRIVER` | `local` | `local`, `s3`, or a host-registered external driver name (see below). |

Staged uploads are limited to 50 MiB and upload references expire after ten
minutes (both fixed constants). `PUT /v2/parse/upload/{uploadId}` verifies the
signed reference, driver and team before reading the request body.

### External staged upload storage

A Rust host embedding the server can register a trusted external driver through
`firecrawl_server::parse::install_parse_upload_driver` before serving requests.
Set `PARSE_UPLOAD_STORAGE_DRIVER` to that registered name (or to the built-in
`s3` driver described below) and provision the same signing configuration on
every API replica that uses it. The driver supplies the upload target, reads
the staged object with the specified byte bound and deletes it after parsing.
The driver must enforce object expiry and make deletion idempotent. The API
applies a ten-second deadline to each driver operation and retries transient
object-store failures. The standalone API provides the `local` driver by
default. Server startup rejects an explicitly selected driver if it has not
been registered or if its configuration is incomplete; for the built-in S3
driver the startup error names the missing or invalid `PARSE_UPLOAD_S3_*`
variable.

### Built-in S3-compatible driver

`PARSE_UPLOAD_STORAGE_DRIVER=s3` enables presigned PUT staging (and direct API
PUT proxying through `PUT /v2/parse/upload/{uploadId}`) against AWS S3,
Cloudflare R2, MinIO or any S3-compatible endpoint using AWS Signature
Version 4:

| Variable | Default | Meaning |
| --- | --- | --- |
| `PARSE_UPLOAD_S3_BUCKET` | required | Bucket name (validated: 3-63 lowercase letters, digits, dots or hyphens, starting/ending alphanumeric, no `..`) |
| `PARSE_UPLOAD_S3_REGION` | `us-east-1` | SigV4 region (`auto` for Cloudflare R2); validated as 1-64 lowercase letters, digits or hyphens |
| `PARSE_UPLOAD_S3_ENDPOINT` | unset | Custom `http(s)` endpoint; enables path-style URLs (R2, MinIO, local mock). Non-loopback hosts must use `https` unless `PARSE_UPLOAD_S3_ALLOW_INSECURE=true`. |
| `PARSE_UPLOAD_S3_ALLOW_INSECURE` | `false` | Allows plaintext `http` to non-loopback S3 endpoints (sends SigV4 credentials in clear text; avoid outside trusted networks) |
| `PARSE_UPLOAD_S3_ACCESS_KEY_ID` | required | Access key id |
| `PARSE_UPLOAD_S3_SECRET_ACCESS_KEY` | required | Secret access key (redacted in `Debug`) |
| `PARSE_UPLOAD_S3_SESSION_TOKEN` | unset | Optional session token (query or signed headers) |
| `PARSE_UPLOAD_S3_URL_TTL_SECONDS` | `600` | Presigned PUT lifetime, 1..=604800, also bounded by `uploadRef` expiry |
| `PARSE_UPLOAD_S3_REQUEST_TIMEOUT_MS` | `3000` | Per-attempt HTTP timeout |
| `PARSE_UPLOAD_S3_MAX_ATTEMPTS` | `3` | Total attempts, 1..=5 |
| `PARSE_UPLOAD_S3_RETRY_BASE_DELAY_MS` | `100` | Exponential backoff base, max 5000 |

Mock-server and botocore SigV4 reference-vector tests cover the driver; live
Cloudflare R2/AWS S3 verification requires credentials with bucket write
access. Upstream's cloud-only GCS driver is not registered and is rejected at
startup.

## FoundationDB NuQ backend and diagnostics

The native Linux build (`fdb-native` feature on `firecrawl-worker` and
`firecrawl-server`) can run the API and worker on the FoundationDB NuQ backend.
Redis remains required for crawl state, team concurrency leases, the
`crawl-job-done-repair` hash and upload quota even when FDB is selected; the
FDB backend replaces only the queue transport. The reconciler binary always
connects to Redis for crawl state and runs the FDB queue sweep only when FDB is
selected.

| Variable | Default | Meaning |
| --- | --- | --- |
| `NUQ_BACKEND` | unset | Set to `fdb` (case-insensitive) to select the FoundationDB NuQ queue. Any other value keeps the Redis BullMQ queue unless `FDB_CLUSTER_FILE` is non-empty. |
| `FDB_CLUSTER_FILE` | native default | Non-empty path selects the FDB backend even without `NUQ_BACKEND=fdb`. Also passed to the native client as the cluster file; when unset the FoundationDB client uses its default cluster file. |
| `NUQ_FDB_READY_SHARDS` | `2048` | Ready-shard count (positive integer); must match the deployed queues. |
| `NUQ_FDB_TIME_BUCKETS` | `16` | Time-bucket count (positive integer); must match the deployed queues. |
| `NUQ_FDB_TIMEOUT_MS` | `2000` | FoundationDB operation timeout in milliseconds (positive integer); read by the API, worker and reconciler when they open the FDB backend. |
| `NUQ_RECONCILER_INTERVAL_MS` | `60000` | `firecrawl-reconciler` loop interval in milliseconds (positive integer). |
| `NUQ_RECONCILER_WORKER_PORT` | `3012` | Fallback `firecrawl-reconciler` ops port (see `WORKER_OPS_HOST`/`WORKER_OPS_PORT`/`WORKER_OPS_TOKEN`; `/ready` requires the token when set). |
| `NUQ_FDB_DIAGNOSTIC_TIMEOUT_MS` | `2000` | Deadline for the `firecrawl-nuq-fdb` diagnostic executable only; not read by the worker. |

Invalid or non-positive values fall back to the default for `NUQ_FDB_*`
(except the diagnostic variable), `NUQ_RECONCILER_INTERVAL_MS` and an invalid
`NUQ_RECONCILER_WORKER_PORT`.

Selecting FDB without a native build fails startup explicitly instead of
silently opening Redis. The runtime starts the `scrape` and `crawl_finished`
queue instances, cached read-version health checks (one-second timeout,
five-second cache), `firecrawl_nuq_fdb_*` and `nuq_fdb_queue_*` metrics, a
periodic sweeper, and the key-protected `/admin/ops/nuq-fdb-metrics` route;
`/health/readiness` checks FDB before Redis. The FDB worker serves `/health`,
`/liveness` and `/metrics` on `WORKER_OPS_HOST:WORKER_OPS_PORT` (falling back
to `WORKER_PORT`, default loopback), with `WORKER_OPS_TOKEN` protecting
`/metrics` and a short metrics cache to limit backend work. Other FDB timings (90-second lease,
15-second renew, one-second sweep, polling backoff and the five-minute maximum
delay) are fixed constants.

The separate `firecrawl-reconciler` binary (build it with
`cargo build --release --locked --bin firecrawl-reconciler`) drains the durable
`crawl-job-done-repair` hash, reconciles team leases and runs the FDB queue
sweep. Its loop interval defaults to 60 seconds and its HTTP endpoints
`/health`, `/ready` and `/metrics` listen on `WORKER_OPS_HOST` and
`WORKER_OPS_PORT` (falling back to `NUQ_RECONCILER_WORKER_PORT`, default
`3012`); `/ready` checks the Redis crawl store and, when FDB is selected, FDB
health, with a one-second deadline and one-second cache. A failure to bind the
reconciler HTTP port is logged and the reconciliation loop still runs.

The native diagnostic executable in `firecrawl-nuq-fdb` can check readiness,
inspect a NuQ job snapshot, and exercise standalone and grouped enqueue, claim,
renew, finalize, external results, admission/promotion gates, slots, sweeper
passes and group metadata/cancellation. The write commands change the selected
database. Use the queue's configured shard and time bucket counts. The
diagnostic deadline defaults to two seconds and can be set with
`NUQ_FDB_DIAGNOSTIC_TIMEOUT_MS` (invalid values abort startup).

```sh
docker build --platform linux/amd64 -f crates/firecrawl-nuq-fdb/Dockerfile -t rustcrawl-nuq-diagnostics:local .
python scripts/audit/probe_nuq_fdb.py
```

The probe creates a disposable FoundationDB cluster and stops it when it exits.
Add `--with-original` after pulling the pinned image in the probe to exercise
original-to-Rust and Rust-to-original queue interoperability. A live native
API-to-worker HTTP end-to-end check (`python scripts/audit/fdb_e2e.py`) runs
the Linux `fdb-native` binaries against disposable FDB + Redis and passes all
7 steps (health, duplicate enqueue, `/v2/scrape`, FDB scrape job, `/v2/crawl`,
`/v2/batch/scrape`, admin FDB metrics).
