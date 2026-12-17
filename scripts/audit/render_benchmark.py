#!/usr/bin/env python3
"""Render the README benchmark artwork from the recorded paired run."""

import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.patches import FancyBboxPatch


ROOT = Path(__file__).resolve().parents[2]
REPORT = ROOT / "docs/benchmarks/cloudflare-2026-12-17.json"
ASSET = ROOT / "docs/assets/benchmark.png"
INK, SUBTLE, AMBER, GREY = "#F8FAFC", "#A8B4C5", "#FEB36D", "#8295AD"
GROUND, PANEL, LINE = "#101824", "#182334", "#29384C"


def card(ax, title, caption, original, rust, unit, lower):
    ax.set(xlim=(0, 1), ylim=(0, 1), aspect="auto")
    ax.axis("off")
    ax.add_patch(FancyBboxPatch((0.006, 0.03), 0.988, 0.94, boxstyle="round,pad=0.003,rounding_size=0.044",
                                facecolor=PANEL, edgecolor=LINE, linewidth=1.05))
    multiplier = original / rust if lower else rust / original
    ax.text(0.061, 0.81, title, color=INK, fontsize=14, weight="bold", va="center")
    ax.text(0.061, 0.66, caption, color=SUBTLE, fontsize=10, va="center")
    ax.text(0.936, 0.81, f"{multiplier:.2f}×", ha="right", color=AMBER, fontsize=17, weight="bold", va="center")
    maximum = max(original, rust)
    for y, label, value, color in [(0.45, "Original", original, GREY), (0.25, "Rust", rust, AMBER)]:
        ax.text(0.061, y, label, color=INK, fontsize=10, va="center")
        ax.barh(y, 0.56, left=0.23, height=0.065, color=LINE, edgecolor="none")
        ax.barh(y, 0.56 * value / maximum, left=0.23, height=0.065, color=color, edgecolor="none")
        ax.text(0.936, y, f"{value:.2f} {unit}", color=INK, fontsize=10, weight="bold", ha="right", va="center")


def main():
    replay = json.loads(REPORT.read_text(encoding="utf-8"))["paired_after_markdown_fix"]["results"]
    upstream, rust = replay["original"], replay["rust"]
    fig, axs = plt.subplots(2, 2, figsize=(11.8, 6.1), facecolor=GROUND)
    fig.subplots_adjust(left=0.047, right=0.953, top=0.767, bottom=0.139, hspace=0.14, wspace=0.07)
    fig.text(0.05, 0.925, "Firecrawl serving performance", color=INK, fontsize=26, weight="bold")
    fig.text(0.05, 0.849, "Original Firecrawl vs. the Rust port on one private Linux runner",
             color=SUBTLE, fontsize=12)
    card(axs[0, 0], "48 concurrent requests", "p95 latency  /  lower is better",
         upstream["burst-c48"]["p95_ms"] / 1000, rust["burst-c48"]["p95_ms"] / 1000, "s", True)
    card(axs[0, 1], "60-second soak", "Successful requests  /  higher is better",
         upstream["soak-c16"]["successful_per_second"], rust["soak-c16"]["successful_per_second"], "/s", False)
    card(axs[1, 0], "32-document batch", "Time to completion  /  lower is better",
         upstream["workflows"]["batch"]["seconds"], rust["workflows"]["batch"]["seconds"], "s", True)
    card(axs[1, 1], "48-document crawl", "Time to completion  /  lower is better",
         upstream["workflows"]["crawl"]["seconds"], rust["workflows"]["crawl"]["seconds"], "s", True)
    fig.text(0.05, 0.061, "4 vCPU  ·  Same fixtures  ·  Both stacks passed 144/144 checks in the 48-client burst",
             color=SUBTLE, fontsize=10)
    ASSET.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(ASSET, dpi=150, facecolor=GROUND)
    plt.close(fig)


if __name__ == "__main__":
    main()
