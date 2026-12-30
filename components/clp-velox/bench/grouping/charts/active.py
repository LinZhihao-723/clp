"""Draws the 1,000 jobs with different numbers of active jobs. Usage: uv run --with matplotlib charts/active.py <results> <image>"""
import json
import sys
from pathlib import Path

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

SURFACE, INK, MUTED, GRID, BLUE = "#ffffff", "#191919", "#666666", "#e6e6e6", "#257de0"
RUNS = {n: "load/map-v2-{}-active-" + str(n) + ".jsonl" for n in (16, 128, 256, 512, 1024)}
LOADS = {"mixed": "Mix of Q1 to Q7", "q1": "Q1 only"}
plt.rcParams.update({"font.family": "DejaVu Sans", "font.size": 10, "text.color": INK, "axes.labelcolor": MUTED, "xtick.color": MUTED,
                     "ytick.color": MUTED, "axes.edgecolor": GRID, "axes.spines.top": False, "axes.spines.right": False,
                     "axes.spines.left": False, "axes.titlelocation": "left", "axes.titlesize": 11, "axes.titleweight": "bold",
                     "xtick.major.size": 0, "ytick.major.size": 0, "axes.axisbelow": True})
root = Path(sys.argv[1])
RUNS = {n: name for n, name in RUNS.items() if all((root / name.format(load)).exists() for load in LOADS)}
fig, axes = plt.subplots(2, len(RUNS), figsize=(3 * len(RUNS), 6.6), sharey=True, squeeze=False)
for row, (load, title) in zip(axes, LOADS.items()):
    limit = 0
    for ax, (active, name) in zip(row, RUNS.items()):
        queries, memory = [], 0
        for d in map(json.loads, (root / name.format(load)).open()):
            if d["kind"] == "query":
                queries.append(d)
            elif d["kind"] == "sample":
                memory = max(memory, d["containers"].get("spider-storage", [0])[0])
        zero = min(q["handed_over"] for q in queries)
        ends = sorted(q["finished"] - zero for q in queries if q["verdict"] == "right")
        print(load, active, "right", len(ends), "first", round(ends[0], 1), "median", round(ends[499], 1), "last", round(ends[-1], 1),
              "storage MiB", round(memory / 2**20))
        limit = max(limit, ends[-1])
        ax.step([0, *ends], range(len(ends) + 1), where="post", color=BLUE, linewidth=2)
        ax.plot(ends[-1], len(ends), "o", markersize=8, color=BLUE, markeredgecolor=SURFACE, markeredgewidth=2, zorder=5)
        ax.annotate(f"{ends[-1]:.0f} s", (ends[-1], len(ends)), xytext=(-9, 4), textcoords="offset points", ha="right", fontweight="bold")
        ax.set_title(f"{active:,} active" + (" (default)" if active == 16 else ""))
        ax.grid(True, color=GRID, linewidth=1)
        ax.set_ylim(0, 1120)
        ax.yaxis.set_major_formatter(lambda v, _: f"{v:,.0f}")
    for ax in row:
        ax.set_xlim(0, limit * 1.05)
        ax.set_xlabel("Seconds")
    row[0].set_ylabel(f"{title}\nJobs answered")
fig.suptitle("1,000 jobs at once: more active jobs hardly delay the last answer, but most answers come much later", x=0.01, ha="left", fontsize=14, fontweight="bold")
fig.text(0.01, 0.01, "Ours with the map aggregator, V2 archives, 16 workers with one CPU thread each. One run each.", color=MUTED, fontsize=9)
fig.tight_layout(rect=(0, 0.03, 1, 0.95), h_pad=1.8)
fig.savefig(sys.argv[2], dpi=140)
