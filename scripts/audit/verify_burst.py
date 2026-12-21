"""Recompute distributed burst counts, timings and overlap using the per-runner histograms."""
import base64
import json
import math
import zlib
from datetime import datetime
from collections import Counter
from pathlib import Path

from verify_release import compare, extraction, require

BASE = Path(__file__).resolve().parents[2] / "docs" / "benchmarks"
PREFIX = "cloudflare-2026-12-21-1e12d9c-9d4422d-"


def unpack(value):
    pairs = json.loads(zlib.decompress(base64.b64decode(value, validate=True)))
    require(all(isinstance(t, int) and isinstance(n, int) and n > 0 for t, n in pairs), "histogram")
    require(len(dict(pairs)) == len(pairs), "duplicate bin")
    return Counter(dict(pairs))


def quantile(hist, p):
    target = math.ceil(p * sum(hist.values()))
    count = 0
    for ms, freq in sorted(hist.items()):
        count += freq
        if count >= target:
            return ms
    raise ValueError("empty latency histogram")


def summarize(rows):
    require(len(rows) == 10 and {r["index"] for r in rows} == set(range(10)), "runner indices")
    stage = rows[0]["stage"]
    at = rows[0]["at"]
    held = stage.startswith("held")
    planned = 1000 if stage.startswith("pilot") else 10000
    starts, ends, latency, outcomes, kinds, statuses = [Counter() for _ in range(6)]
    ack = healthy = 0
    for row in rows:
        require(row["stage"] == stage and row["at"] == at and row["planned"] == planned, "schedule")
        require(row["hold_ms"] == (4500 if held else 0), "fixture delay")
        begin, finish, hist = [unpack(row[k]) for k in ("starts", "ends", "latency_ms")]
        sent = sum(begin.values())
        require(0 < sent == sum(finish.values()) == sum(hist.values()) <= planned, "counts")
        require(all(isinstance(v, int) and v >= 0 for k in ("valid_kinds", "status", "outcomes")
                    for v in row[k].values()), "invalid totals")
        require(sum(row["outcomes"].values()) == planned, "lost outcome")
        require(sum(row["valid_kinds"].values()) == row["outcomes"].get("valid", 0)
                <= row["status"].get("200", 0) <= sum(row["status"].values()) <= sent, "validation")
        for kind, pc in dict(html=64, slow=15, table=20, large=1).items():
            require(0 <= row["valid_kinds"].get(kind, 0) <= planned * pc / 100, "workload")
        starts.update(begin)
        ends.update(finish)
        latency.update(hist)
        outcomes.update(row["outcomes"])
        kinds.update(row["valid_kinds"])
        statuses.update(row["status"])
        healthy += int(row["before"] == row["after"] == 200)
        if held:
            require(at <= row["ack_start"] <= row["ack_end"] < at + row["hold_ms"], "ack schedule")
            require(0 <= row["ack_count"] <= sent, "TCP confirmation")
            ack += row["ack_count"]
    # End events at a millisecond boundary are removed before new sends.
    # Writes round up and the completion timestamps round down.
    pending = peak = 0
    for stamp in sorted(starts.keys() | ends.keys()):
        pending += starts[stamp] - ends[stamp]
        peak = max(peak, pending)
    require(pending == 0, "unfinished requests")
    duration = (max(ends) - min(starts) + 2) / 1000
    ratio = outcomes["valid"] / duration
    window = min(ends) - max(starts)
    if held and ack == planned * 10:
        require(max(starts) <= min(r["ack_start"] for r in rows)
                and max(r["ack_end"] for r in rows) <= min(ends), "ack window")
        require(window > 0 and peak == ack, "no overlap")
    return dict(stage=stage, sent=sum(starts.values()), peak=peak, tcp_confirmed=ack if held else None,
                common_ms=max(0, window), healthy=healthy, seconds=round(duration, 3),
                valid_per_second=round(ratio, 2), outcomes=dict(outcomes), statuses=dict(statuses),
                valid_kinds=dict(kinds), p50_ms=quantile(latency, .5), p95_ms=quantile(latency, .95),
                p99_ms=quantile(latency, .99), max_drift_ms=max(abs(r["drift_ms"]) for r in rows))


def read(name):
    return json.loads((BASE / (PREFIX + name + ".json")).read_text(encoding="utf-8"))


def main():
    data = read("release")
    require(data["rust_commit"] == "1e12d9c10980ce5b53d77fd44c9c813b7700b719", "runtime")
    require(data["original_image"].endswith("95bbb68648804b8bc5ee0433f980bb52d5c4a768168ec2a9a36a358e77d0ec80"), "upstream")
    compare(data)
    source = data["source74"]
    require([r["case"] for r in source["rows"]] == [r["case"] for r in data["parity74"]["rows"]],
            "profile keys")
    require(all(r["match"] == (r["rust_status"] == r["original_status"] and not r["differences"])
                for r in source["rows"]), "source comparison")
    require(sum(r["match"] for r in source["rows"]) == source["matches"], "source total")
    for replay in (source, data["parity74"]):
        stamps = replay["queue_success_timestamps"]
        values = [datetime.strptime(stamps[stack], "%Y-%m-%dT%H:%M:%S.%fZ")
                  for stack in ("original", "rust")]
        require(values[0] != values[1], "expected different queue timestamps")
        queue = next(r for r in replay["rows"] if r["case"] == "queue status")
        require(queue["differences"] == [".mostRecentSuccess"], "queue mismatch")
    require(data["parity74"]["matches"] == 65 and source["matches"] == 71, "published replay")
    print("Source profile", source["matches"], "/74")
    wcxb = read("wcxb")
    burst = read("burst")
    for other in (wcxb, burst):
        for k in ("rust_commit", "original_image", "rust_binaries_sha256", "source_archive_sha256"):
            require(other[k] == data[k], k)
    extraction(wcxb)
    expected = {f"{series}-{stack}" for series in ("pilot", "natural", "natural2", "held", "held2")
                for stack in ("rust", "original")}
    require(set(burst["samples"]) == set(burst["summary"]) == expected, "incomplete paired runs")
    require(len({rows[0]["at"] for rows in burst["samples"].values()}) == len(expected), "reused trial")
    for stage, rows in burst["samples"].items():
        result = summarize(rows)
        require(result["stage"] == stage and result == burst["summary"][stage], stage)
        total = 10000 if stage.startswith("pilot") else 100000
        require(result["healthy"] == 10 and result["sent"] == total and
                result["outcomes"] == {"valid": total} and result["statuses"] == {"200": total},
                f"{stage} response claims")
        if stage.startswith("held"):
            require(result["tcp_confirmed"] == result["peak"] == total, f"{stage} simultaneous clients")
        print(json.dumps(result))
    for series in ("natural", "held"):
        speeds = {}
        for stack in ("rust", "original"):
            pair = [burst["summary"][f"{series}{suffix}-{stack}"] for suffix in ("", "2")]
            valid = sum(run["outcomes"]["valid"] for run in pair)
            duration = sum(run["seconds"] for run in pair)
            speeds[stack] = valid / duration
            hist = Counter()
            for run in pair:
                for row in burst["samples"][run["stage"]]:
                    hist.update(unpack(row["latency_ms"]))
            print(f"{series} {stack} {valid} valid in {duration:.3f}s, {speeds[stack]:.2f}/s, "
                  f"pooled p95 {quantile(hist, .95)}ms p99 {quantile(hist, .99)}ms")
        print(f"{series} valid throughput ratio {speeds['rust']/speeds['original']:.3f}x")


if __name__ == "__main__":
    main()
