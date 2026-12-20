"""Alternate the original and Rust services across four equal, disjoint 48-client trials."""
import argparse
import json
import threading
from pathlib import Path

from hardening import Case, FixtureHandler, FixtureServer, base_url, corpus, stress


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original", type=base_url, required=True)
    parser.add_argument("--rust", type=base_url, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    cases = {c.name: c for c in corpus(None, None)}
    chosen = [cases[k] for k in ("unicode-and-entities", "deep-dom-900", "bulk-1350",
                                 "plain-exact", "markdown-exact", "gzip-origin")]
    chosen.append(Case("slow-origin", "/slow", ("SLOW-ORIGIN",)))
    stacks = [("original", args.original), ("rust", args.rust)]
    results = {"profile": "burst-c48", "concurrency": 48, "cases": [c.name for c in chosen], "runs": []}
    with FixtureServer(("127.0.0.1", 0), FixtureHandler) as fixture:
        fixture.pdf = fixture.multipage_pdf = None
        fixture.origin = f"http://127.0.0.1:{fixture.server_port}"
        server = threading.Thread(target=fixture.serve_forever, daemon=True)
        server.start()
        try:
            for trial in range(4):
                for label, api in stacks if trial % 2 == 0 else reversed(stacks):
                    stage = f"repeat-{trial}"
                    result = stress(api, fixture.origin, chosen, 48, 144, stage)
                    results["runs"].append({"trial": trial + 1, "stack": label, **result})
                    print(label, trial + 1, result["passed"], result["p95_ms"], flush=True)
        finally:
            fixture.shutdown()
            server.join()
    args.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
