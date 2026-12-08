"""Graphs the CSV the read/write test writes (results_seed<N>_<sizes>.csv).

Usage:
    python3 plot_results.py results_seed42_zipf.csv [more.csv ...]

For each CSV, saves three PNGs next to it:
    <name>_time_vs_size.png  time of each call against its size (log-log), reads and writes apart
    <name>_time_cdf.png      share of calls finished within a given time
    <name>_sizes.png         how often each size came up, to check the size distribution

Failed calls (ok=false) are left out of the graphs, as in the client's summary, and counted in the titles.
Needs matplotlib: pip install matplotlib
"""

import csv
import sys
from pathlib import Path

import matplotlib

matplotlib.use("Agg")  # draw to files only; no window needed
import matplotlib.pyplot as plt

COLORS = {"read": "tab:blue", "write": "tab:orange"}


def load(path):
    """Returns ({"read": [(size, us), ...], "write": [...]}, failed count) from one CSV."""
    calls = {"read": [], "write": []}
    failed = 0
    with open(path, newline="") as f:
        for row in csv.DictReader(f):
            if row["ok"] != "true":
                failed += 1
                continue
            calls[row["op"]].append((int(row["size"]), float(row["us"])))
    return calls, failed


def time_vs_size(calls, title, out):
    fig, ax = plt.subplots(figsize=(8, 5))
    for op, points in calls.items():
        if points:
            sizes, times = zip(*points)
            ax.scatter(sizes, times, s=8, alpha=0.5, color=COLORS[op], label=f"{op} ({len(points)})")
    ax.set_xscale("log")
    ax.set_yscale("log")
    ax.set_xlabel("size (bytes)")
    ax.set_ylabel("time (µs)")
    ax.set_title(title)
    ax.grid(True, which="major", alpha=0.3)
    ax.legend()
    fig.tight_layout()
    fig.savefig(out, dpi=150)
    plt.close(fig)


def time_cdf(calls, title, out):
    fig, ax = plt.subplots(figsize=(8, 5))
    for op, points in calls.items():
        if points:
            times = sorted(us for _, us in points)
            shares = [(i + 1) / len(times) for i in range(len(times))]
            ax.step(times, shares, where="post", color=COLORS[op], label=op)
    ax.set_xscale("log")
    ax.set_xlabel("time (µs)")
    ax.set_ylabel("share of calls done within this time")
    ax.set_ylim(0, 1)
    ax.set_title(title)
    ax.grid(True, which="major", alpha=0.3)
    ax.legend()
    fig.tight_layout()
    fig.savefig(out, dpi=150)
    plt.close(fig)


def sizes(calls, title, out):
    fig, ax = plt.subplots(figsize=(8, 5))
    # One bin per power of two: [1, 2), [2, 4), [4, 8), ... up past the largest size seen.
    largest = max((size for points in calls.values() for size, _ in points), default=1)
    edges = [2**i for i in range(largest.bit_length() + 1)]
    for op, points in calls.items():
        if points:
            ax.hist([size for size, _ in points], bins=edges, alpha=0.5, color=COLORS[op], label=op)
    ax.set_xscale("log")
    ax.set_xlabel("size (bytes)")
    ax.set_ylabel("calls")
    ax.set_title(title)
    ax.legend()
    fig.tight_layout()
    fig.savefig(out, dpi=150)
    plt.close(fig)


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(1)
    for name in sys.argv[1:]:
        path = Path(name)
        calls, failed = load(path)
        stem = path.with_suffix("")  # results_seed42.csv -> results_seed42
        note = f"{path.name}, {failed} failed calls left out"
        time_vs_size(calls, f"Time vs size ({note})", f"{stem}_time_vs_size.png")
        time_cdf(calls, f"Time per call ({note})", f"{stem}_time_cdf.png")
        sizes(calls, f"Sizes ({note})", f"{stem}_sizes.png")
        print(f"wrote {stem}_time_vs_size.png, {stem}_time_cdf.png, {stem}_sizes.png")


if __name__ == "__main__":
    main()
