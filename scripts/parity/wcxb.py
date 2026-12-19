#!/usr/bin/env python3
"""Compare both scrape APIs on the WCXB held-out HTML snapshots and labels."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import gzip
from html.parser import HTMLParser
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
from threading import Thread
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


class HtmlText(HTMLParser):
    HIDDEN = {"head", "script", "style", "template", "noscript"}
    BREAKS = {"article", "blockquote", "br", "dd", "div", "dl", "dt", "footer", "h1", "h2", "h3",
              "h4", "h5", "h6", "header", "li", "main", "nav", "ol", "p", "pre", "section", "table",
              "td", "th", "tr", "ul"}

    def __init__(self):
        super().__init__()
        self.hidden = []
        self.parts = []

    def handle_starttag(self, tag, attrs):
        if tag in self.HIDDEN:
            self.hidden.append(tag)
        if not self.hidden and tag in self.BREAKS:
            self.parts.append(" ")

    def handle_endtag(self, tag):
        if self.hidden and self.hidden[-1] == tag:
            self.hidden.pop()
        if not self.hidden and tag in self.BREAKS:
            self.parts.append(" ")

    def handle_data(self, data):
        if not self.hidden:
            self.parts.append(data)


def score(predicted, reference):
    predicted_words = Counter(re.findall(r"\w+", predicted.lower()))
    reference_words = Counter(re.findall(r"\w+", reference.lower()))
    if not reference_words and not predicted_words:
        return {"precision": 1.0, "recall": 1.0, "f1": 1.0}
    overlap = sum((predicted_words & reference_words).values())
    precision = overlap / sum(predicted_words.values()) if predicted_words else 0.0
    recall = overlap / sum(reference_words.values()) if reference_words else 0.0
    f1 = 2 * precision * recall / (precision + recall) if overlap else 0.0
    return {"precision": precision, "recall": recall, "f1": f1}


def scrape(api_port, url):
    request = Request(
        f"http://127.0.0.1:{api_port}/v2/scrape",
        json.dumps({"url": url, "formats": ["html"], "fastMode": True, "onlyMainContent": True, "timeout": 20_000}).encode(),
        {"Content-Type": "application/json"},
    )
    try:
        with urlopen(request, timeout=25) as response:
            payload = json.load(response)
            parser = HtmlText()
            parser.feed((payload.get("data") or {}).get("html") or "")
            parser.close()
            return response.status, " ".join("".join(parser.parts).split()) if payload.get("success") is True else ""
    except HTTPError as error:
        return error.code, ""
    except (URLError, TimeoutError, ValueError):
        return 0, ""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dataset", type=Path, required=True)
    parser.add_argument("--dataset-commit", required=True)
    parser.add_argument("--original-port", type=int, default=13004)
    parser.add_argument("--rust-port", type=int, default=13092)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    samples = sorted((args.dataset / "test" / "ground-truth").glob("*.json"))
    if len(samples) != 511:
        raise SystemExit(f"expected 511 held-out labels, found {len(samples)}")
    files = {label.stem: args.dataset / "test" / "html" / f"{label.stem}.html.gz" for label in samples}
    if any(not file.is_file() for file in files.values()):
        raise SystemExit("the held-out HTML snapshots are incomplete")

    class Fixture(BaseHTTPRequestHandler):
        def do_GET(self):
            file = files.get(self.path.removeprefix("/"))
            if file is None:
                self.send_error(404)
                return
            content = gzip.decompress(file.read_bytes())
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.send_header("Content-Length", str(len(content)))
            self.send_header("Content-Security-Policy", "sandbox; default-src 'none'")
            self.end_headers()
            self.wfile.write(content)

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            origin = f"http://127.0.0.1:{server.server_port}"

            def evaluate(entry):
                index, label = entry
                settings = json.loads(label.read_text(encoding="utf-8"))
                reference = settings["ground_truth"].get("main_content") or ""
                page_type = settings["_internal"]["page_type"]["primary"]
                row = {"id": label.stem, "page_type": "collection" if page_type == "category" else page_type}
                ports = (("rust", args.rust_port), ("original", args.original_port))
                for stack, port in ports if index % 2 else reversed(ports):
                    status, text = scrape(port, f"{origin}/{label.stem}")
                    row[stack] = {"status": status, "nonempty": bool(text), **score(text, reference)}
                return row

            with ThreadPoolExecutor(max_workers=4) as pool:
                rows = []
                for row in pool.map(evaluate, enumerate(samples)):
                    rows.append(row)
                    if len(rows) % 64 == 0:
                        print(f"Evaluated {len(rows)}/{len(samples)} paired pages", flush=True)
        finally:
            server.shutdown()
            thread.join()

    report = {"dataset_commit": args.dataset_commit, "split": "test", "pages": len(rows), "results": rows}
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
