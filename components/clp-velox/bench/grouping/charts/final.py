"""Draws the final measurements. Usage: uv run --with matplotlib charts/final.py <results> <directory for the images>"""
import json
import sys
from collections import defaultdict
from pathlib import Path

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

SURFACE, INK, MUTED, GRID = "#ffffff", "#191919", "#666666", "#e6e6e6"
OURS, PRESTO, DIRECT = "#257de0", "#f47230", "#00b894"
DEFAULT = "#84b9f3"
RUNS = [("Ours, map aggregator, 1,024 active jobs", OURS, "load/map-v2-{}-active-1024.jsonl"),
        ("Ours, default of 16 active jobs", DEFAULT, "load/map-v2-{}-active-16.jsonl"), ("Presto", PRESTO, "load/presto-v1-{}-1.jsonl"),
        ("Baseline: direct writing", DIRECT, "load/direct-v2-{}-active-1024.jsonl")]
LOADS = {"mixed": "Mix of Q1 to Q7", "q1": "Q1 only"}
QUERIES = {"Q1": "top 10 msg, slow ones", "Q2": "distinct msg", "Q3": "sum per ctx", "Q4": "count per ctx, msg", "Q5": "top 10 msg",
           "Q6": "distinct ctx per msg", "Q7": "count, 2 sums per ns", "Q8": "top 10 of 1.6M keys", "Q9": "distinct, 1.6M keys"}
plt.rcParams.update({"font.family": "DejaVu Sans", "font.size": 10, "text.color": INK, "axes.labelcolor": MUTED, "xtick.color": MUTED,
                     "ytick.color": MUTED, "axes.edgecolor": GRID, "axes.spines.top": False, "axes.spines.right": False,
                     "axes.spines.left": False, "axes.titlelocation": "left", "axes.titlesize": 11, "axes.titleweight": "bold",
                     "xtick.major.size": 0, "ytick.major.size": 0, "axes.axisbelow": True})
root, target = Path(sys.argv[1]), Path(sys.argv[2])
target.mkdir(parents=True, exist_ok=True)


def ends_of(path: Path) -> list[float]:
    queries = [d for d in map(json.loads, path.open()) if d["kind"] == "query"]
    zero = min(q["handed_over"] for q in queries)
    return sorted(q["finished"] - zero for q in queries if q["verdict"] == "right")


def many_jobs() -> None:
    fig, axes = plt.subplots(1, 2, figsize=(12.6, 5.4))
    for ax, (load, title) in zip(axes, LOADS.items()):
        for label, color, name in RUNS:
            if not (path := root / name.format(load)).exists():
                continue
            ends = ends_of(path)
            print(load, label, len(ends), round(ends[499], 1), round(ends[-1], 1))
            ax.step([0, *ends], range(len(ends) + 1), where="post", color=color, linewidth=2, label=label)
            ax.plot(ends[-1], len(ends), "o", markersize=8, color=color, markeredgecolor=SURFACE, markeredgewidth=2, zorder=5)
            if color in (OURS, PRESTO):
                ax.annotate(f"{ends[-1]:,.0f} s", (ends[-1], len(ends)), xytext=(0, 9), textcoords="offset points",
                            ha="right" if color == PRESTO else "center", va="bottom", fontweight="bold")
        ax.set_title(title)
        ax.grid(True, color=GRID, linewidth=1)
        ax.set_xlim(0, ax.get_xlim()[1])
        ax.set_ylim(0, 1100)
        ax.set_xlabel("Seconds since all 1,000 were handed over")
        ax.set_ylabel("Queries answered")
        for axis in (ax.xaxis, ax.yaxis):
            axis.set_major_formatter(lambda v, _: f"{v:,.0f}")
    fig.suptitle("1,000 queries at once: how many are answered, and when", x=0.012, ha="left", fontsize=14, fontweight="bold")
    fig.legend(*axes[0].get_legend_handles_labels(), loc="upper left", bbox_to_anchor=(0.005, 0.93), ncols=4, frameon=False)
    fig.text(0.012, 0.012, "16 workers with one CPU thread each, all answers right, one run each. Ours reads V2 archives. "
             "Presto: V1 archives, its fastest number of queries at once (4 and 8).", color=MUTED, fontsize=8.5)
    fig.tight_layout(rect=(0, 0.035, 1, 0.88), w_pad=2.5)
    fig.savefig(target / "1000-queries.png", dpi=150)


def one_query() -> None:
    times = defaultdict(list)
    for path in (root / "final").glob("*.jsonl"):
        for d in map(json.loads, path.open()):
            if d["scenario"] == "hot" and d["phase"] == "measured":
                times[d["session"].rsplit("-", 1)[0], d["query"]].append(d["seconds"])
    fig, ax = plt.subplots(figsize=(10.5, 6.6))
    for side, (label, color, version) in enumerate((("Ours, map aggregator", OURS, "map-v2"), ("Presto", PRESTO, "presto-v1"))):
        for place, query in enumerate(QUERIES):
            runs = times[version, query]
            mean, y = sum(runs) / len(runs), place + (side - 0.5) * 0.36
            ax.barh(y, mean, height=0.32, color=color, label=label if not place else None)
            ax.annotate(f"{mean:.2f}", (mean, y), xytext=(5, 0), textcoords="offset points", va="center", fontsize=9)
    ax.set_yticks(range(len(QUERIES)), [f"{q}: {text}" for q, text in QUERIES.items()], color=INK)
    ax.invert_yaxis()
    ax.grid(True, axis="x", color=GRID, linewidth=1)
    ax.set_xlabel("Seconds, average of 10 runs")
    fig.suptitle("One query at a time: faster with few groups, close behind with 1.6 million", x=0.012, ha="left", fontsize=14, fontweight="bold")
    fig.legend(*ax.get_legend_handles_labels(), loc="upper left", bbox_to_anchor=(0.005, 0.945), ncols=2, frameon=False)
    fig.text(0.012, 0.012, "8 workers with one CPU each, files cached, all answers right. Ours reads V2 archives, Presto V1.", color=MUTED, fontsize=8.5)
    fig.tight_layout(rect=(0, 0.03, 1, 0.91))
    fig.savefig(target / "one-query.png", dpi=150)


many_jobs()
one_query()
