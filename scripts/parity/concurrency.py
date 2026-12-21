#!/usr/bin/env python3
"""Paired load staircase on an isolated runner (requires aiohttp)."""

import argparse
import asyncio
from collections import Counter
from dataclasses import dataclass, field
import json
import math
from pathlib import Path
import time
from urllib.parse import urlsplit

from aiohttp import ClientError, ClientSession, ClientTimeout, TCPConnector, web


def loopback_url(value):
    url = urlsplit(value)
    if (url.scheme, url.hostname) != ("http", "127.0.0.1") or not url.port or url.path not in ("", "/") or url.query or url.fragment or url.username:
        raise argparse.ArgumentTypeError("use a loopback API base such as http://127.0.0.1:13092")
    return value.rstrip("/")


def workload(index, profile):
    if profile in ("browser", "search"):
        return profile
    slot = index % 100
    if profile in ("mixed", "soak") and slot < 2:
        return "browser"
    if (profile == "mixed" and slot < 12) or (profile == "soak" and slot < 8):
        return "search"
    if slot < 15:
        return "slow"
    if slot < 35:
        return "table"
    if slot < 36:
        return "large"
    return "html"


@dataclass
class Origin:
    active: int = 0
    peak: int = 0
    hits: Counter = field(default_factory=Counter)

    async def serve(self, request):
        if request.path == "/robots.txt":
            return web.Response(text="User-agent: *\nDisallow:\n")
        if request.path == "/search":
            token = request.query.get("q", "")
            self.hits["search"] += 1
            origin = "http://" + request.host
            return web.json_response({"results": [{"url": f"{origin}/html/{token}-{i}", "title": f"{token} article {i}", "content": "Search fixture article."} for i in range(8)]})
        kind, token = request.match_info["kind"], request.match_info["token"]
        self.active += 1
        self.peak = max(self.peak, self.active)
        self.hits[kind] += 1
        try:
            if kind == "slow":
                await asyncio.sleep(0.175)
            text = (f"<h1>{token}</h1><p>Quality control passage with a verified total. "
                    "The inspection crew checked every component before opening the production line.</p>")
            if kind == "table":
                text += "<table><tr><th>Sensor</th><th>Count</th></tr><tr><td>RIVER-DELTA</td><td>1127</td></tr></table>"
            if kind == "large":
                text += "<p>Production inspection verified the component is on the approved parts list.</p>" * 5000
                text += "<h2>END-OF-LARGE-DOCUMENT</h2>"
            if kind == "browser":
                text = f"<div id='body'></div><script>setTimeout(() => document.getElementById('body').innerHTML = {json.dumps(text)}, 100);</script>"
            return web.Response(text=f"<!doctype html><html><head><title>Inspection</title></head><body><main>{text}</main></body></html>", content_type="text/html")
        finally:
            self.active -= 1


def percentile(times, percent):
    return round(times[math.ceil(len(times) * percent / 100) - 1], 2) if times else None


def latency(times):
    times = sorted(times)
    return {f"p{p}_ms": percentile(times, p) for p in (50, 95, 99)}


def system_sample():
    root = Path("/sys/fs/cgroup")
    if not (root / "cpu.stat").exists():
        return {}
    cpu = dict(line.split() for line in (root / "cpu.stat").read_text().splitlines())
    return {"cpu_us": int(cpu["usage_usec"]), "memory_bytes": int((root / "memory.current").read_text())}


async def probe(session, base):
    try:
        async with session.get(base + "/health/readiness", timeout=ClientTimeout(total=2)) as response:
            return response.status
    except (ClientError, TimeoutError):
        return 0


