#!/usr/bin/env python3
"""Compare extraction on a small set of public sources using known content."""

import argparse
import html
import json
import re
import time
import unicodedata
from dataclasses import dataclass
from pathlib import Path

from hardening import base_url, request


@dataclass(frozen=True)
class Task:
    name: str
    url: str
    markers: tuple[str, ...]
    wait_for: int = 0
    pdf: bool = False


TASKS = (
    Task(
        "rendered-quotes",
        "https://quotes.toscrape.com/js/",
        ("Albert Einstein", "Jane Austen", "Marilyn Monroe"),
        wait_for=450,
    ),
    Task(
        "product-catalog",
        "https://books.toscrape.com/",
        ("Tipping the Velvet", "£53.74", "Sharp Objects", "£47.82"),
    ),
    Task(
        "long-technical-document",
        "https://peps.python.org/pep-0008/",
        (
            "Maximum Line Length",
            "Source File Encoding",
            "Function Annotations",
            "Variable Annotations",
        ),
    ),
    Task(
        "database-documentation",
        "https://www.postgresql.org/docs/17/transaction-iso.html",
        (
            "Read Committed Isolation Level",
            "Repeatable Read Isolation Level",
            "Serializable Isolation Level",
            "phantom read",
        ),
    ),
    Task(
        "multi-column-research-pdf",
        "https://arxiv.org/pdf/1706.03762",
        ("Attention Is All You Need", "Transformer", "BLEU", "Conclusion"),
        pdf=True,
    ),
)


def normalize(value: str) -> str:
    value = unicodedata.normalize("NFKC", html.unescape(value))
    value = re.sub(r"\\([^\w\s])", r"\1", value)
    return " ".join(value.casefold().split())


def check(base: str, task: Task) -> dict:
    body = {"url": task.url, "timeout": 30_000, "formats": ["markdown"]}
    if task.wait_for:
        body["waitFor"] = task.wait_for
    status, response, elapsed, _ = request(base, "/v2/scrape", body, timeout=35)
    data = response.get("data") or {}
    markdown = data.get("markdown") or ""
    text = normalize(markdown)
    missing = [marker for marker in task.markers if normalize(marker) not in text]
    metadata = data.get("metadata") or {}
    origin = metadata.get("statusCode")
    pages = metadata.get("numPages")
    multiple_pages = not task.pdf or isinstance(pages, int) and pages > 1
    return {
        "task": task.name,
        "url": task.url,
        "passed": status == 200
        and response.get("success") is True
        and origin == 200
        and not missing
        and multiple_pages,
        "api_status": status,
        "origin_status": origin,
        "code": response.get("code"),
        "milliseconds": round(elapsed, 2),
        "markdown_characters": len(markdown),
        "pages": pages,
        "expected_markers": list(task.markers),
        "missing_markers": missing,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original", type=base_url, required=True)
    parser.add_argument("--rust", type=base_url, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    services = [("original", args.original), ("rust", args.rust)]
    rows = []
    for index, task in enumerate(TASKS):
        order = services if index % 2 == 0 else list(reversed(services))
        for service, base in order:
            row = {"stack": service, **check(base, task)}
            rows.append(row)
            print(
                f"{service} {task.name} passed={row['passed']} HTTP={row['api_status']}",
                flush=True,
            )
            time.sleep(0.75)
    args.output.write_text(
        json.dumps({"complete": True, "rows": rows}, indent=2, ensure_ascii=False)
        + "\n",
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
