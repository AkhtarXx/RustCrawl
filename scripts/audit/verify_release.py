"""Recompute the release tables from the published measurements (standard library only)."""
import argparse
import csv
import json
import math
import re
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
    for key in ("extensions", "reference_extensions"):
        if key in data:
            suite = data[key]
            require(len(suite["checks"]) == suite["total"] == 22, f"{key} checks")
            require(sum(r["passed"] for r in suite["checks"].values()) == suite["passed"], f"{key} total")
            print(f"{key} {suite['passed']}/{suite['total']} against Rust-specific assertions")
    runs = data["repeat"]["runs"]
    require(data["repeat"]["concurrency"] == 48 and len(runs) == 8, "48-client trials")
    require([t["stack"] for t in runs] == ["original", "rust", "rust", "original"] * 2,
            "alternating trial order")
    speeds = {}
    for stack in ("original", "rust"):
        accuracy = data["hardening"][stack]["accuracy"]
        require(len(accuracy["rows"]) == accuracy["total"] == 29, "incomplete strict checks")
        require(sum(not r["errors"] for r in accuracy["rows"]) == accuracy["passed"], "strict total")
        trials = [t for t in data["repeat"]["runs"] if t["stack"] == stack]
        require(sorted(t["trial"] for t in trials) == [1, 2, 3, 4], "missing trial")
        require(all(t["total"] == 144 and sum(t["statuses"].values()) == 144 for t in trials),
                "incomplete trial")
        for run in trials:
            require(0 <= run["passed"] <= run["statuses"].get("200", 0) and run["seconds"] > 0,
                    f"{stack} trial counts")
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
    require(report["independent_generators"] == report["api_replicas"] == 2, "soak topology")
    require(report["retry_count"] == 0, "soak retries")
    require(abs(report["original"]["started_unix"]-report["rust"]["started_unix"]) < 2, "soak start skew")
    speeds = {}
    for stack in ("original", "rust"):
        s = report[stack]
        require(s["complete"] and s["seconds"] >= 1800 and s["configured_clients"] == 64, "duration or width")
        require(set(s["by_workload"]) == {"html", "search", "browser", "slow", "large", "table"}, "soak mix")
        require(0 < s["peak_inflight_clients"] <= s["configured_clients"], "soak clients")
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
    parser.add_argument("--build", choices=["0ff6a89", "0121149"], default="0ff6a89")
    args = parser.parse_args()
    with (docs / "upstream-file-ledger.csv").open(encoding="utf-8", newline="") as file:
        paths = list(csv.DictReader(file))
    counts = Counter(row["status"] for row in paths if row["upstream_path"].startswith("apps/api/src/"))
    print(f"Ledger {len(paths)} paths, API source {dict(counts)}")
    if args.build == "0ff6a89":
        verify_bundle(args.reports, "", False)
        return
    prior = verify_bundle(args.reports, "0121149-legacy-", False)
    current = verify_bundle(args.reports, "0121149-9d4422d-", True)
    require(prior["rust_commit"] == current["rust_commit"] == "01211491340bf895c6159b5f9e2117103f58777a",
            "unexpected runtime commit")
    for key in ("rust_binaries_sha256", "source_archive_sha256", "original_browser_image"):
        require(prior[key] == current[key], f"{key} changed between comparisons")
    require(current["original_source_tag"] == "sha-9d4422dcd4fd-linux-amd64", "unexpected reference")
    require(current["original_image"].endswith("sha256:95bbb68648804b8bc5ee0433f980bb52d5c4a768168ec2a9a36a358e77d0ec80"),
            "reference digest")
    prior_report = json.loads((args.reports / "cloudflare-2026-12-21-release.json").read_text(encoding="utf-8"))
    require(prior_report["original_image"] == prior["original_image"], "baseline digest changed")
    matches = {r["case"]:r["match"] for r in prior_report["parity74"]["rows"]}
    for report in (prior, current):
        require({r["case"]:r["previous_match"] for r in report["parity74"]["rows"]} == matches, "history mismatch")
    a, b = (d["parity74"]["matches"] for d in (prior, current))
    print(f"Same Rust binaries, earlier image {a}/74, audited source image {b}/74")
    windows = json.loads((args.reports / "windows-2026-12-21-0121149.json").read_text(encoding="utf-8"))
    require(windows["rust_commit"] == current["rust_commit"], "Windows revision")
    for key, expected in [("provider_fixtures", 11), ("browser_extensions", 22), ("upgrades", 21)]:
        run = windows[key]
        passed = sum(v["passed"] if isinstance(v, dict) else v for v in run["checks"].values())
        require(passed == run["passed"] == run["total"] == len(run["checks"]) == expected, key)
    live = windows["live_scrapes"]
    require(len(live) == 5 and len({row["url"] for row in live}) == 5, "live corpus")
    require([row["url"] for row in live if not row["passed"]] == [windows["pdf_retry"]["url"]], "live retry")
    require(windows["pdf_retry"]["passed"] and windows["pdf_retry"]["pages"] == 15, "PDF retry")
    print("Windows provider checks 11/11, browser extensions 22/22, upgrade checks 21/21")
    print("Live scrapes 4/5 first pass, PDF passed on retry. Full compatibility remains unverified.")


def verify_bundle(reports, prefix, source_image):
    baseline = None
    comparisons = [("release", compare), ("wcxb", extraction)]
    if not source_image:
        comparisons.append(("soak", soak))
    for name, verify in comparisons:
        path = reports / f"cloudflare-2026-12-21-{prefix}{name}.json"
        report = json.loads(path.read_text(encoding="utf-8"))
        keys = ("rust_commit", "rust_binaries_sha256", "original_image", "original_browser_image",
                "source_archive_sha256", "rust_toolchain", "rust_build")
        if baseline is None:
            baseline = report
            print(f"Build {report['rust_commit'][:7]} against {report['original_image'].split(':')[-1][:12]}")
            binaries = report["rust_binaries_sha256"]
            require(set(binaries) == {"firecrawl-api", "firecrawl-browser", "firecrawl-worker"}, "binaries")
            for digest in [*binaries.values(), report["source_archive_sha256"]]:
                require(re.fullmatch(r"[a-f0-9]{64}", digest), "invalid checksum")
        require(all(report[k] == baseline[k] for k in keys), "release pins differ between measurements")
        verify(report)
    return baseline


if __name__ == "__main__":
    main()
