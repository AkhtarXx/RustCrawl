"""End-to-end v2 checks. Requires an isolated API, a Rust browser and local test access."""
import argparse
import json
import struct
import threading
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from hardening import request, base_url


def png():
    def chunk(name, payload):
        return struct.pack(">I", len(payload)) + name + payload + struct.pack(">I", zlib.crc32(name + payload))
    header = struct.pack(">2I5B", 96, 80, 8, 0, 0, 0, 0)
    pixels = (b"\0" + bytes(range(96))) * 80
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")


IMAGE = png()
PDF = (Path(__file__).parent / "fx" / "parse-text.pdf").read_bytes()
MARKDOWN = b"[Readable](https://example.org/page) ![logo](/logo.png) and \x60[code](link)\x60."
HTML = b"""<!doctype html><html><body>
<main><h1>Fixture</h1><p>Measurement of railway signals at the research institute. Test data used to verify output formats.</p>
<p><a href="/destination">Readable</a></p>
<img alt="Company logo" src="/logo.png"><img alt="Duplicate" src="/repeat.png">
<div role="dialog" aria-label="Cookies">CONSENT-BANNER</div>
<div role="dialog" aria-label="Newsletter">SUBSCRIBE-BANNER</div>
<iframe srcdoc="<p>FRAME-TEXT</p>"></iframe>
<div id="track" style="overflow:auto;width:200px;height:50px"><div style="width:2000px">Gallery</div></div>
<script>
fetch('/private-sample').then(r=>r.text());
fetch('/data/stock').then(r=>r.json()).then(v=>{
  const p=document.createElement('p'); p.id='loaded'; p.textContent='Count '+v.n; document.querySelector('main').append(p);
});
</script></main></body></html>"""


class Origin(BaseHTTPRequestHandler):
    pdf_requests = 0

    def do_GET(self):
        body, mime = HTML, "text/html"
        if self.path == "/repair.pdf":
            Origin.pdf_requests += 1
            body = PDF[:128] if Origin.pdf_requests == 1 else PDF
            mime = "application/pdf"
        elif self.path == "/data/stock":
            body, mime = b'{"n":137}', "application/json"
        elif self.path == "/private-sample":
            body, mime = b"NOT-REQUESTED", "text/plain"
        elif self.path.endswith(".png"):
            body, mime = IMAGE, "image/png"
        elif self.path == "/negotiated" and self.headers.get("Accept", "").startswith("text/markdown"):
            body, mime = MARKDOWN, "text/markdown"
        elif self.path == "/robots.txt":
            body, mime = b"User-agent: *\nAllow: /\n", "text/plain"
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust", type=base_url, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    checks = {}

    def check(name, passed, status):
        print(name, bool(passed), status, flush=True)
        checks[name] = {"passed": bool(passed), "status": status}

    with ThreadingHTTPServer(("127.0.0.1", 0), Origin) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        origin = f"http://127.0.0.1:{server.server_port}"

        def scrape(path="/", **options):
            status, result, _, _ = request(args.rust, "/v2/scrape", {
                "url": origin + path, "timeout": 15000, **options})
            return status, result.get("data") or {}, result.get("code")

        direct = {"type": "markdown", "includeLinks": False, "includeImages": False,
                  "sourcePreference": ["markdown-direct"]}
        status, doc, _ = scrape("/negotiated", formats=[direct], fastMode=True)
        check("negotiation", status == 200 and doc.get("metadata", {}).get("markdownSource") == "markdown-direct", status)
        check("markdown-link-image-code", doc.get("markdown", "").strip() == "Readable  and \x60[code](link)\x60.", status)
        status, _, code = scrape("/negotiated", formats=[direct], headers={"accept": "text/html"}, fastMode=True)
        check("honor-caller-accept", status == 422 and code == "SCRAPE_MARKDOWN_NOT_AVAILABLE", status)
        opts = {"type": "images", "enrich": ["dimensions", "classification", "file"], "dedupe": "visual"}
        status, doc, _ = scrape(formats=[opts], fastMode=True)
        images = doc.get("images", [])
        details = doc.get("imageDetails") or []
        check("image-visual-dedup", status == 200 and images == [origin + "/logo.png"], status)
        check("image-details", details == [{"url": origin + "/logo.png", "width": 96, "height": 80,
                                             "classification": "logo", "alt": "Company logo"}], status)
        check("unconfigured-file-warning", "not configured" in doc.get("warning", ""), status)
        status, doc, _ = scrape("/repair.pdf", formats=["markdown"], fastMode=True)
        check("pdf-prefix-recovery", status == 200 and len(doc.get("markdown", "")) > 30
              and Origin.pdf_requests == 2, status)
        network = {"type": "network", "urls": [origin + "/data/*"]}
        status, doc, _ = scrape(formats=["markdown", "html", network], waitFor="#loaded", includeFrames=True,
                                dismissCookies=True, dismissPopups=True, onlyMainContent=False)
        responses = doc.get("network") or []
        check("capture-filter", status == 200 and len(responses) == 1 and responses[0].get("url") == origin + "/data/stock"
              and responses[0].get("status") == 200 and responses[0].get("encoding") == "utf8"
              and responses[0].get("body") == '{"n":137}', status)
        text = doc.get("markdown", "")
        check("rendered-content", "Count 137" in text, status)
        check("same-origin-frame", "FRAME-TEXT" in text, status)
        check("modal-removal", "Fixture" in text and "BANNER" not in text, status)
        status, doc, _ = scrape(formats=["html"], waitFor="#loaded", includeFrames=False, onlyMainContent=False)
        html = doc.get("html", "")
        check("frame-exclusion", status == 200 and "Fixture" in html and "FRAME-TEXT" not in html and "<iframe" not in html, status)
        check("capture-opt-in", "network" not in doc and "imageDetails" not in doc, status)
        status, doc, _ = scrape(formats=[{"type": "network", "urls": [origin + "/absent"]}], waitFor="#loaded")
        check("capture-empty", status == 200 and doc.get("network") == [], status)
        status, doc, _ = scrape(actions=[
            {"type": "scroll", "selector": "#track", "direction": "right", "amount": 50, "maxScrolls": 2},
            {"type": "executeJavascript", "script": "document.getElementById('track').scrollLeft"}])
        actions = doc.get("actions") or {}
        check("scroll-pixels", status == 200 and (actions.get("javascriptReturns") or [{}])[0].get("value") == 100, status)
        check("action-outcomes", [(a["type"], a["status"]) for a in actions.get("outcomes", [])]
              == [("scroll", "applied"), ("executeJavascript", "applied")], status)
        invalid = {
            "invalid-network": {"formats": [{"type": "network", "urls": ["*"]}]},
            "network-raw-conflict": {"formats": ["rawBase64", network]},
            "duplicate-source": {"formats": [{**direct, "sourcePreference": ["markdown-direct"] * 2}]},
            "invalid-images": {"formats": [{**opts, "detailed": False}]},
            "invalid-scroll": {"actions": [{"type": "scroll", "maxScrolls": 51}]},
            "invalid-frames": {"includeFrames": "yes"},
        }
        for name, options in invalid.items():
            status, _, _ = scrape(**options)
            check(name, status == 400, status)
        server.shutdown()
        thread.join()
    report = {"checks": checks, "total": len(checks), "passed": sum(c["passed"] for c in checks.values())}
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if report["passed"] != report["total"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