async def stage(session, base, origin_url, origin, label, profile, width, hold_seconds, timeout, request_count, start_at):
    origin.peak = origin.active
    origin.hits.clear()
    rows = []
    error_codes = Counter()
    error_examples = {}
    probes = []
    samples = []
    inflight = peak = next_id = 0
    ready = asyncio.Event()
    stop = asyncio.Event()
    started = 0.0
    baseline = system_sample()

    async def watch():
        marks = iter((10_000, 20_000, 50_000, 80_000, 100_000, 120_000, 130_000))
        mark = next(marks, None)
        while not stop.is_set():
            probes.append(await probe(session, base))
            samples.append(system_sample())
            while mark is not None and len(rows) >= mark:
                print(label, profile, width, f"completed at least {mark} of {request_count or width} requests", flush=True)
                mark = next(marks, None)
            try:
                await asyncio.wait_for(stop.wait(), timeout=1)
            except TimeoutError:
                pass

    async def client():
        nonlocal inflight, peak, next_id
        await ready.wait()
        while True:
            if request_count and next_id >= request_count:
                return
            index = next_id
            next_id += 1
            token = f"AUDIT-{label}-{width}-{index:06}"
            kind = workload(index, profile)
            payload = {"url": f"{origin_url}/{kind}/{token}", "formats": ["markdown"], "timeout": timeout * 1000}
            endpoint = "/v2/scrape"
            if kind == "search":
                endpoint = "/v2/search"
                payload = {"query": token, "limit": 4, "timeout": timeout * 1000}
            elif kind == "browser":
                payload["waitFor"] = 250
            else:
                payload["fastMode"] = True
            begin = time.monotonic()
            inflight += 1
            peak = max(peak, inflight)
            status, outcome = 0, "transport_error"
            try:
                async with session.post(base + endpoint, json=payload) as response:
                    status = response.status
                    if status == 200:
                        body = await response.json(content_type=None)
                        data = body.get("data") or {}
                        result = data.get("markdown") or ""
                        expected = [token, "Quality control passage"]
                        if kind == "table":
                            expected += ["RIVER-DELTA", "1127"]
                        if kind == "large":
                            expected.append("END-OF-LARGE-DOCUMENT")
                        if kind == "search":
                            hits = data.get("web") or []
                            content_ok = len(hits) == 4 and len({hit.get("url") for hit in hits}) == 4 and all(token in hit.get("title", "") for hit in hits)
                        else:
                            content_ok = (data.get("metadata") or {}).get("statusCode") == 200 and all(marker in result for marker in expected)
                        outcome = "valid" if body.get("success") and content_ok else "content_mismatch"
                    else:
                        outcome = f"http_{status}"
                        raw = await response.read()
                        try:
                            error = json.loads(raw)
                            code = error.get("code") or outcome
                            message = error.get("error")
                        except (ValueError, AttributeError):
                            code, message = outcome, None
                        error_codes[str(code)] += 1
                        if isinstance(message, str):
                            error_examples.setdefault(str(code), message[:300])
            except TimeoutError:
                outcome = "client_timeout"
            except ClientError as error:
                outcome = "transport_error"
                name = type(error).__name__
                error_codes[name] += 1
                error_examples.setdefault(name, str(error)[:300])
            except (ValueError, AttributeError, TypeError):
                outcome = "invalid_json"
            finally:
                inflight -= 1
            rows.append((kind, outcome, (time.monotonic() - begin) * 1000))
            if not request_count and time.monotonic() >= started + hold_seconds:
                return

    before = await probe(session, base)
    if before != 200:
        raise RuntimeError(f"{label} readiness returned {before} before {width}-client stage")
    tasks = [asyncio.create_task(client()) for _ in range(width)]
    if start_at:
        await asyncio.sleep(max(0, start_at - time.time()))
    started = time.monotonic()
    started_unix = time.time()
    watcher = asyncio.create_task(watch())
    ready.set()
    try:
        await asyncio.gather(*tasks)
    finally:
        stop.set()
        await watcher
    seconds = time.monotonic() - started
    after = system_sample()
    valid = [ms for _, outcome, ms in rows if outcome == "valid"]
    breakdown = {}
    for kind in sorted({kind for kind, _, _ in rows}):
        breakdown[kind] = dict(Counter(outcome for name, outcome, _ in rows if name == kind))
    return {"profile": profile, "configured_clients": width, "peak_in_flight_client_requests": peak,
            "minimum_hold_seconds": hold_seconds, "seconds": round(seconds, 3), "started_unix": started_unix,
            "total": len(rows), "valid": len(valid), "valid_per_second": round(len(valid) / seconds, 2),
            "all_latency": latency([ms for _, _, ms in rows]), "valid_latency": latency(valid),
            "outcomes": dict(Counter(outcome for _, outcome, _ in rows)), "by_workload": breakdown,
            "error_codes": dict(error_codes), "error_examples": error_examples,
            "origin_peak": origin.peak, "origin_hits": dict(origin.hits),
            "readiness_samples": dict(Counter(probes)), "readiness_after": await probe(session, base),
            "runner_peak_sampled_memory_bytes": max((s["memory_bytes"] for s in samples if s), default=None),
            "runner_mean_cpu_cores": round((after["cpu_us"] - baseline["cpu_us"]) / (seconds * 1_000_000), 2) if baseline and after else None}


