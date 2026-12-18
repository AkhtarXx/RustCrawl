"""Exercise deployed search, image OCR, PDF recovery, and Redis lease repair.

Run a RustCrawl API configured with SEARXNG_ENDPOINT=http://127.0.0.1:18098,
ALLOW_LOCAL_WEBHOOKS=true, IMAGE_OCR_ENABLED=true, and an optional test-only
BULL_AUTH_KEY. The fixture and API must share a loopback network. Poppler
creates raster and multi-page documents from the checked-in PDF fixtures.
"""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlsplit
from urllib.request import Request, urlopen
import uuid

from hardening import base_url, request
from replay_74 import call, multipart


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send(self, status, body, content_type):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path in ("/memo.png", "/opaque"):
            return self.send(200, self.server.image, "image/png")
        if url.path == "/invalid.png":
            return self.send(200, b"<html>not a raster image</html>", "image/png")
        if url.path != "/search":
            return self.send(404, b"", "text/plain")
        params = parse_qs(url.query)
        query = params.get("q", [""])[0]
        page = int(params.get("pageno", ["1"])[0])
        category = params.get("categories", [""])[0]
        if query == "deadline":
            time.sleep(0.3)
        if query == "partial" and page == 2:
            return self.send(502, b"", "text/plain")
        if category == "images":
            rows = [{"url": "https://example.com/photo", "title": "Photo", "category": "images",
                     "img_src": "https://example.com/photo.png", "width": 1200, "height": 900},
                    {"url": "https://example.com/invalid", "title": "Missing image"}]
        elif category == "news":
            rows = [{"url": "https://example.com/news", "title": "Article", "category": "news",
                     "content": "News summary", "publishedDate": "2026-12-16"},
                    {"url": "https://news.ycombinator.com/item?id=1", "title": "Dated news", "category": "", "publishedDate": "2026-12-17T12:00:00Z"},
                    {"url": "https://example.com/invalid", "title": "Web result", "category": "general", "publishedDate": "2026-12-16"},
                    {"url": "https://example.com/undated", "title": "Unclassified undated result"}]
        elif query == "malformed":
            rows = [{}, {"url": 42}, {"url": "file:///bad", "title": "Bad"},
                    {"url": "https://example.com/valid", "title": "Valid"}]
        elif query.startswith("domains"):
            rows = [{"url": f"https://{host}/article", "title": host} for host in
                    ("example.com", "docs.example.com", "badexample.com", "other.org")]
        else:
            start = 0 if query == "duplicates" else (page - 1) * 20
            rows = [{"url": f"https://example.com/{i}", "title": f"Result {i}"}
                    for i in range(start, start + 20)]
        self.send(200, json.dumps({"results": rows}).encode(), "application/json")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust", type=base_url, required=True)
    parser.add_argument("--original", type=base_url)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--fixture-port", type=int, default=18098)
    parser.add_argument("--redis-port", type=int)
    parser.add_argument("--admin-test-key")
    args = parser.parse_args()
    fx = Path(__file__).resolve().parent / "fx"
    results = []

    def record(name, passed, **detail):
        results.append({"name": name, "passed": bool(passed), **detail})
        print(f"{'PASS' if passed else 'FAIL'} {name}", flush=True)

    def search(name, body, validate):
        status, result, ms, _ = request(args.rust, "/v2/search", body, timeout=15)
        data = result.get("data", {})
        record(name, status == 200 and result.get("success") and validate(data, ms),
               http=status, ms=round(ms, 2), groups={key: len(value) for key, value in data.items()
                                                    if isinstance(value, list)})

    markers = ("scanned inspection memo", "valve 7 passed pressure test")

    def doc(base, file, options=None):
        raw, content_type = multipart(str(file), options or {"formats": ["markdown"]})
        start = time.perf_counter()
        status, body = call(base, "POST", "/v2/parse", raw=raw, ctype=content_type)
        return status, body, round((time.perf_counter() - start) * 1000, 2)

    def text(body):
        return " ".join((body.get("data") or {}).get("markdown", "").lower().split())

    def compare_document(name, file, options, validate):
        status, body, ms = doc(args.rust, file, options)
        observed = {"rust": {"http": status, "ms": ms, "text": text(body)[:800]}}
        if args.original:
            ref_status, ref_body, ref_ms = doc(args.original, file, options)
            observed["original"] = {"http": ref_status, "ms": ref_ms, "text": text(ref_body)[:800],
                                    "passes": bool(validate(ref_status, ref_body))}
        record(name, validate(status, body), **observed)

    with tempfile.TemporaryDirectory(prefix="rustcrawl-edge-") as temp:
        temp = Path(temp)
        scanned = fx / "parse-scanned.pdf"
        image = temp / "memo.png"
        subprocess.run(["pdftoppm", "-r", "200", "-png", "-singlefile", str(scanned), str(image.with_suffix(""))], check=True)
        scanned_multi = temp / "scanned-multi.pdf"
        mixed = temp / "mixed.pdf"
        subprocess.run(["pdfunite", str(scanned), str(scanned), str(scanned), str(scanned_multi)], check=True)
        subprocess.run(["pdfunite", str(fx / "parse-text.pdf"), str(scanned), str(mixed)], check=True)
        server = ThreadingHTTPServer(("127.0.0.1", args.fixture_port), Fixture)
        server.image = image.read_bytes()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            search("deduplicate repeated pages", {"query": "duplicates", "limit": 25},
                   lambda data, _: len(data.get("web", [])) == len({r["url"] for r in data.get("web", [])}) == 20)
            search("shared deadline retains results", {"query": "deadline", "limit": 25, "timeout": 500},
                   lambda data, ms: len(data.get("web", [])) == 20 and ms < 800)
            search("failed later page retains results", {"query": "partial", "limit": 25},
                   lambda data, _: len(data.get("web", [])) == 20)
            search("malformed hit isolation", {"query": "malformed", "limit": 5},
                   lambda data, _: [r["url"] for r in data.get("web", [])] == ["https://example.com/valid"])
            search("image and news result groups", {"query": "categories", "sources": ["images", "news"], "limit": 5},
                   lambda data, _: not data.get("web") and len(data.get("images", [])) == 1 and len(data.get("news", [])) == 2
                   and data["images"][0].get("imageUrl", "").endswith(".png") and data["news"][0].get("date") == "2026-12-16")
            search("domain filtering", {"query": "domains", "includeDomains": ["example.com"], "limit": 5},
                   lambda data, _: {urlsplit(r["url"]).hostname for r in data.get("web", [])} == {"example.com", "docs.example.com"})

            has_memo = lambda status, body: status == 200 and all(marker in text(body) for marker in markers)
            compare_document("scanned PDF OCR", scanned, None, has_memo)
            compare_document("raster image upload OCR", image, None, has_memo)
            compare_document("scanned PDF page cap", scanned_multi,
                             {"formats": ["markdown"], "parsers": [{"type": "pdf", "maxPages": 2}]},
                             lambda status, body: status == 200 and text(body).count(markers[1]) == 2)
            compare_document("mixed PDF text and raster OCR", mixed, None,
                             lambda status, body: has_memo(status, body) and "quarterly field notes" in text(body))
            compare_document("fast PDF mode refuses raster-only file", scanned,
                             {"formats": ["markdown"], "parsers": [{"type": "pdf", "mode": "fast"}]},
                             lambda status, body: status != 200 and not body.get("success"))
            for route in ("memo.png", "opaque", "invalid.png"):
                status, body, ms, _ = request(args.rust, "/v2/scrape", {"url": f"http://127.0.0.1:{args.fixture_port}/{route}", "formats": ["markdown"]})
                passed = status != 200 if route == "invalid.png" else has_memo(status, body)
                record(f"image URL {route}", passed, http=status, ms=round(ms, 2), text=text(body)[:400])
            status, body, ms, _ = request(args.rust, "/v2/scrape", {"url": f"http://127.0.0.1:{args.fixture_port}/memo.png", "formats": ["markdown"], "parsers": ["pdf"]})
            record("image parser opt-out", status != 200 and not body.get("success"), http=status, ms=round(ms, 2))

            if args.redis_port and args.admin_test_key:
                team = "edge-audit-" + uuid.uuid4().hex
                key = "firecrawl-rs:team-scrape-leases:" + team
                redis_cli = ["redis-cli", "-p", str(args.redis_port), "--raw"]
                try:
                    subprocess.run(redis_cli + ["ZADD", key, "0", "expired", "9999999999999", "active"], check=True, capture_output=True)
                    req = Request(args.rust + "/admin/ops/concurrency-queue-backfill?teamId=" + team,
                                  method="POST", headers={"Authorization": "Bearer " + args.admin_test_key})
                    with urlopen(req, timeout=10) as response:
                        repaired = json.load(response)
                    live = subprocess.check_output(redis_cli + ["ZRANGE", key, "0", "-1"], text=True).splitlines()
                    with urlopen(req, timeout=10) as response:
                        again = json.load(response)
                    record("lease reconciliation and idempotence", repaired.get("expiredLeasesRemoved") == 1 and live == ["active"] and again.get("expiredLeasesRemoved") == 0,
                           repaired=repaired, remaining=live, repeated=again)
                finally:
                    subprocess.run(redis_cli + ["DEL", key], check=False, capture_output=True)
        finally:
            server.shutdown()
            server.server_close()
            expected = 15 + int(bool(args.redis_port and args.admin_test_key))
            args.output.write_text(json.dumps({"complete": len(results) == expected, "passed": sum(row["passed"] for row in results), "total": len(results), "rows": results}, indent=2) + "\n", encoding="utf-8")
    if not all(row["passed"] for row in results):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
