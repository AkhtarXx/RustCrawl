"""Recompute paired release candidate checks from the published reports."""
import argparse
import json
from pathlib import Path

from verify_burst import summarize
from verify_release import compare, extraction, require

FILES = Path(__file__).resolve().parents[2] / "docs" / "benchmarks"

RUNTIMES = {
    "57438ce": "57438ce8a87e2ded8c92a9ce541a2277a98bb00e",
    "ebb46a3": "ebb46a37e9b3a1ef07915983646834fe42727251",
}

def read(runtime, name):
    return json.loads((FILES / f"cloudflare-{runtime}-{name}.json").read_text(encoding="utf8"))

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runtime", choices=RUNTIMES, nargs="?", default="57438ce")
    runtime = parser.parse_args().runtime
    parity, burst, wcxb = (read(runtime, name) for name in ("release", "burst", "wcxb"))
    for report in (parity, burst, wcxb):
        require(report["runtime"] == RUNTIMES[runtime], "runtime SHA")
        require(report["firecrawl_api_image"].endswith(
            "sha256:2c4391853529d581af5f961d492353c755ba5b1d78b3aa994480cbb42c595f4f"
        ), "reference digest")
        for field in ("binary_sha256", "playwright_image", "rust_source_archive_sha256"):
            require(report[field] == parity[field], field)
    compare(parity)
    source_rows = parity["source74"]["rows"]
    require(len(source_rows) == 74 and len({row["case"] for row in source_rows}) == 74, "source replay")
    require(all(row["match"] == (row["original_status"] == row["rust_status"] and not row["differences"])
                for row in source_rows), "source row status")
    matches = sum(row["match"] for row in source_rows)
    require(matches == parity["source74"]["matches"], "source total")
    print(f"Source PDF and shared Playwright matched {matches}/74")
    extraction(wcxb)
    expected = {f"{level}-{stack}" for level in ("pilot", "natural", "held") for stack in ("rust", "original")}
    stages = set(burst["samples"])
    require(stages == set(burst["results"]), "result keys")
    if runtime == "ebb46a3":
        expected |= {"held2-rust", "held2-original", "held3-rust"}
    require(stages == expected, "trial coverage")
    for stage, rows in burst["samples"].items():
        report = summarize(rows)
        require(report["stage"] == stage and report == burst["results"][stage], stage)
        print(json.dumps(report))

if __name__ == "__main__":
    main()
