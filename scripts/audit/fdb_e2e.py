#!/usr/bin/env python3
"""Live FoundationDB end-to-end check for the RustCrawl API and worker.

Starts a disposable FoundationDB 7.3 cluster, Redis and a static target site
on a private Docker network, builds (or reuses) the Linux amd64 image with the
`fdb-native` API, worker and NuQ diagnostic binaries, runs the API and worker
against FoundationDB and drives real HTTP requests:

1. `/health`, `/health/readiness`, worker `/health` and `/metrics`.
2. The native `FdbQueueClient::enqueue` duplicate contract through the
   `firecrawl-nuq-fdb enqueue-unique` diagnostic command.
3. `POST /v2/scrape` (the upstream synchronous, in-process scrape path).
4. A scrape job written straight into the FoundationDB `scrape` queue, claimed
   and finished by the FDB worker, then read back through
   `GET /v2/scrape/{jobId}`.
5. `POST /v2/crawl` -> FDB kickoff/sitemap/page jobs -> FDB worker -> Redis
   crawl completion, verified through `GET /v2/crawl/{id}`, the FDB group
   record and `/admin/ops/nuq-fdb-metrics`.
6. `POST /v2/batch/scrape` -> FDB page jobs -> FDB worker -> completion,
   verified through `GET /v2/batch/scrape/{id}`.

Everything is removed on exit unless `--keep` is passed.
"""
import argparse
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
FDB_IMAGE = (
    "foundationdb/foundationdb@sha256:"
    "ac1d17084ca3f245d963168b9fc9abe8b38c747dad6fbcb2ee7390b06353a35a"
)
REDIS_IMAGE = "redis:alpine"
SITE_IMAGE = "python:3.11-slim-trixie"
DOCKERFILE = Path(__file__).resolve().with_name("fdb_e2e.Dockerfile")

HOME_HTML = """<!doctype html>
<html><head><title>FDB E2E Home</title></head>
<body><h1>FoundationDB E2E</h1>
<p>Hello from the FoundationDB end-to-end target page.</p>
<p><a href="/page2.html">Second page</a></p></body></html>
"""
PAGE2_HTML = """<!doctype html>
<html><head><title>FDB E2E Page 2</title></head>
<body><h1>Second page</h1>
<p>Linked page discovered by the crawl worker.</p></body></html>
"""


class StepFailure(RuntimeError):
    pass


def docker(*args, check=True, input_text=None, timeout=120):
    try:
        result = subprocess.run(
            ["docker", *args],
            capture_output=True,
            text=True,
            input=input_text,
            timeout=timeout,
            encoding="utf-8",
            errors="replace",
        )
    except subprocess.TimeoutExpired as error:
        raise StepFailure(f"docker {' '.join(args[:5])} timed out after {timeout}s") from error
    if check and result.returncode:
        raise StepFailure(
            f"docker {' '.join(args[:6])} failed ({result.returncode}):\n"
            f"{result.stderr.strip()}\n{result.stdout.strip()}"
        )
    return result


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def uuid7():
    """A UUIDv7 string; the v2 status routes require version 7 job ids."""
    millis = int(time.time() * 1000) & ((1 << 48) - 1)
    rand = int.from_bytes(os.urandom(10), "big")
    rand_a = (rand >> 62) & 0xFFF
    rand_b = rand & ((1 << 62) - 1)
    value = (millis << 80) | (0x7 << 76) | (rand_a << 64) | (0b10 << 62) | rand_b
    text = f"{value:032x}"
    return f"{text[0:8]}-{text[8:12]}-{text[12:16]}-{text[16:20]}-{text[20:32]}"


_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def http(method, url, body=None, headers=None, timeout=60):
    data = None if body is None else json.dumps(body).encode("utf-8")
    request = urllib.request.Request(
        url,
        data=data,
        method=method,
        headers={"Content-Type": "application/json", **(headers or {})},
    )
    try:
        with _OPENER.open(request, timeout=timeout) as response:
            return response.status, response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode("utf-8", "replace")


def http_json(method, url, body=None, headers=None, timeout=60):
    status, text = http(method, url, body=body, headers=headers, timeout=timeout)
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        parsed = None
    return status, parsed, text


