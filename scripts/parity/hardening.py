#!/usr/bin/env python3
"""Paired Firecrawl correctness and load checks against an owned loopback origin."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
import gzip
import html
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
from pathlib import Path
import re
import statistics
import threading
import time
import unicodedata
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


PLAIN = "PLAIN-FIRST 中文 العربية 👩🏽‍🔬\n  <tag> & A_B *literal*  \n\nPLAIN-END []{}\n"
MARKDOWN = "# MD-FIRST\n\n| Key | Value |\n| --- | --- |\n| MD-CELL | 日本語 |\n\n```rs\nlet a = [1, 2];\n```\n\nMD-END\n"
COPY = "The service publishes validated receipts after independent reconciliation and preserves the record for later review."
PAGES = 48
SLOW_SECONDS = 0.24


def page(content, head=""):
    return f'<!doctype html><html lang="en"><head><meta charset="utf-8">{head}</head><body>{content}</body></html>'


def main(content):
    return page(f"<main>{content}</main>")


def phrase(marker):
    return f"<p>{marker}. {COPY}</p>"


def large_text(count):
    return main("<h1>BULK-BEGIN</h1>" + "".join(phrase(f"RECORD-{i:05d}") for i in range(count))
                + "<h2>BULK-END</h2>")


RICH = page(
    "<nav>GLOBAL-MENU-NOISE</nav><aside>SIDE-MENU-NOISE</aside>"
    "<main><article><h1>REPORT-HEADLINE</h1>" + phrase("REPORT-LEDE")
    + '<div hidden>HIDDEN-TOOLTIP</div><div style="display:none">HIDDEN-MODAL</div>'
    '<table><caption>TABLE-TITLE</caption><thead><tr><th>Division</th><th>Balance</th></tr></thead>'
    '<tbody><tr><td>NORTH-DIVISION</td><td>£7,072.55</td></tr>'
    '<tr><td>SOUTH-DIVISION</td><td>−€3,100.20</td></tr></tbody></table>'
    "<ol><li>STEP-ONE<ul><li>STEP-ONE-DETAIL</li></ul></li><li>STEP-TWO</li></ol>"
    "<blockquote>QUOTE-WITNESS</blockquote><pre><code class='language-rust'>"
    "fn probe() {\n    let x = [1, 2];\n    let s = &quot;A_B &amp; é&quot;;\n}</code></pre>"
    '<p><a href="../reference?q=one&amp;v=2">REFERENCE-DOCUMENT</a></p>'
    + phrase("REPORT-FINAL") + "</article></main><footer>GLOBAL-FOOTER-NOISE</footer>",
    '<title>Technical bulletin</title><meta name="description" content="Reconciled results">'
    '<meta name="robots" content="index"><meta name="robots" content="follow"><base href="/docs/v3/">',
)

FIXTURES = {
    "/rich": RICH,
    "/unicode": main("<h1>UNICODE-START</h1><p>cafe\u0301 · Ελληνικά · 中文 · العربية · हिन्दी · 👩🏽‍🔬</p>"
                     "<p>1&#8239;234.56 · &lt;tag&gt; · A&amp;B</p><p>UNICODE-END</p>"),
    "/malformed": "<!doctype html><main><h1>MALFORMED-START</h1><p>ALPHA-PARAGRAPH"
                  "<p>BETA-PARAGRAPH<ul><li>FIRST-ITEM<li>SECOND-ITEM</ul><p>MALFORMED-END",
    "/scope": page("<nav>OUTSIDE-NAV</nav><main>" + phrase("SCOPED-START")
                   + "<details><summary>COLLAPSIBLE-TITLE</summary>" + phrase("COLLAPSIBLE-FACT")
                   + "</details><template>INERT-TEMPLATE</template><script>const noise = 'SCRIPT-SENTINEL';</script>"
                   "<section class='fixture-drop'>DROP-SECTION</section>"
                   "<section class='fixture-keep'>" + phrase("KEEP-SECTION") + "</section>"
                   + phrase("SCOPED-FINAL") + "</main>"),
    "/deep": main(phrase("DEEP-START") + "<div>" * 900 + phrase("DEEP-LEAF") + "</div>" * 900 + phrase("DEEP-END")),
    "/wide": main(phrase("WIDE-START") + "".join(f"<span> CELL-{i:05d} </span>" for i in range(5_000))
                  + phrase("WIDE-END")),
    "/bulk": large_text(1_350),
    "/extra-large": large_text(8_000),
    "/js": main("<h1 id='head'></h1><div id='body'></div><script>"
                "setTimeout(() => { head.textContent = 'RENDERED-HEADER'; "
                "document.querySelector('#body').textContent = 'RENDERED-END. " + COPY
                + "'; }, 100);</script>"),
    "/slow": main(phrase("SLOW-ORIGIN")),
    "/missing": main(phrase("HTTP-404-BODY")),
    "/soft-404": main(phrase("SAMPLE-SOFT-404-CONTENT")),
    "/empty": "",
}


class FixtureServer(ThreadingHTTPServer):
    request_queue_size = 128


class FixtureHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def send_body(self, status, content, mime, **headers):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(content)))
        for name, value in headers.items():
            self.send_header(name.replace("_", "-"), value)
        self.end_headers()
        try:
            self.wfile.write(content)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        parts = urlsplit(self.path)
        path = parts.path
        if path in {"/hop-a", "/hop-b", "/hop-c"}:
            destination = {"/hop-a": "/hop-b", "/hop-b": "/hop-c", "/hop-c": "/rich"}[path]
            self.send_body(302, b"", "text/plain", Location=destination)
        elif path == "/plaintext":
            self.send_body(200, PLAIN.encode(), "text/plain; charset=utf-8")
        elif path == "/markdown":
            self.send_body(200, MARKDOWN.encode(), "text/markdown; charset=utf-8")
        elif path == "/legacy":
            body = page("<main><p>LEGACY-START · François · Łódź · €73 · LEGACY-END</p></main>")
            self.send_body(200, body.replace('charset="utf-8"', 'charset="windows-1250"')
                           .encode("cp1250", errors="xmlcharrefreplace"), "text/html; charset=windows-1250")
        elif path == "/network":
            value = "HEADER-CORRECT" if self.headers.get("X-Fixture-Token") == "fixture-value" else "HEADER-MISSING"
            self.send_body(200, main(phrase(value)).encode(), "text/html; charset=utf-8")
        elif path == "/gzip":
            self.send_body(200, gzip.compress(main(phrase("GZIP-CONTENT")).encode()), "text/html; charset=utf-8",
                           Content_Encoding="gzip")
        elif path == "/robots.txt":
            content = f"User-agent: *\nDisallow: /blocked\nSitemap: {self.server.origin}/sitemap.xml\n"
            self.send_body(200, content.encode(), "text/plain; charset=utf-8")
        elif path == "/sitemap.xml":
            urls = "".join(f"<url><loc>{self.server.origin}/graph/{i}</loc></url>" for i in range(PAGES))
            self.send_body(200, ('<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">' + urls
                                 + "</urlset>").encode(), "application/xml")
        elif path.startswith("/graph/") and path[7:].isascii() and path[7:].isdecimal() and int(path[7:]) < PAGES:
            index = int(path[7:])
            neighbors = {(index + delta) % PAGES for delta in (1, 3, 7, 13)}
            links = "".join(f'<a href="/graph/{i}">Page {i}</a><a href="/graph/{i}#again">Duplicate</a>'
                            for i in sorted(neighbors))
            self.send_body(200, main(phrase(f"GRAPH-DOCUMENT-{index:02d}") + links
                                     + '<a href="/blocked">Outside scope</a>').encode(), "text/html; charset=utf-8")
        elif path == "/source.pdf" and self.server.pdf is not None:
            self.send_body(200, self.server.pdf, "application/pdf")
        elif path == "/multipage.pdf" and self.server.multipage_pdf is not None:
            self.send_body(200, self.server.multipage_pdf, "application/pdf")
        elif path in FIXTURES:
            if path == "/slow":
                wait = parse_qs(parts.query).get("wait", ["short"])[0]
                time.sleep(SLOW_SECONDS if wait == "short" else 2)
            self.send_body(404 if path == "/missing" else 200, FIXTURES[path].encode(), "text/html; charset=utf-8")
        else:
            self.send_body(404, b"FIXTURE-NOT-FOUND", "text/plain; charset=utf-8")


@dataclass
class Case:
    name: str
    path: str
    required: tuple = ()
    forbidden: tuple = ()
    options: dict = field(default_factory=dict)
    exact: str | None = None
    metadata: dict = field(default_factory=dict)
    ordered: tuple = ()
    subpath: str | None = None
    expected_status: int | None = None
    document_status: int | None = None


def corpus(pdf, multipage_pdf):
    rich = ("REPORT-HEADLINE", "REPORT-LEDE", "NORTH-DIVISION", "£7,072.55", "SOUTH-DIVISION", "−€3,100.20",
            "STEP-ONE-DETAIL", "STEP-TWO", "QUOTE-WITNESS", "let x = [1, 2];", 'let s = "A_B & é";',
            "REFERENCE-DOCUMENT", "REPORT-FINAL")
    chrome = ("GLOBAL-MENU-NOISE", "SIDE-MENU-NOISE", "GLOBAL-FOOTER-NOISE")
    hidden = ("HIDDEN-TOOLTIP", "HIDDEN-MODAL")
    cases = [
        Case("rich-main", "/rich", rich, chrome + hidden, metadata={"title": "Technical bulletin",
             "description": "Reconciled results"}, ordered=("REPORT-HEADLINE", "REPORT-LEDE", "NORTH-DIVISION",
             "SOUTH-DIVISION", "QUOTE-WITNESS", "REPORT-FINAL")),
        Case("rich-full", "/rich", rich + chrome, options={"onlyMainContent": False}),
        Case("links-base", "/rich", options={"formats": ["markdown", "links"]}, subpath="/docs/reference?q=one&v=2"),
        Case("unicode-and-entities", "/unicode", ("UNICODE-START", "café", "Ελληνικά", "中文", "العربية", "हिन्दी",
                                                "👩🏽‍🔬", "1\u202f234.56", "<tag>", "A&B", "UNICODE-END")),
        Case("malformed-markup", "/malformed", ("MALFORMED-START", "ALPHA-PARAGRAPH", "BETA-PARAGRAPH",
                                                 "FIRST-ITEM", "SECOND-ITEM", "MALFORMED-END")),
        Case("scope-and-collapsible", "/scope", ("SCOPED-START", "COLLAPSIBLE-TITLE", "COLLAPSIBLE-FACT",
                                                "KEEP-SECTION", "SCOPED-FINAL"),
             ("OUTSIDE-NAV", "INERT-TEMPLATE", "SCRIPT-SENTINEL", "DROP-SECTION"),
             {"excludeTags": [".fixture-drop"]}),
        Case("include-selector", "/scope", ("KEEP-SECTION",), ("SCOPED-START", "SCOPED-FINAL", "COLLAPSIBLE-FACT"),
             {"includeTags": [".fixture-keep"]}),
        Case("deep-dom-900", "/deep", ("DEEP-START", "DEEP-LEAF", "DEEP-END")),
        Case("wide-dom-5000", "/wide", ("WIDE-START", "CELL-00000", "CELL-02499", "CELL-04999", "WIDE-END")),
        Case("bulk-1350", "/bulk", tuple(f"RECORD-{i:05d}" for i in range(1_350)), ordered=("BULK-BEGIN", "BULK-END")),
        Case("bulk-8000", "/extra-large", tuple(f"RECORD-{i:05d}" for i in range(8_000)),
             ordered=("BULK-BEGIN", "BULK-END")),
        Case("plain-exact", "/plaintext", options={"fastMode": True}, exact=PLAIN),
        Case("markdown-exact", "/markdown", options={"fastMode": True}, exact=MARKDOWN),
        Case("browser-plain-exact", "/plaintext", options={"waitFor": 250}, exact=PLAIN),
        Case("browser-markdown-exact", "/markdown", options={"waitFor": 250}, exact=MARKDOWN),
        Case("browser-javascript", "/js", ("RENDERED-HEADER", "RENDERED-END"), options={"waitFor": 350}),
        Case("legacy-encoding", "/legacy", ("LEGACY-START", "François", "Łódź", "€73", "LEGACY-END")),
        Case("redirect-chain", "/hop-a", rich, metadata={"url": "/rich"}),
        Case("gzip-origin", "/gzip", ("GZIP-CONTENT",)),
        Case("request-header", "/network", ("HEADER-CORRECT",), ("HEADER-MISSING",),
             {"headers": {"X-Fixture-Token": "fixture-value"}}),
        Case("origin-404", "/missing", ("HTTP-404-BODY",), document_status=404),
        Case("soft-404", "/soft-404", ("SAMPLE-SOFT-404-CONTENT",), document_status=200),
        Case("zero-byte-response", "/empty", document_status=200),
        Case("invalid-selector-type", "/scope", options={"includeTags": 42}, expected_status=400),
        Case("invalid-format", "/rich", options={"formats": ["fixture-invalid"]}, expected_status=400),
        Case("slow-timeout", "/slow?wait=long", options={"timeout": 1_000}, expected_status=408),
    ]
    if pdf:
        cases.append(Case("single-chunk-pdf", "/source.pdf", ("Quarterly Field Notes", "Observations")))
    if multipage_pdf:
        markers = tuple(f"PAGE-EVIDENCE-{page:03d}" for page in range(1, 25))
        cases.append(Case("pdf-24-pages", "/multipage.pdf", markers, ordered=markers))
        cases.append(Case("pdf-cap-3", "/multipage.pdf", markers[:3], markers[3:],
                          options={"parsers": [{"type": "pdf", "maxPages": 3}]}))
    return cases


class RejectRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def request(base, path, payload=None, timeout=30):
    headers = {"Accept": "application/json"}
    body = None
    if payload is not None:
        body = json.dumps(payload).encode()
        headers["Content-Type"] = "application/json"
    req = Request(base + path, data=body, headers=headers)
    start = time.perf_counter()
    try:
        with build_opener(ProxyHandler({}), RejectRedirect()).open(req, timeout=timeout) as response:
            status, raw = response.status, response.read()
    except HTTPError as error:
        status, raw = error.code, error.read()
        error.close()
    except (URLError, TimeoutError, ConnectionError) as error:
        return 0, {"error": str(error)}, (time.perf_counter() - start) * 1000, 0
    elapsed = (time.perf_counter() - start) * 1000
    try:
        return status, json.loads(raw), elapsed, len(raw)
    except (ValueError, UnicodeError):
        return status, {"error": "non-JSON response"}, elapsed, len(raw)


def check_case(base, origin, case, nonce):
    separator = "&" if "?" in case.path else "?"
    url = f"{origin}{case.path}{separator}sample={nonce}"
    payload = {"url": url, "formats": ["markdown"], "timeout": 20_000, **case.options}
    status, response, elapsed, size = request(base, "/v2/scrape", payload)
    data = response.get("data") or {}
    metadata = data.get("metadata") or {}
    raw_markdown = data.get("markdown") or ""
    # Treat Markdown punctuation escapes and Unicode composition as equivalent for semantic checks.
    rendered = unicodedata.normalize("NFC", html.unescape(re.sub(r"\\([^\w\s])", r"\1", raw_markdown)))
    errors = {}
    if case.expected_status:
        if status != case.expected_status or response.get("success") is not False:
            errors["error_contract"] = [case.expected_status, status, response.get("success")]
    else:
        if status != 200 or response.get("success") is not True:
            errors["api_success"] = [status, response.get("success")]
        if case.document_status is not None and metadata.get("statusCode") != case.document_status:
            errors["origin_status"] = [case.document_status, metadata.get("statusCode")]
        # Token sets avoid searching thousands of markers across a long result.
        records = set(re.findall(r"RECORD-\d{5}", rendered)) if len(case.required) > 1_000 else None
        missing = [item for item in case.required if (item not in records if records is not None else item not in rendered)]
        unexpected = [item for item in case.forbidden if item in rendered]
        if missing:
            errors["missing"] = {"count": len(missing), "sample": missing[:12]}
        if unexpected:
            errors["unexpected"] = unexpected
        cursor = 0
        for token in case.ordered:
            index = rendered.find(token, cursor)
            if index < 0:
                errors["order"] = token
                break
            cursor = index + len(token)
        if case.exact is not None and raw_markdown != case.exact:
            errors["exact_text"] = {"expected_chars": len(case.exact), "actual_chars": len(raw_markdown),
                                    "actual": raw_markdown[:260]}
        for key, expected in case.metadata.items():
            observed = metadata.get(key)
            if key == "url" and isinstance(observed, str):
                observed = urlsplit(observed).path
            if observed != expected:
                errors.setdefault("metadata", {})[key] = [expected, observed]
        if case.subpath is not None and origin + case.subpath not in data.get("links", []):
            errors["links"] = (data.get("links") or [])[:8]
    return {"case": case.name, "status": status, "code": response.get("code"), "ms": round(elapsed, 2),
            "response_bytes": size, "markdown_chars": len(raw_markdown), "errors": errors,
            "api_error": response.get("error") if errors and not data else None}


def summarize(rows, seconds):
    latencies = sorted(row["ms"] for row in rows)
    passed = sum(not row["errors"] for row in rows)
    return {"passed": passed, "total": len(rows), "seconds": round(seconds, 3),
            "successful_per_second": round(passed / seconds, 2),
            "p50_ms": round(statistics.median(latencies), 2),
            "p95_ms": latencies[math.ceil(len(rows) * 0.95) - 1], "max_ms": latencies[-1],
            "statuses": {str(code): sum(row["status"] == code for row in rows)
                         for code in sorted({row["status"] for row in rows})},
            "rows": rows}


def stress(base, origin, cases, concurrency, count, label, seconds=0):
    stop = threading.Event()
    probes = []

    def monitor():
        while not stop.is_set():
            status, _, elapsed, _ = request(base, "/health/readiness", timeout=3)
            probes.append({"status": status, "ms": round(elapsed, 2), "errors": {} if status == 200 else {"http": status}})
            stop.wait(0.25)

    def scrape_one(i):
        return check_case(base, origin, cases[i % len(cases)], f"{label}-{i}")

    probe_thread = threading.Thread(target=monitor, daemon=True)
    probe_thread.start()
    start = time.perf_counter()
    rows = []
    try:
        with ThreadPoolExecutor(max_workers=concurrency) as pool:
            while not rows or time.perf_counter() - start < seconds:
                first = len(rows)
                rows.extend(pool.map(scrape_one, range(first, first + count)))
    finally:
        elapsed = time.perf_counter() - start
        stop.set()
        probe_thread.join()
    summary = summarize(rows, elapsed)
    summary["readiness"] = summarize(probes, elapsed)
    del summary["readiness"]["rows"]
    if seconds:
        summary["rows"] = [row for row in rows if row["errors"]][:100]
    return summary


def run_queue(base, path, payload, expected):
    start = time.perf_counter()
    status, accepted, _, _ = request(base, path, payload)
    if status != 200 or not accepted.get("id"):
        return {"status": status, "passed": False, "accept": accepted}
    url = path + "/" + accepted["id"]
    docs = []
    pages = 0
    result = {}
    visited = set()
    deadline = start + 100
    while time.perf_counter() < deadline:
        status, result, _, _ = request(base, url, timeout=8)
        state = result.get("status")
        if status != 200 or state in {"failed", "cancelled"}:
            break
        if state != "completed":
            time.sleep(0.2)
            continue
        docs.extend(result.get("data", []))
        pages += 1
        next_url = result.get("next")
        if not next_url:
            break
        parsed = urlsplit(next_url)
        if not parsed.path.startswith(urlsplit(url).path) or next_url in visited:
            break
        visited.add(next_url)
        url = parsed.path + ("?" + parsed.query if parsed.query else "")
    text = [doc.get("markdown", "") for doc in docs]
    missing = [item for item in expected if not any(item in document for document in text)]
    return {"passed": result.get("status") == "completed" and not missing and len(docs) == len(expected),
            "seconds": round(time.perf_counter() - start, 3), "state": result.get("status"), "http_status": status,
            "documents": len(docs), "expected": len(expected), "missing": missing, "pages": pages}


def workflows(base, origin, label):
    opts = {"formats": ["markdown"], "timeout": 20_000}
    wanted = {f"{origin}/graph/{i}" for i in range(PAGES)}
    status, value, ms, _ = request(base, "/v2/map", {"url": origin, "sitemap": "only", "limit": 90})
    actual = {x.get("url") for x in value.get("links", [])}
    result = {"sitemap": {"status": status, "passed": status == 200 and wanted <= actual, "ms": round(ms, 2),
                          "expected": len(wanted), "missing": sorted(wanted - actual), "extra": sorted(actual - wanted)}}
    batch_urls = [f"{origin}/graph/{i}?sample=batch-{label}" for i in range(32)]
    result["batch"] = run_queue(base, "/v2/batch/scrape", {"urls": batch_urls, **opts},
                                [f"GRAPH-DOCUMENT-{i:02d}" for i in range(32)])
    result["crawl"] = run_queue(base, "/v2/crawl", {"url": f"{origin}/graph/0", "limit": PAGES,
                                "includePaths": ["/graph/.*"], "crawlEntireDomain": True,
                                "ignoreQueryParameters": True,
                                "sitemap": "skip", "scrapeOptions": opts},
                                [f"GRAPH-DOCUMENT-{i:02d}" for i in range(PAGES)])
    return result


def base_url(value):
    parsed = urlsplit(value)
    if parsed.scheme != "http" or parsed.hostname != "127.0.0.1" or not parsed.port or parsed.path not in {"", "/"} \
            or parsed.query or parsed.fragment or parsed.username is not None or parsed.password is not None:
        raise argparse.ArgumentTypeError("use a direct IPv4 loopback HTTP base URL with a port")
    return value.rstrip("/")


def cli():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original", type=base_url)
    parser.add_argument("--rust", required=True, type=base_url)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--fixture-port", type=int, default=0)
    parser.add_argument("--pdf", type=Path)
    parser.add_argument("--multipage-pdf", type=Path)
    parser.add_argument("--quick", action="store_true")
    parser.add_argument("--soak-seconds", type=int, default=0)
    args = parser.parse_args()
    pdf = args.pdf.read_bytes() if args.pdf else None
    multipage_pdf = args.multipage_pdf.read_bytes() if args.multipage_pdf else None
    fixture = FixtureServer(("127.0.0.1", args.fixture_port), FixtureHandler)
    fixture.pdf = pdf
    fixture.multipage_pdf = multipage_pdf
    fixture.origin = f"http://127.0.0.1:{fixture.server_port}"
    thread = threading.Thread(target=fixture.serve_forever, daemon=True)
    thread.start()
    case_set = corpus(pdf, multipage_pdf)
    stages = {
        "accuracy": (1, len(case_set), case_set),
        "mixed-c8": (8, 64, [case_set[i] for i in (0, 3, 6, 7, 8, 9, 12, 18)]),
        "browser-c6": (6, 24, [case_set[i] for i in (13, 14, 15)]),
        "burst-c24": (24, 120, [case_set[i] for i in (0, 3, 6, 7, 8, 9, 18, 20)] + [
            Case("slow-origin", "/slow", ("SLOW-ORIGIN",))]),
        "burst-c48": (48, 144, [case_set[i] for i in (3, 7, 9, 11, 12, 18)] + [
            Case("slow-origin", "/slow", ("SLOW-ORIGIN",))]),
    }
    if args.soak_seconds:
        stages["soak-c16"] = (16, 64, [case_set[i] for i in (0, 7, 8, 9, 11, 12, 18)] + [
            Case("slow-origin", "/slow", ("SLOW-ORIGIN",))])
    stacks = {"rust": args.rust}
    if args.original:
        stacks = {"original": args.original, **stacks}
    results = {"origin": fixture.origin, "results": {name: {} for name in stacks}}
    order = list(stacks)
    try:
        for index, (name, (concurrency, count, cases)) in enumerate(stages.items()):
            if args.quick and name != "accuracy":
                break
            # Alternate worker order so one implementation does not always go first.
            for stack in order if index % 2 == 0 else reversed(order):
                code, _, _, _ = request(stacks[stack], "/health/readiness")
                if code != 200:
                    raise RuntimeError(f"{stack} has failed its health check (HTTP {code})")
                summary = stress(stacks[stack], fixture.origin, cases, concurrency, count, name,
                                 seconds=args.soak_seconds if name == "soak-c16" else 0)
                results["results"][stack][name] = summary
                args.output.write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
                print(f"{stack} {name} {summary['passed']}/{summary['total']} p95={summary['p95_ms']}ms", flush=True)
        if not args.quick:
            for stack in reversed(order):
                result = workflows(stacks[stack], fixture.origin, stack)
                results["results"][stack]["workflows"] = result
                args.output.write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
                print(f"{stack} workflows " + " ".join(f"{name}={item['passed']}" for name, item in result.items()),
                      flush=True)
        results["complete"] = True
        args.output.write_text(json.dumps(results, ensure_ascii=False, indent=2), encoding="utf-8")
    finally:
        fixture.shutdown()
        fixture.server_close()


if __name__ == "__main__":
    cli()
