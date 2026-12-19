#!/usr/bin/env python3
"""Part 3's sweep report, from the fio JSON that scripts/run_sweep.sh copies to sweeps/TAG/.

usage:
  python3 scripts/sweep_report.py sweeps/TAG

Reads sweeps/TAG/raw/*.json and sweeps/TAG/fs/*.json (either may be missing), and writes to
sweeps/TAG/report/:
  sweep_bs.png, sweep_qd.png, sweep_mix.png, sweep_flush.png
      one figure per sweep: throughput, then read and write completion latency (p50, p99, p99.9;
      log scale), raw device and filesystem on the same axes, so the gap between them shows.
      The flush figure also has the latency of the fdatasync calls themselves.
  points.md
      every point: throughput (MiB/s, IOPS) and latency percentiles per direction, and the
      fdatasync latency for the flush points; then the filesystem check (fs_check.txt).
The same table is printed. Throughput is fio's bytes per second over the run (after its warm-up);
latency is fio's completion latency (clat): from submitting an I/O to its completion.
"""
import json
import sys
from pathlib import Path

# The sweeps, in order: (name, title, x label, [(point name, x tick label)]).
SWEEPS = [
    ("bs", "Block size (random 50/50, queue depth 16)", "block size",
     [(f"bs_{v}", v) for v in ("4k", "16k", "64k", "256k", "1m")]),
    ("qd", "Queue depth (random 50/50, 64 KiB)", "queue depth (I/Os in flight)",
     [(f"qd_{v}", str(v)) for v in (1, 2, 4, 8, 16, 32)]),
    ("mix", "Read/write mix (random, 64 KiB, queue depth 16)", "reads (%)",
     [(f"mix_{v}", str(v)) for v in (0, 25, 50, 75, 100)]),
    ("flush", "Flush-heavy writes (random writes, 64 KiB, queue depth 16)", "fdatasync after every N writes",
     [("flush_none", "never"), ("flush_64", "64"), ("flush_16", "16"), ("flush_4", "4"), ("flush_1", "1")]),
]
MODES = [("raw", "raw device", "#534AB7"), ("fs", "ext4 file", "#D85A30")]
PERCENTILES = [("50.000000", "p50", "-"), ("99.000000", "p99", "--"), ("99.900000", "p99.9", ":")]


def load(folder):
    """{point name: fio's job dict} for one mode's folder."""
    points = {}
    for p in sorted(folder.glob("*.json")):
        try:
            job = json.loads(p.read_text())["jobs"][0]
        except (ValueError, KeyError, IndexError) as e:
            print(f"!! {p}: not a fio JSON result ({e})", file=sys.stderr)
            continue
        points[p.stem] = job
    return points


def direction(job, d):
    """(MiB/s, IOPS, {percentile key: us}, mean us) for 'read' or 'write', or None if it made none."""
    x = job.get(d, {})
    if not x.get("total_ios"):
        return None
    clat = x.get("clat_ns", {})
    pcts = {k: v / 1e3 for k, v in clat.get("percentile", {}).items()}
    return x["bw_bytes"] / 2**20, x["iops"], pcts, clat.get("mean", 0) / 1e3


def sync(job):
    """(number of fdatasync calls, mean us, {percentile key: us}) or None."""
    x = job.get("sync", {})
    if not x.get("total_ios"):
        return None
    lat = x.get("lat_ns", {})
    return x["total_ios"], lat.get("mean", 0) / 1e3, {k: v / 1e3 for k, v in lat.get("percentile", {}).items()}


def fmt_us(us):
    return "-" if us is None else (f"{us:.0f}" if us < 10_000 else f"{us / 1e3:.1f} ms")


def table(data):
    """Markdown table of every point, in sweep order."""
    head = ("| mode | point | read MiB/s | write MiB/s | read IOPS | write IOPS | read p50 | read p99 | read p99.9 "
            "| write p50 | write p99 | write p99.9 | fdatasync calls | fdatasync mean | fdatasync p99 |")
    lines = [head, "|" + "---|" * (head.count("|") - 1)]
    for name, _, _, points in SWEEPS:
        for point, _ in points:
            for mode, label, _ in MODES:
                job = data.get(mode, {}).get(point)
                if job is None:
                    continue
                r, w, s = direction(job, "read"), direction(job, "write"), sync(job)
                cells = [label, point + (" (fio error)" if job.get("error") else "")]
                cells += [f"{r[0]:.1f}" if r else "-", f"{w[0]:.1f}" if w else "-",
                          f"{r[1]:.0f}" if r else "-", f"{w[1]:.0f}" if w else "-"]
                for d in (r, w):
                    cells += [fmt_us(d[2].get(k)) if d else "-" for k, _, _ in PERCENTILES]
                cells += [str(s[0]), fmt_us(s[1]), fmt_us(s[2].get("99.000000"))] if s else ["-", "-", "-"]
                lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines)


