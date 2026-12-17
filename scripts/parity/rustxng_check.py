#!/usr/bin/env python3
"""Compatibility checks for a live RustXNG service and RustCrawl's search API.

Runs read-only checks against a RustXNG instance (health, readiness, config,
search JSON/CSV/RSS/HTML, POST search, engine selection, domain filters and
raw content). With --api it also checks RustCrawl's POST /v2/search.

Examples:
  python scripts/parity/rustxng_check.py --rustxng http://127.0.0.1:29483
  python scripts/parity/rustxng_check.py --rustxng http://127.0.0.1:29483 \\
      --api http://127.0.0.1:3002 --api-key "$TEST_API_KEY"
"""

import argparse
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def call(base, method, path, params=None, body=None, headers=None, timeout=40):
    url = base.rstrip("/") + path
    if params:
        url += "?" + urllib.parse.urlencode(params)
    data = None
    request_headers = dict(headers or {})
    if body is not None:
        data = json.dumps(body).encode()
        request_headers.setdefault("content-type", "application/json")
    request = urllib.request.Request(url, data=data, method=method, headers=request_headers)
    started = time.time()
    try:
        with OPENER.open(request, timeout=timeout) as response:
            return response.status, response.read(), response.headers, time.time() - started
    except urllib.error.HTTPError as error:
        with error:
            return error.code, error.read(), error.headers, time.time() - started
    except OSError as error:
        return 0, str(error).encode("utf-8", "replace"), {}, time.time() - started


def as_json(body):
    return json.loads(body.decode("utf-8"))


def search_json(base, params, attempts=3, timeout=40):
    """Search with retries for transient provider timeouts on live engines."""
    status, body, _, _ = 0, b"", {}, 0.0
    for attempt in range(attempts):
        status, body, _, _ = call(base, "GET", "/search", params=params, timeout=timeout)
        if status == 200:
            try:
                data = as_json(body)
            except ValueError:
                data = {}
            if data.get("results"):
                return status, data
        if attempt + 1 < attempts:
            time.sleep(1.5)
    try:
        return status, as_json(body) if status == 200 else {}
    except ValueError:
        return status, {}


