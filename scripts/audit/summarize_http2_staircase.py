#!/usr/bin/env python3
"""Summarize the independent-generator HTTP/2 burst checkpoint files."""

import argparse
import base64
from collections import Counter, defaultdict
import gzip
import json
from pathlib import Path
import zlib


TIERS = (256, 512, 1000, 2000, 4000, 6000, 8000, 10000)
PACED_TIERS = {4000: (10_000, 1250), 10000: (20_000, 2000)}


def wire_peak(drivers):
    buckets = defaultdict(lambda: [0, 0])
    for driver in drivers:
        epoch = driver["wire_events_epoch_ms"]
        data = zlib.decompress(base64.b64decode(driver["wire_events_zlib_b64"], validate=True))
        opened = closed = 0
        for offset, event, count in json.loads(data):
            if event not in (-1, 1) or count < 1 or offset < 0:
                raise ValueError("invalid HTTP/2 wire trace event")
            buckets[epoch + offset][event == -1] += count
            if event == 1:
                opened += count
            else:
                closed += count
        if opened != closed or opened != driver["http2_requests_headers_written"]:
            raise ValueError("wire trace does not match written request count")

    active = observed = upper = 0
    for _, (starts, ends) in sorted(buckets.items()):
        upper = max(upper, active + starts)
        active += starts - ends
        if active < 0:
            raise ValueError("a trace closed more requests than it opened")
        observed = max(observed, active)
    if active:
        raise ValueError("the trace ends with requests still open")
    return observed, upper


def summarize(data, cap, total_per_driver=10_000, arrival_rate=None):
    drivers = data["drivers"]
    if len(drivers) != 10 or len({row["generator"] for row in drivers}) != 10:
        raise ValueError("expected ten distinct generator VMs")
    for row in drivers:
        if not row["complete"] or row["dispatch_cap"] != cap or row["total"] != total_per_driver:
            raise ValueError("incomplete or mismatched shard")
        if row.get("scheduled_arrivals_per_second") != arrival_rate:
            raise ValueError("unexpected offer rate")
        if sum(row["outcomes"].values()) != row["total"]:
            raise ValueError("an attempt has no outcome")
        if row["valid"] and set(row["http_protocol"]) != {"HTTP/2"}:
            raise ValueError("an unexpected transport protocol was used")
    observed, upper = wire_peak(drivers)
    outcomes = sum((Counter(row["outcomes"]) for row in drivers), Counter())
    if data["summary"]["outcomes"] != outcomes or data["summary"]["valid"] != outcomes["valid"]:
        raise ValueError("stage totals do not match generator outcomes")
    p99_all = [row["latency_all"]["p99_ms"] for row in drivers]
    p99_sent = [row["latency_dispatch_valid"]["p99_ms"] for row in drivers if row["valid"]]
    edge_challenges = sum(
        count
        for row in drivers
        for label, count in row["diagnostics"]["denial_signatures"].items()
        if json.loads(label).get("mitigation") == "challenge"
    )
    result = {
        **data["summary"],
        "configured_dispatch_cap": 10 * cap,
        "requests_with_headers_written": sum(row["http2_requests_headers_written"] for row in drivers),
        "measured_sent_pending_peak": observed,
        "sent_pending_peak_upper_bound": upper,
        "sum_of_individual_sent_pending_peaks": sum(row["peak_http2_sent_pending"] for row in drivers),
        "all_attempt_p99_range_ms": [min(p99_all), max(p99_all)],
        "valid_dispatch_p99_range_ms": [min(p99_sent), max(p99_sent)] if p99_sent else [],
        "edge_challenges": edge_challenges,
        "prewarm_statuses": dict(sum((Counter(row["prewarm_statuses"]) for row in drivers), Counter())),
    }
    if observed > upper or upper > len(drivers) * total_per_driver:
        raise ValueError("impossible in-flight count")
    for row in drivers:
        row.pop("generator")
        for sample in row["diagnostics"]["denial_samples"]:
            sample.pop("ray", None)
    return {"summary": result, "drivers": drivers}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkpoints", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--paced", action="store_true", help="summarize the paired paced-arrival reruns")
    parser.add_argument("--wire-traces", type=Path, help="store the wire events in a separate gzip JSON file")
    args = parser.parse_args()
    results = {}
    tiers = PACED_TIERS if args.paced else dict.fromkeys(TIERS, (10_000, None))
    variant = "-paced" if args.paced else ""
    for cap, (count, rate) in tiers.items():
        for stack in ("rust", "original"):
            file = args.checkpoints / f"evidence-burst-step-{cap}{variant}-{stack}.json"
            if file.is_file():
                results.setdefault(str(cap * 10), {})[stack] = summarize(
                    json.loads(file.read_text(encoding="utf-8")), cap, count, rate
                )
    if args.wire_traces:
        if len(results) != len(tiers) or any(len(stacks) != 2 for stacks in results.values()):
            raise ValueError("publication requires all paired tiers")
        traces = {}
        for cap, stacks in results.items():
            traces[cap] = {}
            for stack, stage in stacks.items():
                traces[cap][stack] = [
                    {
                        "replica": row["replica"],
                        "http2_requests_headers_written": row["http2_requests_headers_written"],
                        "wire_events_epoch_ms": row.pop("wire_events_epoch_ms"),
                        "wire_events_zlib_b64": row.pop("wire_events_zlib_b64"),
                    }
                    for row in stage["drivers"]
                ]
        wire_json = json.dumps(traces, separators=(",", ":")).encode("utf-8")
        args.wire_traces.write_bytes(gzip.compress(wire_json, mtime=0))
    args.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
    for cap, stacks in results.items():
        for stack, row in stacks.items():
            info = row["summary"]
            print(cap, stack, info["measured_sent_pending_peak"], info["valid"], info["outcomes"])


if __name__ == "__main__":
    main()
