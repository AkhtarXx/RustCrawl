"""Run the additional v2 checks against a loopback RustCrawl with local fixtures enabled."""
import argparse
import base64
import json
import struct
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from hardening import base_url, request


HTML = """<!doctype html><html role="main"><head>
<title>Technical notes</title><link rel="canonical" href="https://example.org/notes">
<script type="application/ld+json">{"@type":"Article","name":"Technical notes"}</script>
</head><body><h1>Technical notes</h1><p>""" + "Detailed technical documentation covering structured data and rendering. " * 6 + """</p>
<ul><li id="s1"><b>Red</b><a href="/red">Order</a></li><li><b>Blue</b></li></ul>
<p>team@example.org +1 (415) 555-0199</p>
<script>setTimeout(() => {
  const ready = document.createElement('p');
  ready.id = 'ready';
  ready.textContent = 'RENDERED ' + window.innerWidth + ' ' +
     (matchMedia('(prefers-color-scheme: dark)').matches ? 'DARK' : 'LIGHT');
  document.body.appendChild(ready);
}, 250)</script></body></html>"""


FILES = {
    "/parse-text.pdf": "application/pdf",
    "/sample.docx": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
}


class Site(BaseHTTPRequestHandler):
    def do_GET(self):
        raw = HTML.encode()
        if self.path in FILES:
            raw = (Path(__file__).parent / "fx" / self.path[1:]).read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", FILES.get(self.path, "text/html; charset=utf-8"))
        self.send_header("ETag", '"review-38"')
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *args):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust", type=base_url, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    results = {}

    def check(name, ok):
        results[name] = bool(ok)
        print(name, results[name], flush=True)

    with ThreadingHTTPServer(("127.0.0.1", 0), Site) as site:
        server = threading.Thread(target=site.serve_forever, daemon=True)
        server.start()
        origin = f"http://127.0.0.1:{site.server_port}"

        def scrape(**options):
            status, body, _, _ = request(args.rust, "/v2/scrape", {
                "url": origin + "/", "timeout": 15000, **options})
            return status, body.get("data") or {}, body.get("code")

        status, data, _ = scrape(fastMode=True, formats=[
            "rawBase64", "markdown", "emails", "phoneNumbers", {"type": "links", "includeText": True},
            {"type": "parse", "rules": {"items": {"selector": "li", "type": "list",
             "output": {"name": "b", "href": "a@href"}}}}])
        check("main-content-regression", status == 200 and "Detailed technical documentation" in data.get("markdown", ""))
        check("combined-rawBase64", data.get("rawBase64") == base64.b64encode(HTML.encode()).decode())
        check("contact-email", data.get("emails") == ["team@example.org"])
        check("contact-phone", data.get("phoneNumbers") == ["+14155550199"])
        # Upstream runs performParse after transformHtml resolves href values.
        parsed = data.get("parsed")
        check("nested-css", parsed == {"items": [
            {"name": "Red", "href": origin + "/red"}, {"name": "Blue", "href": None}]})
        check("links-with-text", data.get("linksWithText") == [{"url": origin + "/red", "text": "Order"}])
        meta = data.get("metadata", {})
        check("etag", meta.get("etag") == '"review-38"')
        check("canonical", meta.get("canonicalUrl") == "https://example.org/notes")
        check("json-ld", meta.get("jsonLd") == [{"@type": "Article", "name": "Technical notes"}])
        check("headings", any(h.get("text") == "Technical notes" for h in meta.get("headings", [])))
        for path in ("/", *FILES):
            source = HTML.encode() if path == "/" else (Path(__file__).parent / "fx" / path[1:]).read_bytes()
            status, combined, _ = scrape(url=origin + path, formats=["rawBase64", "markdown"])
            suffix = "html" if path == "/" else path.split(".")[-1]
            check("combined-default-" + suffix,
                  status == 200 and combined.get("rawBase64") == base64.b64encode(source).decode()
                  and bool((combined.get("markdown") or "").strip()))
        status, data, _ = scrape(waitFor="#ready", colorScheme="dark", viewport={"width": 640, "height": 480},
                                 formats=["markdown", {"type": "screenshot", "format": "png",
                                          "clip": {"x": 1, "y": 2, "width": 170, "height": 90}}])
        check("selector-viewport-dark", status == 200 and "RENDERED 640 DARK" in data.get("markdown", ""))
        shot = base64.b64decode(data.get("screenshot", "").partition(",")[2])
        check("png-clip", shot.startswith(b"\x89PNG") and struct.unpack(">II", shot[16:24]) == (170, 90))
        status, data, _ = scrape(formats=[{"type": "screenshot", "format": "webp", "selector": "h1",
                                           "settleAnimations": True}])
        shot = base64.b64decode(data.get("screenshot", "").partition(",")[2])
        check("webp-selector", status == 200 and shot[:4] == b"RIFF" and shot[8:12] == b"WEBP")
        for name, options in [
            ("invalid-viewport", {"viewport": {"width": 1, "height": 1}}),
            ("invalid-selector", {"waitFor": "123"}),
            ("invalid-css", {"formats": [{"type": "parse", "rules": {"x": "["}}]}),
            ("conflicting-capture", {"formats": [{"type": "screenshot", "selector": "p", "fullPage": True}]})
        ]:
            check(name, scrape(**options)[0] == 400)
        status, _, code = scrape(formats=["summary"])
        check("no-model-preflight", status == 400 and code == "LLM_NOT_CONFIGURED")
        site.shutdown()
        server.join()
    report = {"passed": sum(results.values()), "total": len(results), "checks": results,
              "observed_nested_css": json.loads(json.dumps(parsed).replace(origin, "<fixture>"))}
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if not all(results.values()):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
