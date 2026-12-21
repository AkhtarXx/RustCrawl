"""Verify the public search and extraction routes with loopback-only model and search fixtures.

Use an isolated API and worker with ALLOW_LOCAL_WEBHOOKS=true, TEST_SUITE_SELF_HOSTED=true,
SEARXNG_ENDPOINT=http://127.0.0.1:18843, OPENAI_BASE_URL=http://127.0.0.1:18843/v1,
JSON_OPTIONAL_ABSTENTION_MODE=enforce and no external providers. This measures API behavior.
"""
import argparse
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from hardening import base_url, request

ARTICLE = b"""<!doctype html><html><body><article><h1>Quarterly data</h1>
<p>The quarterly study observed zero total cancellations in the latest sample.
The test team collected the report on 29 February 2024. No sales price was provided.</p>
</article></body></html>"""


class Provider(BaseHTTPRequestHandler):
    def send(self, payload, mime="application/json"):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass  # The timeout checks cancel the upstream request.

    def do_GET(self):
        if urlsplit(self.path).path == "/search":
            self.server.searches += 1
            return self.send({"results": [
                {"title": "December", "url": "https://example.com/old", "date": "2023-12-31"},
                {"title": "Unknown", "url": "https://example.com/undated"},
                {"title": "Leap day", "url": "https://example.com/hit", "publishedDate": "2024-02-29T23:00:00-05:00"},
                {"title": "March", "url": "https://example.com/new", "date": "2024-03-01"}
            ]})
        self.send(ARTICLE, "text/html")

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            return self.send_error(404)
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        schema = req.get("response_format", {}).get("json_schema", {}).get("schema", {})
        self.server.schemas.append(schema)
        if self.server.slow:
            self.server.delayed += 1
            time.sleep(3.0)
        output = {"title": "Quarterly data", "price": None, "count": 0, "explicit": None}
        self.send({"id": "fixture", "model": "local", "object": "chat.completion",
                   "choices": [{"index": 0, "finish_reason": "stop",
                                "message": {"role": "assistant", "content": json.dumps(output)}}],
                   "usage": {"prompt_tokens": 10, "completion_tokens": 12, "total_tokens": 22}})

    def log_message(self, *args):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust", type=base_url, required=True)
    parser.add_argument("--port", type=int, default=18843)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    checks = {}

    def check(name, result):
        checks[name] = bool(result)
        print(name, bool(result), flush=True)

    with ThreadingHTTPServer(("127.0.0.1", args.port), Provider) as server:
        server.schemas = []
        server.slow = False
        server.searches = server.delayed = 0
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        origin = f"http://127.0.0.1:{server.server_port}"
        schema = {"type": "object", "properties": {
            "title": {"type": "string"}, "count": {"type": "integer"},
            "price": {"type": "number"}, "explicit": {"type": ["string", "null"]}},
            "required": ["title"]}
        selection = {"type": "json", "schema": schema}

        def scrape(formats, **options):
            return request(args.rust, "/v2/scrape", {"url": origin + "/article", "fastMode": True,
                                                    "formats": formats, "timeout": 1500, **options})[:2]
        status, reply = scrape([selection], timeout=8000)
        doc = reply.get("data", {}).get("json") or {}
        props = server.schemas[0].get("properties", {}) if server.schemas else {}
        check("strict-schema", status == 200 and props.get("price", {}).get("type") == ["number", "null"]
              and props.get("title", {}).get("type") == "string")
        check("omit-synthetic-null", doc == {"title": "Quarterly data", "count": 0, "explicit": None})
        check("single-completion", len(server.schemas) == 1)
        server.slow = True
        status, reply = scrape(["markdown", selection], timeoutBehavior="return-partial")
        data = reply.get("data", {})
        meta = data.get("metadata", {})
        check("partial-with-primary", status == 200 and "Quarterly data" in data.get("markdown", "")
              and meta.get("partial") and meta.get("timedOutFormats") == ["json"] and "json" not in data)
        status, reply = scrape([selection], timeoutBehavior="return-partial")
        check("no-empty-partial", status == 408 and reply.get("code") == "SCRAPE_TIMEOUT")
        status, reply = scrape(["markdown", selection])
        check("fail-by-default", status == 408 and reply.get("code") == "SCRAPE_TIMEOUT")
        check("timeout-reached-provider", server.delayed == 3)
        for name, bounds, urls in [
            ("inclusive-date", {"from": "2024-02-29", "to": "2024-02-29"}, ["hit"]),
            ("no-undated-fallback", {"from": "2025-01-01"}, []),
            ("end-date", {"to": "2024-02-29"}, ["old", "hit"])
        ]:
            status, reply, _, _ = request(args.rust, "/v2/search", {"query": "calendar", "date": bounds, "limit": 5})
            hits = reply.get("data", {}).get("web") or []
            check(name, status == 200 and reply.get("success") is True and
                  [row["url"] for row in hits] == ["https://example.com/" + p for p in urls])
        check("search-reached-provider", server.searches >= 3)
        server.shutdown()
        thread.join()
    report = {"checks": checks, "passed": sum(checks.values()), "total": len(checks)}
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if report["passed"] != report["total"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
