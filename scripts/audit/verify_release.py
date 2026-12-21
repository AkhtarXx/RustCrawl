"""Recompute the release tables from the published measurements (standard library only)."""
import argparse
import csv
import json
import math
import statistics
from collections import Counter
from pathlib import Path


def require(condition, message):
    if not condition:
        raise ValueError(message)


def compare(data):
    replay = data["parity74"]
    rows = replay["rows"]
    require(len(rows) == replay["total"] == 74, "incomplete replay")
    require(len({r["case"] for r in rows}) == 74, "duplicate case")
    for row in rows:
        match = row["original_status"] == row["rust_status"] and not row["differences"]
        require(match == row["match"], row["case"])
    matched = sum(r["match"] for r in rows)
    require(replay["matches"] == matched, "replay total")
    codes = sum(r["original_status"] != r["rust_status"] for r in rows)
    gains = [r["case"] for r in rows if r["match"] and not r["previous_match"]]
    losses = [r["case"] for r in rows if not r["match"] and r["previous_match"]]
    print(f"Changes from previous replay {len(gains)} new matches, {len(losses)} regressions")
    print(f"Replay {matched}/74, {codes} status and {74-matched-codes} same-status differences")
    extra = data["upgrade"]
    require(extra["passed"] == sum(extra["checks"].values()), "regression count")
    require(extra["total"] == len(extra["checks"]), "regression total")
    print(f"Rust-only checks {extra['passed']}/{extra['total']}")
    speeds = {}
    for stack in ("original", "rust"):
        accuracy = data["hardening"][stack]["accuracy"]
        require(len(accuracy["rows"]) == accuracy["total"] == 29, "incomplete strict checks")
        require(sum(not r["errors"] for r in accuracy["rows"]) == accuracy["passed"], "strict total")
        trials = [t for t in data["repeat"]["runs"] if t["stack"] == stack]
        require(sorted(t["trial"] for t in trials) == [1, 2, 3, 4], "missing trial")
        require(all(t["total"] == 144 and sum(t["statuses"].values()) == 144 for t in trials),
                "incomplete trial")
        passed = sum(t["passed"] for t in trials)
        seconds = sum(t["seconds"] for t in trials)
        speeds[stack] = passed / seconds
        p95 = statistics.median(t["p95_ms"] for t in trials)
        print(f"{stack} strict {accuracy['passed']}/29, repeats {passed}/576 in {seconds:.3f} s, "
              f"{speeds[stack]:.2f} valid/s, median trial p95 {p95:.2f} ms")
    print(f"Repeat valid throughput ratio {speeds['rust'] / speeds['original']:.3f}x")


def extraction(report):
    rows = report["results"]
    require(len(rows) == len({r["id"] for r in rows}) == report["pages"] == 511, "WCXB pages")
    require(report["split"] == "test", "WCXB split")
    for stack in ("original", "rust"):
        scores = [r[stack] for r in rows]
        for s in scores:
            p, r = s["precision"], s["recall"]
            require(0 <= p <= 1 and 0 <= r <= 1, "precision or recall")
            require(math.isclose(s["f1"], 2*p*r/(p+r) if p+r else 0, abs_tol=1e-8), "F1")
        print(f"{stack} WCXB macro F1 {statistics.mean(s['f1'] for s in scores):.6f}, "
              f"nonempty {sum(s['nonempty'] for s in scores)}/511")


def soak(report):
    speeds = {}
    for stack in ("original", "rust"):
        s = report[stack]
        require(s["complete"] and s["seconds"] >= 1800 and s["configured_clients"] == 64, "duration or width")
        counts = Counter()
        for mix in s["by_workload"].values():
            counts.update(mix)
        require(counts == Counter(s["outcomes"]) and sum(counts.values()) == s["total"], "soak totals")
        require(counts["valid"] == s["valid"], "valid count")
        speeds[stack] = s["valid"] / s["seconds"]
        print(f"{stack} soak {s['valid']}/{s['total']}, {speeds[stack]:.2f} valid/s, "
              f"p99 {s['latency_all']['p99_ms']} ms")
    print(f"Soak valid throughput ratio {speeds['rust'] / speeds['original']:.3f}x")


def main():
    docs = Path(__file__).resolve().parents[2] / "docs"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reports", type=Path, default=docs / "benchmarks")
    args = parser.parse_args()
    with (docs / "upstream-file-ledger.csv").open(encoding="utf-8", newline="") as file:
        paths = list(csv.DictReader(file))
    counts = Counter(row["status"] for row in paths if row["upstream_path"].startswith("apps/api/src/"))
    print(f"Ledger {len(paths)} paths, API source {dict(counts)}")
    baseline = None
    for name, verify in (("release", compare), ("wcxb", extraction), ("soak", soak)):
        path = args.reports / f"cloudflare-2026-12-21-{name}.json"
        report = json.loads(path.read_text(encoding="utf-8"))
        pins = tuple(report[k] for k in ("rust_commit", "rust_binaries_sha256", "original_image",
                                         "original_browser_image", "source_archive_sha256"))
        if baseline is None:
            baseline = pins
        require(pins == baseline, "release pins differ between measurements")
        verify(report)


if __name__ == "__main__":
    main()
