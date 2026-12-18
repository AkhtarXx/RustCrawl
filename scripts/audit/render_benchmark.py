#!/usr/bin/env python3
"""Render the recorded paired benchmark and capacity figures."""

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.patches import FancyBboxPatch


ROOT = Path(__file__).resolve().parents[2]
REPORT = ROOT / "docs/benchmarks/cloudflare-2026-12-18-final.json"
ASSET = ROOT / "docs/assets/benchmark.png"
INK, SUBTLE, AMBER, GREY = "#F8FAFC", "#A8B4C5", "#FEB36D", "#8295AD"
GROUND, PANEL, LINE = "#101824", "#182334", "#29384C"


def card(ax, title, caption, original, rust, unit, lower, *, percent=False, show_ratio=True):
    ax.set(xlim=(0, 1), ylim=(0, 1), aspect="auto")
    ax.axis("off")
    ax.add_patch(FancyBboxPatch((0.006, 0.03), 0.988, 0.94, boxstyle="round,pad=0.003,rounding_size=0.044",
                                facecolor=PANEL, edgecolor=LINE, linewidth=1.05))
    ax.text(0.061, 0.81, title, color=INK, fontsize=14, weight="bold", va="center")
    ax.text(0.061, 0.66, caption, color=SUBTLE, fontsize=10, va="center")
    if show_ratio and not percent:
        multiplier = original / rust if lower else rust / original
        ax.text(0.936, 0.81, f"{multiplier:.2f}×", ha="right", color=AMBER, fontsize=17, weight="bold", va="center")
    maximum = 100 if percent else max(original, rust)
    for y, label, value, color in [(0.45, "Firecrawl", original, GREY), (0.25, "RustCrawl", rust, AMBER)]:
        ax.text(0.061, y, label, color=INK, fontsize=10, va="center")
        ax.barh(y, 0.50, left=0.23, height=0.065, color=LINE, edgecolor="none")
        ax.barh(y, 0.50 * value / maximum, left=0.23, height=0.065, color=color, edgecolor="none")
        value_label = f"{value:.2f}%" if percent else f"{value:,.2f} {unit}"
        ax.text(0.936, y, value_label, color=INK, fontsize=10, weight="bold", ha="right", va="center")


def render_capacity(report, asset):
    summary = json.loads(report.read_text(encoding="utf-8"))["summary"]
    original, rust = summary["original-volume"], summary["rust-volume"]
    if min(original["total"], rust["total"]) < 1_000_000:
        raise ValueError("the capacity figure requires a complete volume run for both stacks")
    fig, axs = plt.subplots(2, 2, figsize=(11.8, 6.1), facecolor=GROUND)
    fig.subplots_adjust(left=0.047, right=0.953, top=0.767, bottom=0.139, hspace=0.14, wspace=0.07)
    fig.text(0.05, 0.925, "RustCrawl capacity test", color=INK, fontsize=26, weight="bold")
    fig.text(0.05, 0.849, "Pinned Firecrawl vs. RustCrawl on four private Cloudflare replicas per stack",
             color=SUBTLE, fontsize=12)
    card(axs[0, 0], f"{rust['total']:,} requests per stack", "Wall time at 256 clients per replica",
         original["wall_seconds"] / 60, rust["wall_seconds"] / 60, "min", True, show_ratio=False)
    card(axs[0, 1], "Valid HTTP scrapes", "Content-verified responses per second during the volume run",
         original["valid_per_second"], rust["valid_per_second"], "/s", False)
    for axis, width in zip(axs[1, :], (6250, 12500), strict=True):
        original_burst, rust_burst = (summary[f"{stack}-burst-{width}"] for stack in ("original", "rust"))
        card(axis, f"{width * 8:,}-client burst", "Share of all attempts with verified content",
             100 * original_burst["valid"] / (width * 8), 100 * rust_burst["valid"] / (width * 8),
             "%", False, percent=True)
    fig.text(0.05, 0.061, f"Verified volume responses  ·  Firecrawl {original['valid']:,}/{original['total']:,}  ·  RustCrawl {rust['valid']:,}/{rust['total']:,}",
             color=SUBTLE, fontsize=10)
    fig.savefig(asset, dpi=150, facecolor=GROUND)
    plt.close(fig)


def main():
    replay = json.loads(REPORT.read_text(encoding="utf-8"))["controlled"]["results"]
    upstream, rust = replay["original"], replay["rust"]
    fig, axs = plt.subplots(2, 2, figsize=(11.8, 6.1), facecolor=GROUND)
    fig.subplots_adjust(left=0.047, right=0.953, top=0.767, bottom=0.139, hspace=0.14, wspace=0.07)
    fig.text(0.05, 0.925, "RustCrawl performance", color=INK, fontsize=26, weight="bold")
    fig.text(0.05, 0.849, "Original Firecrawl vs. RustCrawl on one private Linux runner",
             color=SUBTLE, fontsize=12)
    card(axs[0, 0], "48 concurrent requests", "p95 latency  /  lower is better",
         upstream["burst-c48"]["p95_ms"] / 1000, rust["burst-c48"]["p95_ms"] / 1000, "s", True)
    card(axs[0, 1], "120-second soak", "Successful requests  /  higher is better",
         upstream["soak-c16"]["successful_per_second"], rust["soak-c16"]["successful_per_second"], "/s", False)
    card(axs[1, 0], "8 concurrent requests", "p95 latency  /  lower is better",
         upstream["mixed-c8"]["p95_ms"] / 1000, rust["mixed-c8"]["p95_ms"] / 1000, "s", True)
    card(axs[1, 1], "48-document crawl", "Time to completion  /  lower is better",
         upstream["workflows"]["crawl"]["seconds"], rust["workflows"]["crawl"]["seconds"], "s", True)
    burst_original, burst_rust = upstream["burst-c48"], rust["burst-c48"]
    fig.text(0.05, 0.061, f"4 vCPU  ·  Same fixtures  ·  48-client burst checks: Firecrawl {burst_original['passed']}/{burst_original['total']}, RustCrawl {burst_rust['passed']}/{burst_rust['total']}",
             color=SUBTLE, fontsize=10)
    ASSET.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(ASSET, dpi=150, facecolor=GROUND)
    plt.close(fig)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capacity", type=Path, help="render the four-replica capacity report")
    parser.add_argument("--output", type=Path, default=ASSET.with_name("capacity.png"))
    args = parser.parse_args()
    if args.capacity:
        render_capacity(args.capacity, args.output)
    else:
        main()
