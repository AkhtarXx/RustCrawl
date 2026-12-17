"""Replay the 74 historical Firecrawl API comparisons against local services.

The recorded case definitions and normalizer reproduce the prior parity audit.
A normalized difference is a diagnostic and can include harmless presentation
or runtime metadata differences.
"""

import argparse
import json
import re
import sys
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from urllib.parse import urlsplit

from hardening import base_url


def call(base, method, path, body=None, raw=None, ctype="application/json"):
    data = (
        raw
        if raw is not None
        else (json.dumps(body).encode() if body is not None else None)
    )
    req = urllib.request.Request(
        base + path,
        data=data,
        method=method,
        headers={"content-type": ctype} if data is not None else {},
    )
    try:
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(
            req, timeout=120
        ) as r:
            code, text = r.status, r.read()
    except urllib.error.HTTPError as e:
        with e:
            code, text = e.code, e.read()
    except OSError as e:
        return 0, {"exception": str(e)}
    try:
        return code, json.loads(text)
    except ValueError:
        return code, {"_text": text[:200].decode("utf8", "replace")}


def multipart(path, options=None, name=None, ctype="application/octet-stream"):
    b = uuid.uuid4().hex
    name = name or path.split("/")[-1]
    out = b""
    if options is not None:
        out += f'--{b}\r\nContent-Disposition: form-data; name="options"\r\n\r\n{json.dumps(options)}\r\n'.encode()
    out += (
        f'--{b}\r\nContent-Disposition: form-data; name="file"; filename="{name}"\r\nContent-Type: {ctype}\r\n\r\n'.encode()
        + Path(path).read_bytes()
        + f"\r\n--{b}--\r\n".encode()
    )
    return out, f"multipart/form-data; boundary={b}"


VOL = {
    "id",
    "jobId",
    "scrapeId",
    "createdAt",
    "completedAt",
    "expiresAt",
    "duration",
    "created_at",
    "timestamp",
    "cacheState",
    "cachedAt",
    "concurrencyQueueDurationMs",
    "details",
    "indexId",
    "timezone",
    "headings",
    "markdownSource",
    "concurrencyLimited",
}


def norm(v, api_port, key=""):
    if isinstance(v, dict):
        return {k: norm(x, api_port, k) for k, x in v.items() if k not in VOL}
    if isinstance(v, list):
        return [norm(x, api_port) for x in v]
    if isinstance(v, str):
        v = re.sub(
            r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<id>", v
        )
        v = v.replace(f":{api_port}", ":PORT")
        if key in ("markdown", "html", "rawHtml"):
            v = re.sub(r"(?m)^(.+)\n=+$", r"# \1", v)
            v = re.sub(r"(?m)^(.+)\n-{2,}$", r"## \1", v)
            v = re.sub(r"\s+", " ", re.sub(r"[-]{3,}", "---", v)).strip()
    return v