def plot(plt, data, sweep, out):
    name, title, xlabel, points = sweep
    have = {m: [p for p, _ in points if p in data.get(m, {})] for m, _, _ in MODES}
    if not any(have.values()):
        return None
    jobs = {m: data.get(m, {}) for m, _, _ in MODES}
    any_dir = {d: any(direction(j[p], d) for m in jobs for p, _ in points if (j := jobs[m]).get(p)) for d in ("read", "write")}
    any_sync = any(sync(jobs[m][p]) for m in jobs for p, _ in points if p in jobs[m])
    panels = ["throughput"] + [d for d in ("read", "write") if any_dir[d]] + (["sync"] if any_sync else [])
    fig, axes = plt.subplots(1, len(panels), figsize=(4.6 * len(panels), 5.4), squeeze=False)
    xs = list(range(len(points)))
    for ax, panel in zip(axes[0], panels):
        for mode, label, color in MODES:
            js = jobs[mode]
            if not have[mode]:  # no results for this mode: keep it out of the plot and legend
                continue
            if panel == "throughput":
                y = [sum(d[0] for d in (direction(js[p], "read"), direction(js[p], "write")) if d) if p in js else None
                     for p, _ in points]
                ax.plot(*_present(xs, y), "o-", color=color, linewidth=2, markersize=5, label=label)
                continue
            for key, plabel, style in PERCENTILES:
                y = []
                for p, _ in points:
                    if p not in js:
                        y.append(None)
                        continue
                    d = sync(js[p]) if panel == "sync" else direction(js[p], panel)
                    pcts = d[2] if d else {}
                    y.append(pcts.get(key) / 1e3 if key in pcts else None)  # ms
                ax.plot(*_present(xs, y), marker="o", linestyle=style, color=color, linewidth=1.6,
                        markersize=3.5, label=f"{label} {plabel}")
        ax.set_xticks(xs, [lbl for _, lbl in points])
        ax.set_xlabel(xlabel)
        ax.grid(True, color="#e5e5e5", linewidth=0.8)
        ax.set_axisbelow(True)
        if panel == "throughput":
            ax.set_ylim(bottom=0)
            ax.set_ylabel("MiB/s (reads + writes)")
            ax.set_title("throughput", fontsize=10)
        else:
            ax.set_yscale("log")
            # Plain numbers (0.5, 2, 20) instead of powers of ten.
            plain = plt.FuncFormatter(lambda v, _: f"{v:g}")
            ax.yaxis.set_major_formatter(plain)
            ax.yaxis.set_minor_formatter(plain)
            ax.tick_params(axis="y", which="minor", labelsize=7)
            ax.set_ylabel("latency (ms, log scale)")
            ax.set_title({"read": "read completion latency", "write": "write completion latency",
                          "sync": "fdatasync latency"}[panel], fontsize=10)
        # Below the panel, so it never covers the lines.
        ax.legend(fontsize=7.5, loc="upper center", bbox_to_anchor=(0.5, -0.17), ncol=2, frameon=False)
    fig.suptitle(title, fontsize=11)
    fig.tight_layout()
    path = out / f"sweep_{name}.png"
    fig.savefig(path, dpi=150)
    plt.close(fig)
    return path


def _present(xs, ys):
    """The (x, y) pairs where y exists, so a missing point leaves a gap in nothing but itself."""
    pairs = [(x, y) for x, y in zip(xs, ys) if y is not None]
    return [p[0] for p in pairs], [p[1] for p in pairs]


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    root = Path(sys.argv[1])
    data = {m: load(root / m) for m, _, _ in MODES if (root / m).is_dir()}
    if not any(data.values()):
        sys.exit(f"no fio results in {root}/raw or {root}/fs")
    out = root / "report"
    out.mkdir(exist_ok=True)
    settings = (root / "run.txt").read_text().strip() if (root / "run.txt").exists() else ""
    md = [f"# Sweep {root.name}", "", settings, ""]
    for m, label, _ in MODES:
        s = root / m / "settings.txt"
        if s.exists():
            md += [f"## {label} settings", "", "```", s.read_text().strip(), "```", ""]
    check = root / "fs" / "fs_check.txt"
    if check.exists():
        md += ["## Filesystem check", "", "```", check.read_text().strip(), "```", ""]
    md += ["## Every point", "", "Latency in microseconds unless marked ms; completion latency (clat).", "",
           table(data), ""]
    (out / "points.md").write_text("\n".join(md))
    print("\n".join(md))

    try:
        import matplotlib
        matplotlib.use("Agg")
        import matplotlib.pyplot as plt
    except ImportError:
        print("\n(matplotlib not installed: no plots)")
        return
    for sweep in SWEEPS:
        path = plot(plt, data, sweep, out)
        if path:
            print(f"saved {path}")
    print(f"saved {out / 'points.md'}")


if __name__ == "__main__":
    main()