async def run(args):
    fixture = Origin()
    app = web.Application()
    app.router.add_get("/robots.txt", fixture.serve)
    app.router.add_get("/search", fixture.serve)
    app.router.add_get("/{kind}/{token}", fixture.serve)
    runner = web.AppRunner(app, access_log=None)
    await runner.setup()
    results = {"complete": False, "results": [], "load_generator_errors": {}, "client_timeout_seconds": args.timeout + 5}
    loop = asyncio.get_running_loop()
    previous_exception_handler = loop.get_exception_handler()

    def collect_loop_errors(loop, context):
        error = context.get("exception")
        if isinstance(error, OSError):
            reason = f"{type(error).__name__} errno {error.errno}"
            counts = results["load_generator_errors"]
            counts[reason] = counts.get(reason, 0) + 1
            if counts[reason] == 1:
                loop.default_exception_handler(context)
        elif previous_exception_handler:
            previous_exception_handler(loop, context)
        else:
            loop.default_exception_handler(context)

    loop.set_exception_handler(collect_loop_errors)
    try:
        await web.TCPSite(runner, "127.0.0.1", args.fixture_port, backlog=2048).start()
        origin = f"http://127.0.0.1:{args.fixture_port}"
        local_addr = (args.source_ip, 0) if args.source_ip else None
        async with ClientSession(connector=TCPConnector(limit=max(args.levels) + 20, local_addr=local_addr), timeout=ClientTimeout(total=args.timeout + 5), raise_for_status=False) as session:
            stacks = [("original", args.original), ("rust", args.rust)]
            if args.only:
                stacks = [pair for pair in stacks if pair[0] == args.only]
            for i, width in enumerate(args.levels):
                for label, base in stacks if i % 2 == 0 else reversed(stacks):
                    sample = await stage(session, base, origin, fixture, label, args.profile, width, args.hold if width == max(args.levels) else 0, args.timeout, args.requests, args.start_at)
                    results["results"].append({"stack": label, **sample})
                    args.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
                    print(label, width, f"{sample['valid']}/{sample['total']} valid", sample["all_latency"], flush=True)
                    await asyncio.sleep(3)
        results["complete"] = True
    finally:
        args.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
        await runner.cleanup()
        loop.set_exception_handler(previous_exception_handler)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original", required=True, type=loopback_url)
    parser.add_argument("--rust", required=True, type=loopback_url)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--levels", type=int, nargs="+", default=[100, 250, 500, 1000])
    parser.add_argument("--profile", choices=["http", "mixed", "soak", "browser", "search"], default="http")
    parser.add_argument("--only", choices=["original", "rust"], help="run diagnostics for one stack")
    parser.add_argument("--hold", type=int, default=60)
    parser.add_argument("--requests", type=int, default=0, help="run this many total requests per stack at each client level")
    parser.add_argument("--start-at", type=float, help="Unix timestamp for a synchronized load-generator start")
    parser.add_argument("--source-ip", help="local 127/8 IPv4 address for outgoing sockets")
    parser.add_argument("--timeout", type=int, default=30)
    parser.add_argument("--fixture-port", type=int, default=18200)
    args = parser.parse_args()
    if min(args.levels) < 1 or args.timeout < 1 or args.hold < 0 or args.requests < 0:
        parser.error("client counts and timeout must be positive; hold and request count must be nonnegative")
    if args.source_ip:
        from ipaddress import IPv4Address
        try:
            if not IPv4Address(args.source_ip).is_loopback:
                raise ValueError
        except ValueError:
            parser.error("source IP must be an IPv4 loopback address")
    asyncio.run(run(args))