def host_allowed(url, allowed):
    host = (urllib.parse.urlparse(url).hostname or "").lower()
    allowed = allowed.lower()
    return host == allowed or host.endswith("." + allowed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rustxng", default="http://127.0.0.1:29483")
    parser.add_argument("--api", default=None, help="RustCrawl API base URL")
    parser.add_argument("--api-key", default=None, help="Bearer token for RustCrawl")
    parser.add_argument(
        "--scrape",
        action="store_true",
        help="Also test /v2/search with scrapeOptions (uses the scraper on real pages)",
    )
    args = parser.parse_args()

    failures = []
    passed = 0

    def check(name, condition, detail=""):
        nonlocal passed
        if condition:
            passed += 1
            print(f"PASS  {name}")
        else:
            failures.append(name)
            print(f"FAIL  {name} {detail}")

    base = args.rustxng

    status, body, _, _ = call(base, "GET", "/healthz", timeout=10)
    check("healthz 200 OK", status == 200 and body.strip() == b"OK", f"status={status}")

    status, body, _, _ = call(base, "GET", "/readyz", timeout=10)
    ready = as_json(body) if status == 200 else {}
    check(
        "readyz reports ready engines",
        status == 200 and ready.get("ready") is True and ready.get("engines", 0) >= 1,
        str(ready)[:160],
    )

    status, body, _, _ = call(base, "GET", "/config", timeout=10)
    config = as_json(body) if status == 200 else {}
    check(
        "config identifies RustXNG",
        status == 200 and str(config.get("version", "")).startswith("RustXNG ")
        and isinstance(config.get("engines"), list) and len(config.get("engines", [])) >= 1,
        str(config.get("version")),
    )

    status, data = search_json(
        base,
        {"q": "Attention Is All You Need", "format": "json", "max_results": 5},
    )
    required_keys = {"query", "results", "answers", "corrections", "infoboxes", "suggestions", "unresponsive_engines"}
    check(
        "search json schema",
        status == 200 and required_keys.issubset(data.keys()) and isinstance(data.get("results"), list),
        f"status={status} keys={sorted(data.keys())}",
    )
    results = data.get("results") or []
    check(
        "search returns result fields",
        len(results) > 0
        and all(
            isinstance(r, dict) and r.get("url") and r.get("title") and "content" in r
            for r in results
        )
        and len(results) <= 5,
        f"results={len(results)}",
    )

    status, limited_data = search_json(
        base,
        {"q": "rust programming language", "format": "json", "max_results": 3},
    )
    limited = limited_data.get("results", [])
    check("max_results respected", status == 200 and 0 < len(limited) <= 3, f"results={len(limited)}")

    status, strict_data = search_json(
        base,
        {
            "q": "Attention Is All You Need",
            "format": "json",
            "max_results": 3,
            "engines": "wikipedia",
            "strict_engines": "1",
        },
    )
    strict = strict_data.get("results", [])
    check(
        "engine selection + strict_engines",
        status == 200 and len(strict) > 0
        and all(r.get("engine") == "wikipedia" for r in strict),
        f"status={status} engines={[r.get('engine') for r in strict][:3]}",
    )

    status, body, _, _ = call(
        base,
        "GET",
        "/search",
        params={"q": "rust", "format": "json", "engines": "no-such-engine", "strict_engines": "1"},
    )
    check("unknown engine rejected with strict_engines", status == 400, f"status={status}")

    status, body, _, _ = call(
        base,
        "GET",
        "/search",
        params={"q": "rust programming language", "format": "csv", "max_results": 2},
    )
    check(
        "csv format",
        status == 200 and body.startswith(b"title,url,content,host,engine,score,type"),
        f"status={status}",
    )

    status, body, _, _ = call(
        base,
        "GET",
        "/search",
        params={"q": "rust programming language", "format": "rss", "max_results": 2},
    )
    check("rss format", status == 200 and b"<rss" in body[:200], f"status={status}")

    status, body, _, _ = call(
        base,
        "GET",
        "/search",
        params={"q": "rust programming language", "format": "html", "max_results": 2},
    )
    check("html format", status == 200 and b"<html" in body[:500].lower(), f"status={status}")

    form = urllib.parse.urlencode(
        {"q": "rust programming language", "format": "json", "max_results": 2}
    ).encode()
    request = urllib.request.Request(
        base.rstrip("/") + "/search",
        data=form,
        method="POST",
        headers={"content-type": "application/x-www-form-urlencoded"},
    )
    try:
        with OPENER.open(request, timeout=40) as response:
            post_status, post_body = response.status, response.read()
    except urllib.error.HTTPError as error:
        post_status, post_body = error.code, error.read()
    check(
        "POST search",
        post_status == 200 and len(as_json(post_body).get("results", [])) > 0,
        f"status={post_status}",
    )

    status, domain_data = search_json(
        base,
        {
            "q": "rust programming language",
            "format": "json",
            "max_results": 5,
            "include_domains": "rust-lang.org",
        },
    )
    domain_results = domain_data.get("results", [])
    check(
        "include_domains filter",
        status == 200 and len(domain_results) > 0
        and all(host_allowed(r.get("url", ""), "rust-lang.org") for r in domain_results),
        f"urls={[r.get('url') for r in domain_results][:3]}",
    )

    status, raw_data = search_json(
        base,
        {
            "q": "tokio runtime documentation",
            "format": "json",
            "max_results": 2,
            "include_raw_content": "1",
        },
        attempts=2,
        timeout=60,
    )
    raw = raw_data.get("results", [])
    ok_raw = [r for r in raw if r.get("raw_content_status") == "ok"]
    check(
        "include_raw_content returns text",
        status == 200 and len(raw) > 0
        and all("raw_content_status" in r for r in raw)
        and all(isinstance(r.get("raw_content"), str) and r.get("raw_content") for r in ok_raw),
        f"statuses={[r.get('raw_content_status') for r in raw]}",
    )

    if args.api:
        api = args.api
        headers = {"authorization": f"Bearer {args.api_key}"} if args.api_key else {}
        status, body, _, elapsed = call(
            api,
            "POST",
            "/v2/search",
            body={"query": "Attention Is All You Need", "limit": 5},
            headers=headers,
            timeout=90,
        )
        payload = as_json(body) if status == 200 else {}
        web = ((payload.get("data") or {}).get("web") or []) if payload.get("success") else []
        check(
            "RustCrawl /v2/search uses RustXNG",
            status == 200 and payload.get("success") is True and 0 < len(web) <= 5,
            f"status={status} web={len(web)} body={body[:160]!r}",
        )
        if web:
            print(f"      api elapsed={elapsed:.2f}s first={web[0].get('url')}")

        status, body, _, _ = call(
            api,
            "POST",
            "/v2/search",
            body={"query": "rust programming language", "limit": 5, "includeDomains": ["rust-lang.org"]},
            headers=headers,
            timeout=90,
        )
        payload = as_json(body) if status == 200 else {}
        web = ((payload.get("data") or {}).get("web") or []) if payload.get("success") else []
        check(
            "RustCrawl /v2/search domain filter",
            status == 200 and len(web) > 0
            and all(host_allowed(r.get("url", ""), "rust-lang.org") for r in web),
            f"status={status} urls={[r.get('url') for r in web][:3]}",
        )

        if args.scrape:
            status, body, _, elapsed = call(
                api,
                "POST",
                "/v2/search",
                body={
                    "query": "tokio runtime documentation",
                    "limit": 2,
                    "scrapeOptions": {"formats": ["markdown"]},
                },
                headers=headers,
                timeout=120,
            )
            payload = as_json(body) if status == 200 else {}
            web = ((payload.get("data") or {}).get("web") or []) if payload.get("success") else []
            check(
                "RustCrawl /v2/search + scrapeOptions",
                status == 200 and len(web) > 0
                and any(
                    isinstance(r.get("markdown"), str) and len(r.get("markdown", "")) > 50
                    and (r.get("metadata") or {}).get("statusCode") == 200
                    for r in web
                ),
                f"status={status} markdown={[len(r.get('markdown') or '') for r in web]}",
            )
            if web:
                print(f"      scrape elapsed={elapsed:.2f}s first={web[0].get('url')}")

    print(f"\n{passed} checks passed, {len(failures)} failed")
    if failures:
        print("Failed: " + ", ".join(failures))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
