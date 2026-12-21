#!/usr/bin/env python3
"""Inventory every path in the pinned Firecrawl tree and apply the reviewed source map."""

import argparse
import csv
from fnmatch import fnmatchcase
import io
from pathlib import Path, PurePosixPath
import re
import subprocess


BASELINE = "2d4c8144b78d92ff6f83bb2a25f2563a20a7c7ab"
ROOT = Path(__file__).resolve().parents[2]
NATIVE = "apps/api/native/crates/firecrawl-core/"
FIELDS = ("upstream_path", "git_object", "scope", "status", "rust_paths", "evidence")
SOURCE = re.compile(r"(/tests?/|/__[^/]+__/|/fixtures/|/snips/|\.(test|spec)\.)")
CRATES = {
    "api": "server", "core": "core", "crawler": "crawler", "llm": "llm",
    "queue": "queue", "scrape": "scrape", "search": "search", "services": "services",
    "telemetry": "telemetry", "types": "types", "worker": "worker", "cli": "cli",
}


def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args])


def source_paths(repo):
    tree = git(repo, "ls-tree", "-rz", BASELINE)
    for item in tree.rstrip(b"\0").split(b"\0"):
        header, path = item.split(b"\t", maxsplit=1)
        _mode, kind, oid = header.decode("ascii").split()
        yield path.decode("utf-8"), kind, oid


def resolve_target(value):
    if ":" not in value:
        return value
    crate, file = value.split(":", maxsplit=1)
    return f"crates/firecrawl-{CRATES[crate]}/src/{file}"


def load_rules():
    rules = []
    file = ROOT / "scripts/audit/source-map.tsv"
    with file.open(encoding="utf-8", newline="") as reader:
        for row in csv.DictReader(reader, delimiter="\t"):
            patterns = row["patterns"].split(";")
            targets = [resolve_target(path) for path in row["targets"].split(";") if path]
            for target in targets:
                if not (ROOT / target).is_file():
                    raise ValueError(f"Invalid Rust target {target} for {patterns[0]}")
            rules.append((patterns, row["status"], "; ".join(targets), row["evidence"]))
    return rules


def scope(path):
    if path.startswith(("apps/api/native/", "apps/local/")):
        return "upstream Rust and bindings"
    if path.startswith(("apps/api/", "apps/playwright-service-ts/", "apps/go-html-to-md-service/",
                        "apps/nuq-postgres/")):
        return "self-host server and services"
    if path.startswith("firecrawl-cli/"):
        return "CLI"
    if re.match(r"apps/[^/]+-sdk/", path):
        return "client SDKs"
    return "repository and ecosystem"


def classify(repo, path, kind, oid, rules):
    group = scope(path)
    filename = PurePosixPath(path).name
    if kind != "blob":
        return group, "repository metadata", "", f"Tracked Git entry of type {kind}."
    if path.startswith(NATIVE):
        native = "crates/firecrawl-core/" + path.removeprefix(NATIVE)
        local = ROOT / native
        if local.is_file():
            original = git(repo, "cat-file", "blob", oid).replace(b"\r\n", b"\n")
            identical = original == local.read_bytes().replace(b"\r\n", b"\n")
            evidence = ("Exact content after newline normalization." if identical else
                        "Same upstream Rust file in the vendored core, with local differences.")
            return group, "Rust retained" if identical else "Rust adapted", native, evidence
    if group == "client SDKs":
        detail = ("Upstream Rust client SDK; independent of the server." if path.startswith("apps/rust-sdk/") else
                  "Language-specific client package with a separate compatibility contract.")
        return group, "outside server scope", "", detail
    if path.startswith(("apps/test-site/", "apps/siem/", "examples/", "skills/", "firecrawl-cli-skills/",
                        "firecrawl-skills/", "firecrawl-workflows/", "img/")):
        return group, "outside server scope", "", "Separate site, integration, example, skill or upstream asset."
    if SOURCE.search(path) or path.startswith(("apps/api/requests/", "apps/api/samples/")):
        return group, "supporting file", "", "Upstream test, fixture, example request or test asset."
    for patterns, status, targets, evidence in rules:
        if any(fnmatchcase(path, pattern) for pattern in patterns):
            return group, status, targets, evidence
    if group == "CLI":
        return group, "unverified counterpart", "", "Upstream CLI path without a per-file implementation match."
    if path.startswith(("apps/api/src/", "apps/local/src/", "apps/playwright-service-ts/")) and (
        filename.endswith((".rs", ".ts", ".js")) and not filename.endswith(".d.ts")
    ):
        return group, "unverified counterpart", "", "Runtime source without a verified path-level counterpart."
    return group, "supporting file", "", "Build, package, configuration, documentation or repository artifact."


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("upstream", type=Path, help="Git checkout with the pinned upstream commit")
    parser.add_argument("--check", action="store_true", help="compare against the checked-in ledger")
    args = parser.parse_args()
    rules = load_rules()
    output = ROOT / "docs/upstream-file-ledger.csv"
    stream = io.StringIO(newline="")
    writer = csv.writer(stream, lineterminator="\n")
    writer.writerow(FIELDS)
    count = 0
    for path, kind, oid in source_paths(args.upstream):
        disposition = classify(args.upstream, path, kind, oid, rules)
        if disposition[1] == "unverified counterpart":
            raise SystemExit(f"Review the unmapped runtime path {path}")
        writer.writerow((path, oid, *disposition))
        count += 1
    data = stream.getvalue()
    if args.check:
        if output.read_text(encoding="utf-8") != data:
            raise SystemExit("Ledger differs from the pinned tree and reviewed mapping.")
    else:
        output.write_text(data, encoding="utf-8", newline="\n")
    print(f"Verified {count} tracked entries at {BASELINE}")


if __name__ == "__main__":
    main()