def diff(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a:
                yield f"{path}.{k}: only in port = {json.dumps(b[k])[:110]}"
            elif k not in b:
                yield f"{path}.{k}: only in original = {json.dumps(a[k])[:110]}"
            else:
                yield from diff(a[k], b[k], f"{path}.{k}")
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            yield f"{path}: length {len(a)} vs {len(b)}"
        for i, (x, y) in enumerate(zip(a, b)):
            yield from diff(x, y, f"{path}[{i}]")
    elif a != b:
        yield f"{path}: {json.dumps(a, ensure_ascii=False)[-260:]}  <>  {json.dumps(b, ensure_ascii=False)[-260:]}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original", type=base_url, required=True)
    parser.add_argument("--rust", type=base_url, required=True)
    parser.add_argument("--fixture", type=base_url, required=True)
    parser.add_argument(
        "--fixtures", type=Path, default=Path(__file__).resolve().parent / "fx"
    )
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    O, R, P = args.original, args.rust, args.fixture
    port_o, port_r = urlsplit(O).port, urlsplit(R).port
    rows = []

    def report(name, a, b):
        differences = [f"HTTP {a[0]} <> {b[0]}"] if a[0] != b[0] else []
        differences.extend(diff(norm(a[1], port_o), norm(b[1], port_r)))
        rows.append(
            {
                "case": name,
                "match": not differences,
                "original_status": a[0],
                "rust_status": b[0],
                "differences": differences,
            }
        )
        print(f"{'DIFF' if differences else 'same'}  {name}", flush=True)

    def both(name, *args, **kwargs):
        report(name, call(O, *args, **kwargs), call(R, *args, **kwargs))

    def S(**options):
        return {"url": P + "/a", **options}

    if call(O, "GET", "/")[0] != 200:
        sys.exit("original is down")
    both("root", "GET", "/")
    both("unknown path", "GET", "/v2/nope")
    both("wrong method", "GET", "/v2/map")
    for n, b in {
        "scrape default": S(),
        "scrape all text formats": S(
            url=P + "/", formats=["markdown", "html", "rawHtml", "links", "images"]
        ),
        "scrape meta tags": S(url=P + "/meta"),
        "scrape rich page": S(
            url=P + "/rich", formats=["markdown", "html", "links", "images"]
        ),
        "scrape full content": S(url=P + "/rich", onlyMainContent=False),
        "includeTags": S(url=P + "/rich", includeTags=["table"]),
        "excludeTags": S(url=P + "/rich", excludeTags=["table", "nav"]),
        "attributes": S(
            url=P + "/rich",
            formats=[
                {
                    "type": "attributes",
                    "selectors": [{"selector": "a", "attribute": "href"}],
                }
            ],
        ),
        "rawBase64": S(formats=["rawBase64"]),
        "waitFor": S(waitFor=500),
        "404 page": S(url=P + "/gone"),
        "500 page": S(url=P + "/boom"),
        "json response": S(url=P + "/data.json"),
        "plain text": S(url=P + "/plain.txt"),
        "redirect": S(url=P + "/redir"),
        "no scheme": S(url=P.removeprefix("http://") + "/a"),
        "screenshot no browser": S(formats=["screenshot"]),
        "actions no browser": S(actions=[{"type": "click", "selector": "a"}]),
        "pdf url": S(url=P + "/text.pdf"),
        "docx url": S(url=P + "/sample.docx", formats=["markdown", "html"]),
        "bad url": S(url="not a url"),
        "localhost": S(url="http://localhost/x"),
        "ftp": S(url="ftp://example.com/x"),
        "missing url": {"formats": ["markdown"]},
        "unknown key": S(formatz=1),
        "unknown format": S(formats=["nope"]),
        "short timeout": S(timeout=10),
        "waitFor too long": S(waitFor=70000),
        "waitFor over half": S(waitFor=900, timeout=1000),
        "two screenshots": S(
            formats=["screenshot", {"type": "screenshot", "fullPage": True}]
        ),
        "rawBase64 combined": S(formats=["rawBase64", "markdown"]),
        "timeout hit": S(url=P + "/slow1", timeout=1000),
        "unresolvable": S(url="http://does-not-resolve.invalid"),
    }.items():
        both(n, "POST", "/v2/scrape", b)
    both("invalid json", "POST", "/v2/scrape", raw=b"{bad")
    for n, b in {
        "map": {},
        "map search": {"search": "b"},
        "map limit": {"limit": 1},
        "map only": {"sitemap": "only"},
        "map skip": {"sitemap": "skip"},
        "map ignored option": {"includePaths": ["/a"]},
        "map bad limit": {"limit": 0},
    }.items():
        both(n, "POST", "/v2/map", {"url": P + "/", **b})
    both("search bad key", "POST", "/v2/search", {"query": "x", "limitt": 1})
    both("search no query", "POST", "/v2/search", {})
    both("parse formats", "GET", "/v2/parse/formats")
    for n, f, o, kw in [
        ("parse pdf", "parse-text.pdf", None, {}),
        ("parse tables pdf", "parse-tables.pdf", None, {}),
        ("parse docx", "sample.docx", {"formats": ["markdown", "html", "links"]}, {}),
        ("parse .PDF", "parse-text.pdf", None, {"name": "X.PDF"}),
        ("parse unsupported", "parse-text.pdf", None, {"name": "x.zip"}),
    ]:
        raw, ct = multipart(str(args.fixtures / f), o, **kw)
        both(n, "POST", "/v2/parse", raw=raw, ctype=ct)
    for n, p in {
        "crawl status bad id": "/v2/crawl/abc",
        "crawl status unknown": "/v2/crawl/01a27dc4-ec3c-724b-862d-f5292860d862",
        "errors unknown": "/v2/crawl/01a27dc4-ec3c-724b-862d-f5292860d862/errors",
        "scrape status unknown": "/v2/scrape/01a27dc4-ec3c-724b-862d-f5292860d862",
        "ongoing": "/v2/crawl/ongoing",
        "concurrency": "/v2/concurrency-check",
        "queue status": "/v2/team/queue-status",
    }.items():
        both(n, "GET", p)
    for n, b in {
        "crawl bad regex": {"includePaths": ["("]},
        "crawl bad delay": {"delay": 90},
        "crawl unknown key": {"maxDepth": 2},
        "crawl bad webhook": {"webhook": "nope"},
    }.items():
        both(n, "POST", "/v2/crawl", {"url": P + "/", **b})

    def finish(base, kind, body):
        code, r = call(base, "POST", f"/v2/{kind}", body)
        if code != 200:
            return code, r
        for _ in range(240):
            c, s = call(base, "GET", f"/v2/{kind}/{r['id']}")
            if s.get("status") != "scraping":
                break
            time.sleep(0.5)
        _, e = call(base, "GET", f"/v2/{kind}/{r['id']}/errors")
        s["data"] = sorted(
            s.get("data") or [],
            key=lambda d: d.get("metadata", {}).get("sourceURL", ""),
        )
        s["_errors"] = sorted(e.get("errors") or [], key=lambda x: x.get("url", ""))
        s["_robots"] = sorted(e.get("robotsBlocked") or [])
        return c, s

    for n, k, b in [
        ("crawl", "crawl", {"url": P + "/", "limit": 20}),
        (
            "crawl ignoring robots",
            "crawl",
            {"url": P + "/", "limit": 20, "ignoreRobotsTxt": True},
        ),
        (
            "crawl skip sitemap",
            "crawl",
            {"url": P + "/", "limit": 20, "sitemap": "skip"},
        ),
        (
            "crawl only sitemap",
            "crawl",
            {"url": P + "/", "limit": 20, "sitemap": "only"},
        ),
        ("crawl depth 0", "crawl", {"url": P + "/", "maxDiscoveryDepth": 0}),
        ("crawl excludePaths", "crawl", {"url": P + "/", "excludePaths": ["/a", "/b"]}),
        ("crawl includePaths", "crawl", {"url": P + "/", "includePaths": ["/a"]}),
        ("crawl blocked start", "crawl", {"url": P + "/private/secret"}),
        ("crawl failing page", "crawl", {"url": P + "/boom", "limit": 1}),
        ("batch", "batch/scrape", {"urls": [P + "/a", P + "/b"]}),
        (
            "batch with bad url",
            "batch/scrape",
            {"urls": [P + "/a", "nope nope"], "ignoreInvalidURLs": True},
        ),
    ]:
        report(n, finish(O, k, b), finish(R, k, b))

    same = sum(row["match"] for row in rows)
    summary = {
        "complete": len(rows) == 74,
        "total": len(rows),
        "matches": same,
        "mismatches": len(rows) - same,
        "rows": rows,
    }
    args.output.write_text(
        json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print(f"{same} of {len(rows)} normalized matches", flush=True)
    if not summary["complete"]:
        raise SystemExit("The historical set did not complete with 74 cases.")


if __name__ == "__main__":
    main()