def wait_for(description, probe, timeout=90, interval=0.5):
    deadline = time.monotonic() + timeout
    last_error = None
    while time.monotonic() < deadline:
        try:
            value = probe()
            if value:
                return value
        except Exception as error:  # noqa: BLE001 - probe keeps polling
            last_error = error
        time.sleep(interval)
    detail = f" (last error: {last_error})" if last_error else ""
    raise StepFailure(f"timed out after {timeout}s waiting for {description}{detail}")


def tail_logs(container, lines=50):
    result = docker("logs", "--tail", str(lines), container, check=False)
    return (result.stdout + result.stderr).strip()


def container_state(name):
    result = docker("inspect", "-f", "{{.State.Status}}", name, check=False)
    return result.stdout.strip() if result.returncode == 0 else "missing"


def print_step(name, ok, detail=""):
    mark = "PASS" if ok else "FAIL"
    suffix = f" - {detail}" if detail else ""
    print(f"[{mark}] {name}{suffix}", flush=True)


def run(args):
    image = args.image
    prefix = f"fdb-e2e-{uuid.uuid4().hex[:8]}"
    network = prefix
    fdb = f"{prefix}-fdb"
    redis = f"{prefix}-redis"
    site = f"{prefix}-site"
    api = f"{prefix}-api"
    worker = f"{prefix}-worker"
    api_key = "fdb-e2e-key"
    admin_key = "fdb-e2e-admin"
    api_port = args.api_port or free_port()
    worker_port = args.worker_port or free_port()
    base = f"http://127.0.0.1:{api_port}"
    worker_base = f"http://127.0.0.1:{worker_port}"
    auth = {"Authorization": f"Bearer {api_key}"}
    admin_auth = {"Authorization": f"Bearer {admin_key}"}
    containers = []
    created_network = False
    results = []

    def step(name, fn):
        try:
            detail = fn()
            print_step(name, True, detail or "")
            results.append((name, True, detail or ""))
            return True
        except Exception as error:  # noqa: BLE001 - report every step
            print_step(name, False, str(error))
            results.append((name, False, str(error)))
            return False

    tmp = Path(tempfile.mkdtemp(prefix="rustcrawl-fdb-e2e-"))
    logs_dir = Path(args.logs_dir) if args.logs_dir else tmp / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)

    try:
        if not args.skip_build:
            started = time.monotonic()
            print(f"Building {image} from {DOCKERFILE} (repo {REPO_ROOT})...", flush=True)
            build = docker(
                "build",
                "--platform",
                "linux/amd64",
                "-f",
                str(DOCKERFILE),
                "-t",
                image,
                str(REPO_ROOT),
                check=False,
                timeout=None,
            )
            if build.returncode:
                (logs_dir / "docker-build.log").write_text(
                    build.stdout + "\n" + build.stderr, encoding="utf-8"
                )
                raise StepFailure(
                    f"docker build failed ({build.returncode}); see {logs_dir / 'docker-build.log'}\n"
                    + "\n".join((build.stdout + build.stderr).splitlines()[-30:])
                )
            print(f"Built {image} in {time.monotonic() - started:.1f}s", flush=True)
        else:
            inspect = docker("image", "inspect", image, check=False)
            if inspect.returncode:
                raise StepFailure(f"image {image} is missing; run without --skip-build first")

        # --- disposable infrastructure -------------------------------------
        docker("network", "create", network)
        created_network = True

        site_dir = tmp / "site"
        site_dir.mkdir()
        (site_dir / "index.html").write_text(HOME_HTML, encoding="utf-8")
        (site_dir / "page2.html").write_text(PAGE2_HTML, encoding="utf-8")
        docker(
            "run", "-d", "--network", network, "--name", site,
            "--network-alias", "site.test",
            "--mount", f"type=bind,source={site_dir},target=/site,readonly",
            "--entrypoint", "python3", SITE_IMAGE,
            "-m", "http.server", "8080", "--directory", "/site",
        )
        containers.append(site)

        docker(
            "run", "-d", "--network", network, "--name", redis,
            "--network-alias", "redis", REDIS_IMAGE,
        )
        containers.append(redis)
        wait_for(
            "Redis PING",
            lambda: docker("exec", redis, "redis-cli", "ping").stdout.strip() == "PONG",
            timeout=30,
        )

        fdb_script = (
            'ip=$(hostname -i | awk \'{print $1}\'); '
            'printf "disposable:test@%s:4500\\n" "$ip" > /var/fdb/fdb.cluster; '
            'exec fdbserver --cluster-file /var/fdb/fdb.cluster '
            '--listen-address "$ip:4500" --public-address "$ip:4500" '
            "--datadir /var/fdb/data --logdir /var/fdb/logs"
        )
        docker(
            "run", "-d", "--platform", "linux/amd64", "--network", network,
            "--name", fdb, "--network-alias", "fdb",
            "--entrypoint", "/bin/sh", FDB_IMAGE, "-ec", fdb_script,
        )
        containers.append(fdb)
        for attempt in range(15):
            configured = docker(
                "exec", fdb, "fdbcli", "--timeout", "8", "--exec",
                "configure new single memory", check=False,
            )
            if configured.returncode == 0:
                break
            time.sleep(1)
        else:
            raise StepFailure("failed to configure disposable FoundationDB")

        def fdb_available():
            result = docker(
                "exec", fdb, "fdbcli", "--timeout", "8", "--exec", "status json",
                check=False,
            )
            if result.returncode:
                return False
            try:
                status = json.loads(result.stdout)
            except json.JSONDecodeError:
                return False
            return bool(status.get("client", {}).get("database_status", {}).get("available"))

        wait_for("FoundationDB availability", fdb_available, timeout=45)
        cluster_file = tmp / "fdb.cluster"
        docker("cp", f"{fdb}:/var/fdb/fdb.cluster", str(cluster_file))
        if "4500" not in cluster_file.read_text(encoding="utf-8"):
            raise StepFailure("cluster file does not name the FDB coordinator")
        print(f"Infrastructure ready on network {network}; cluster file: {cluster_file.read_text().strip()}", flush=True)

        def diag(*cmd, payload=None, check=True):
            return docker(
                "run", "--rm", "-i", "--platform", "linux/amd64",
                "--network", network,
                "--mount", f"type=bind,source={cluster_file},target=/run/fdb.cluster,readonly",
                "-e", "FDB_CLUSTER_FILE=/run/fdb.cluster",
                "-e", "NUQ_FDB_DIAGNOSTIC_TIMEOUT_MS=8000",
                image, "firecrawl-nuq-fdb", *cmd,
                input_text=None if payload is None else json.dumps(payload),
                check=check,
            )

        def start_service(name, binary, env, host_port, container_port):
            command = ["run", "-d", "--platform", "linux/amd64", "--network", network,
                       "--name", name,
                       "--mount", f"type=bind,source={cluster_file},target=/run/fdb.cluster,readonly",
                       "-p", f"127.0.0.1:{host_port}:{container_port}"]
            for key, value in env.items():
                command += ["-e", f"{key}={value}"]
            command += [image, binary]
            docker(*command)
            containers.append(name)

        common_env = {
            "REDIS_URL": "redis://redis:6379",
            "NUQ_BACKEND": "fdb",
            "FDB_CLUSTER_FILE": "/run/fdb.cluster",
            "NUQ_FDB_READY_SHARDS": "8",
            "NUQ_FDB_TIME_BUCKETS": "4",
            "NUQ_FDB_TIMEOUT_MS": "5000",
            "ALLOW_LOCAL_WEBHOOKS": "true",
            "LOGGING_LEVEL": "info",
            "RUST_LOG": "info,firecrawl_worker=debug,firecrawl_server=debug",
        }
        start_service(
            api, "firecrawl-api",
            {
                **common_env,
                "HOST": "0.0.0.0",
                "PORT": "3002",
                "TEST_API_KEY": api_key,
                "BULL_AUTH_KEY": admin_key,
            },
            api_port, 3002,
        )
        start_service(
            worker, "firecrawl-worker",
            {
                **common_env,
                "HOST": "0.0.0.0",
                "WORKER_OPS_HOST": "0.0.0.0",
                "WORKER_PORT": "3005",
                "MAX_CONCURRENT_JOBS": "4",
                "NUM_WORKERS_PER_QUEUE": "2",
            },
            worker_port, 3005,
        )

        # --- step: infrastructure / health ---------------------------------
        def check_health():
            wait_for(
                "API /health",
                lambda: http("GET", f"{base}/health")[0] == 200,
                timeout=60,
            )
            status, _, text = http_json("GET", f"{base}/health/readiness")
            if status != 200:
                raise StepFailure(f"/health/readiness -> {status}: {text}")
            wait_for(
                "worker /health",
                lambda: http("GET", f"{worker_base}/health")[0] == 200,
                timeout=60,
            )
            metrics = http("GET", f"{worker_base}/metrics")
            if metrics[0] != 200 or "firecrawl_nuq_fdb_worker_jobs_claimed_total" not in metrics[1]:
                raise StepFailure(f"worker /metrics missing FDB counters: {metrics[0]}")
            if 'nuq_fdb_queue_scrape_job_count{status="queued"}' not in metrics[1]:
                raise StepFailure("worker /metrics missing FDB queue gauges")
            return f"API readiness 200, worker /health 200, worker /metrics 200"

        if not step("health: API readiness + worker FDB health/metrics", check_health):
            raise StepFailure("API/worker did not become healthy")

        # --- step: duplicate enqueue contract ------------------------------
        def check_duplicate_contract():
            queue_cfg = {
                "queue": "e2e_dup_check",
                "readyShards": 1,
                "buckets": 1,
                "teamPendingShards": 1,
                "hasGroups": False,
            }
            payload = {
                "queue": queue_cfg,
                "gate": {"teamLimit": None, "queueCap": 100},
                "jobs": [{
                    "id": "dup-job-1",
                    "data": {"marker": "first"},
                    "options": {"priority": 0},
                }],
            }
            first = json.loads(diag("enqueue-unique", payload=payload).stdout)
            if first.get("inserted") is not True:
                raise StepFailure(f"first enqueue-unique -> {first}")
            changed = json.loads(json.dumps(payload))
            changed["jobs"][0]["data"] = {"marker": "second"}
            second = json.loads(diag("enqueue-unique", payload=changed).stdout)
            if second.get("inserted") is not False:
                raise StepFailure(f"duplicate enqueue-unique -> {second}")
            stored = json.loads(diag("get-job", "e2e_dup_check", "dup-job-1").stdout)
            if stored.get("data", {}).get("marker") != "first":
                raise StepFailure(f"duplicate overwrote stored job: {stored}")
            return "first=true, duplicate=false, stored payload unchanged"

        step("native enqueue duplicate contract", check_duplicate_contract)

        # --- step: synchronous /v2/scrape ----------------------------------
        def check_sync_scrape():
            status, body, text = http_json(
                "POST", f"{base}/v2/scrape",
                body={"url": "http://site.test:8080/", "formats": ["markdown"]},
                headers=auth,
            )
            if status != 200 or not body or body.get("success") is not True:
                raise StepFailure(f"/v2/scrape -> {status}: {text[:400]}")
            markdown = (body.get("data") or {}).get("markdown") or ""
            if "FoundationDB E2E" not in markdown:
                raise StepFailure(f"/v2/scrape markdown missing target text: {markdown[:200]!r}")
            return "200, markdown contains target heading (in-process scrape path)"

        step("POST /v2/scrape (synchronous API path)", check_sync_scrape)

        # --- step: direct FDB job -> worker -> /v2/scrape/{jobId} ----------
        def check_fdb_scrape_job():
            job_id = uuid7()
            scrape_queue = {
                "queue": "scrape",
                "readyShards": 8,
                "buckets": 4,
                "teamPendingShards": 1,
                "hasGroups": True,
                "finishedQueue": "crawl_finished",
                "leaseMs": 90000,
            }
            job_data = {
                "mode": "single_urls",
                "url": "http://site.test:8080/page2.html",
                "scrapeOptions": {"formats": ["markdown"]},
                "internalOptions": {
                    "teamId": "bypass",
                    "unnormalizedSourceURL": "http://site.test:8080/page2.html",
                },
                "team_id": "bypass",
                "origin": "api",
            }
            payload = {
                "queue": scrape_queue,
                "gate": {"teamLimit": None, "queueCap": 1000},
                "jobs": [{
                    "id": job_id,
                    "data": job_data,
                    "options": {"priority": 1, "ownerId": "bypass", "zeroDataRetention": False},
                }],
            }
            inserted = json.loads(diag("enqueue-unique", payload=payload).stdout)
            if inserted.get("inserted") is not True:
                raise StepFailure(f"enqueue into scrape queue -> {inserted}")

            def completed():
                code, body, _ = http_json("GET", f"{base}/v2/scrape/{job_id}", headers=auth)
                if code == 200 and body and body.get("success") is True:
                    return body
                return None

            body = wait_for(f"FDB scrape job {job_id} completion", completed, timeout=args.timeout)
            markdown = (body.get("data") or {}).get("markdown") or ""
            if "Linked page discovered by the crawl worker" not in markdown:
                raise StepFailure(f"unexpected document markdown: {markdown[:200]!r}")
            stored = json.loads(diag("get-job", "scrape", job_id).stdout)
            if stored.get("status") != "completed":
                raise StepFailure(f"FDB job status is {stored.get('status')}")
            return f"job {job_id}: FDB queued -> worker completed -> GET /v2/scrape/{{jobId}} 200"

        step("FDB queue -> FDB worker -> GET /v2/scrape/{jobId}", check_fdb_scrape_job)

        # --- step: /v2/crawl through the FDB queue -------------------------
        crawl_id = {"value": None}

        def check_crawl():
            status, body, text = http_json(
                "POST", f"{base}/v2/crawl",
                body={
                    "url": "http://site.test:8080/",
                    "limit": 2,
                    "sitemap": "skip",
                    "ignoreRobotsTxt": True,
                    "scrapeOptions": {"formats": ["markdown"]},
                },
                headers=auth,
            )
            if status != 200 or not body or body.get("success") is not True:
                raise StepFailure(f"/v2/crawl -> {status}: {text[:400]}")
            crawl_id["value"] = body["id"]

            def finished():
                code, state, _ = http_json(
                    "GET", f"{base}/v2/crawl/{crawl_id['value']}", headers=auth,
                )
                if code != 200 or not state:
                    return None
                if state.get("status") in ("completed", "failed", "cancelled"):
                    return state
                return None

            state = wait_for(
                f"crawl {crawl_id['value']} completion", finished, timeout=args.timeout,
            )
            if state.get("status") != "completed":
                raise StepFailure(f"crawl finished with status {state.get('status')}: {state.get('error')}")
            if int(state.get("total", 0)) < 2 or int(state.get("completed", 0)) < 2:
                raise StepFailure(
                    f"crawl total/completed = {state.get('total')}/{state.get('completed')}"
                )
            docs = state.get("data") or []
            joined = " ".join((doc.get("markdown") or "") for doc in docs)
            if "FoundationDB E2E" not in joined or "Second page" not in joined:
                raise StepFailure(f"crawl documents missing expected pages: {joined[:300]!r}")
            group = json.loads(diag("inspect-group", "scrape", crawl_id["value"]).stdout)
            if not group or group.get("s") != "completed":
                raise StepFailure(f"FDB group not completed: {group}")
            return (
                f"crawl {crawl_id['value']}: total={state.get('total')} "
                f"completed={state.get('completed')} docs={len(docs)} group=completed"
            )

        step("POST /v2/crawl -> FDB queue -> worker -> completed", check_crawl)

        # --- step: /v2/batch/scrape through the FDB queue ------------------
        def check_batch():
            status, body, text = http_json(
                "POST", f"{base}/v2/batch/scrape",
                body={
                    "urls": ["http://site.test:8080/", "http://site.test:8080/page2.html"],
                    "formats": ["markdown"],
                },
                headers=auth,
            )
            if status != 200 or not body or body.get("success") is not True:
                raise StepFailure(f"/v2/batch/scrape -> {status}: {text[:400]}")
            batch_id = body["id"]

            def finished():
                code, state, _ = http_json(
                    "GET", f"{base}/v2/batch/scrape/{batch_id}", headers=auth,
                )
                if code != 200 or not state:
                    return None
                if state.get("status") in ("completed", "failed", "cancelled"):
                    return state
                return None

            state = wait_for(
                f"batch scrape {batch_id} completion", finished, timeout=args.timeout,
            )
            if state.get("status") != "completed":
                raise StepFailure(f"batch finished with status {state.get('status')}: {state.get('error')}")
            if int(state.get("total", 0)) != 2 or int(state.get("completed", 0)) != 2:
                raise StepFailure(
                    f"batch total/completed = {state.get('total')}/{state.get('completed')}"
                )
            docs = state.get("data") or []
            joined = " ".join((doc.get("markdown") or "") for doc in docs)
            if "FoundationDB E2E" not in joined or "Linked page discovered" not in joined:
                raise StepFailure(f"batch documents missing expected pages: {joined[:300]!r}")
            return f"batch {batch_id}: total=2 completed=2 docs={len(docs)}"

        step("POST /v2/batch/scrape -> FDB queue -> worker -> completed", check_batch)

        # --- step: admin FDB metrics + worker counters ---------------------
        def check_metrics():
            status, text = http(
                "GET", f"{base}/admin/ops/nuq-fdb-metrics", headers=admin_auth,
            )
            if status != 200:
                raise StepFailure(f"/admin/ops/nuq-fdb-metrics -> {status}: {text[:300]}")
            gauges = {}
            for status_name in ("queued", "active", "completed", "failed", "backlog"):
                prefix = f'nuq_fdb_queue_scrape_job_count{{status="{status_name}"}}'
                line = next((l for l in text.splitlines() if l.startswith(prefix)), None)
                if line is None:
                    raise StepFailure(f"admin FDB metrics missing {status_name}: {text[:300]}")
                gauges[status_name] = int(float(line.rsplit(" ", 1)[1]))
            # Upstream reports completed/failed gauges as 0; queued and active
            # must drain to zero once every enqueued job finished.
            if gauges["queued"] != 0 or gauges["active"] != 0:
                raise StepFailure(f"FDB queue did not drain: {gauges}")
            if "firecrawl_nuq_fdb_pending_jobs 0" not in text:
                raise StepFailure("firecrawl_nuq_fdb_pending_jobs is not 0")
            worker_metrics = http("GET", f"{worker_base}/metrics")[1]
            def counter(name):
                for line in worker_metrics.splitlines():
                    if line.startswith(name + " "):
                        return int(float(line.rsplit(" ", 1)[1]))
                raise StepFailure(f"worker metric {name} missing")
            claimed = counter("firecrawl_nuq_fdb_worker_jobs_claimed_total")
            completed_jobs = counter("firecrawl_nuq_fdb_worker_jobs_completed_total")
            sweeps = counter("firecrawl_nuq_fdb_sweeper_runs_total")
            finish_failures = counter("firecrawl_nuq_fdb_worker_finish_failures_total")
            if claimed <= 0 or completed_jobs <= 0 or sweeps <= 0:
                raise StepFailure(
                    f"worker counters claimed={claimed} completed={completed_jobs} sweeps={sweeps}"
                )
            if finish_failures != 0:
                raise StepFailure(f"worker finish_failures={finish_failures}")
            return (
                f"admin FDB gauges {gauges}, pending=0; worker claimed={claimed} "
                f"completed={completed_jobs} sweeps={sweeps} finish_failures={finish_failures}"
            )

        step("admin FDB metrics + worker counters", check_metrics)

        # Save logs for the report even on success.
        for name in (api, worker, fdb):
            result = docker("logs", name, check=False)
            (logs_dir / f"{name}.log").write_text(
                result.stdout + result.stderr, encoding="utf-8"
            )

        failed = [name for name, ok, _ in results if not ok]
        print(f"\n{len(results) - len(failed)}/{len(results)} steps passed; logs in {logs_dir}", flush=True)
        return 1 if failed else 0

    except Exception as error:  # noqa: BLE001 - top-level report
        print(f"E2E aborted: {error}", flush=True)
        for name in (api, worker):
            if container_state(name) != "missing":
                print(f"\n--- {name} logs (tail) ---\n{tail_logs(name)}", flush=True)
                result = docker("logs", name, check=False)
                (logs_dir / f"{name}.log").write_text(
                    result.stdout + result.stderr, encoding="utf-8"
                )
        if container_state(fdb) != "missing":
            result = docker("logs", fdb, check=False)
            (logs_dir / f"{fdb}.log").write_text(result.stdout + result.stderr, encoding="utf-8")
        print(f"Logs saved in {logs_dir}", flush=True)
        return 1
    finally:
        if args.keep:
            print(
                f"Keeping containers/network ({network}) and temp dir {tmp}",
                flush=True,
            )
        else:
            for name in reversed(containers):
                docker("rm", "-f", name, check=False)
            if created_network:
                docker("network", "rm", network, check=False)
            if not args.logs_dir:
                import shutil
                shutil.rmtree(tmp, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", default="rustcrawl-fdb-e2e:local")
    parser.add_argument("--skip-build", action="store_true",
                        help="reuse --image instead of running docker build")
    parser.add_argument("--keep", action="store_true",
                        help="keep containers, network and temp dir after the run")
    parser.add_argument("--logs-dir", default=None,
                        help="directory for api/worker/fdb container logs")
    parser.add_argument("--api-port", type=int, default=0)
    parser.add_argument("--worker-port", type=int, default=0)
    parser.add_argument("--timeout", type=int, default=90,
                        help="per-request completion timeout in seconds")
    args = parser.parse_args()
    sys.exit(run(args))


if __name__ == "__main__":
    main()
