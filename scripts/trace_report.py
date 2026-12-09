#!/usr/bin/env python3
"""Request timeline report from the server and bridge trace files (see testing.md).

usage:
  python3 scripts/trace_report.py PATH [PATH ...] [--out DIR] [--csv]
  python3 scripts/trace_report.py --dump FILE.bin        print one trace file as CSV

PATH can be trace files (.bin, server or bridge: told apart by their header), fio per-I/O
latency logs (*_lat.N.log), or folders, which are searched for both. For example:
  python3 scripts/trace_report.py traces/<time>/ fio_results/<run>/

Prints metrics 1-5 per operation, a clock check, and (with fio logs) the side metric.
Saves trace_stacked.png (needs matplotlib): the mean of each metric, stacked, with reads and
writes in separate panels, each on its own scale. With --csv it also saves the joined table, into --out (default: the first folder given, or the current folder).

Clock bounds: chrony_tracking.txt (and chrony_sourcestats.txt) next to a trace file, as saved by
collect_traces.sh, give that VM's clock error bound. A bridge's bound plus the server's bound is
how far off metrics 1 and 4 can be; the report prints it and the plot's legend notes it.

Metrics, in ns from the trace (printed in microseconds):
  1 request  S2 - B1   request_id started -> server has the whole call, just before the handler
  2 handler  S3 - S2
  3 idle     S4 - S3   result ready -> the heartbeat that collects it has arrived
  4 return   B4 - S4   -> the bridge has read the whole response
  5 ack      B5 - B4
Metrics 1 and 4 use both VMs' clocks; the rest use one clock each.
Side metric: fio latency - (B5 - B1) summed over the bridge requests that made up the fio I/O.
"""
import argparse
import csv
import re
import struct
import sys
from pathlib import Path

try:
    import numpy as np
except ImportError:
    sys.exit("trace_report.py needs numpy (pip install numpy)")

MAGIC = b"RCPTRACE"
SERVER_KIND, BRIDGE_KIND = 1, 2
SERVER_DTYPE = np.dtype([("req_id", "<i4"), ("kind", "u1"), ("pad", "V3"), ("t", "<u8")])
BRIDGE_DTYPE = np.dtype([
    ("cookie", "<u8"), ("offset", "<u8"), ("b", "<u8", (7,)), ("req_id", "<i4"),
    ("length", "<u4"), ("heartbeats", "<u2"), ("error", "<u2"), ("op", "u1"), ("pad", "V3"),
])
DTYPES = {SERVER_KIND: SERVER_DTYPE, BRIDGE_KIND: BRIDGE_DTYPE}

# Server event kinds (src/trace.rs).
S1, S2, S3, S4, S5, ACK = 1, 2, 3, 4, 5, 6
OPS = {0: "read", 1: "write", 3: "flush"}
METRICS = ["1 request", "2 handler", "3 idle", "4 return", "5 ack"]


def read_trace(path):
    """Returns (kind, records, dropped) for one trace file."""
    data = Path(path).read_bytes()
    if len(data) < 16 or data[:8] != MAGIC:
        raise ValueError(f"{path}: not a trace file")
    version, kind, _, size = struct.unpack_from("<HBBH", data, 8)
    dtype = DTYPES.get(kind)
    if version != 1 or dtype is None or size != dtype.itemsize:
        raise ValueError(f"{path}: unsupported trace (version {version}, kind {kind}, record size {size})")
    pos, parts, dropped = 16, [], 0
    while pos + 8 <= len(data):
        count, block_dropped = struct.unpack_from("<II", data, pos)
        pos += 8
        dropped += block_dropped
        available = min(count, (len(data) - pos) // size)  # a file copied mid-write may end early
        parts.append(np.frombuffer(data, dtype, available, pos))
        pos += count * size
    records = np.concatenate(parts) if parts else np.empty(0, dtype)
    return kind, records, dropped


def read_fio_log(path):
    """fio per-I/O log: completion time (Unix ms), latency (ns), direction, size, offset."""
    rows = []
    with open(path) as f:
        for line in f:
            fields = [x.strip() for x in line.split(",")]
            if len(fields) >= 5:
                rows.append([int(x) for x in fields[:5]])
    return np.array(rows, dtype=np.int64).reshape(-1, 5)


def parse_duration(text):
    """'13ns', '-1.2us', '+3ms', '0.5s' -> ns."""
    m = re.fullmatch(r"([-+]?[\d.]+)(ns|us|ms|s)", text.strip())
    if not m:
        raise ValueError(text)
    return float(m.group(1)) * {"ns": 1, "us": 1e3, "ms": 1e6, "s": 1e9}[m.group(2)]


def read_chrony(folder):
    """Clock error from the chronyc snapshots in folder, in ns, or None if there are none:
    bound  = |System time| + Root dispersion + Root delay / 2   (chrony's worst case)
    sigma3 = 3 x the reference source's Std Dev in sourcestats  (typical spread; None if missing)"""
    tracking = Path(folder) / "chrony_tracking.txt"
    if not tracking.is_file():
        return None
    fields = {}
    for line in tracking.read_text().splitlines():
        if ":" in line:
            key, value = line.split(":", 1)
            fields[key.strip()] = value.strip()
    try:
        seconds = {k: float(fields[k].split()[0]) for k in ("System time", "Root delay", "Root dispersion")}
    except (KeyError, ValueError, IndexError):
        print(f"{tracking}: not chronyc tracking output, ignored")
        return None
    bound = (abs(seconds["System time"]) + seconds["Root dispersion"] + seconds["Root delay"] / 2) * 1e9

    sigma3 = None
    stats = Path(folder) / "chrony_sourcestats.txt"
    ref = re.search(r"\((.*)\)", fields.get("Reference ID", ""))  # e.g. "50484330 (PHC0)"
    if stats.is_file() and ref:
        for line in stats.read_text().splitlines():
            cols = line.split()
            if cols and cols[0] == ref.group(1) and len(cols) >= 8:
                try:
                    sigma3 = 3 * parse_duration(cols[-1])
                except ValueError:
                    pass
    return {"bound": bound, "sigma3": sigma3}


def fmt_us(ns):
    return "-" if ns is None else f"{ns / 1000:.2f} us"


def collect(paths):
    bins, logs = [], []
    for p in map(Path, paths):
        if p.is_dir():
            bins += sorted(p.rglob("*.bin"))
            logs += sorted(p.rglob("*_lat.*.log"))
        elif p.suffix == ".bin":
            bins.append(p)
        else:
            logs.append(p)
    return bins, logs


def pct(values, q):
    return float(np.percentile(values, q)) if len(values) else float("nan")


def stats_line(name, values_ns):
    us = values_ns / 1000.0
    if len(us) == 0:
        return f"  {name:<12}{'-':>10}"
    return (f"  {name:<12}{us.mean():>10.1f}{pct(us, 50):>10.1f}{pct(us, 99):>10.1f}"
            f"{pct(us, 99.9):>10.1f}{us.min():>10.1f}{us.max():>10.1f}")


def join(bridge, client, server):
    """One row per traced bridge request that has all of S1..S5. Returns a dict of int64 arrays.
    client[i] numbers the bridge trace file (so the client VM) that bridge[i] came from."""
    times = {}
    for kind in (S1, S2, S3, S4, S5, ACK):
        events = server[server["kind"] == kind]
        times[kind] = dict(zip(events["req_id"].tolist(), events["t"].tolist()))

    keep, s = [], {k: [] for k in (S1, S2, S3, S4, S5)}
    for i, row in enumerate(bridge):
        rid = int(row["req_id"])
        if row["op"] not in OPS or rid < 0 or row["b"][5] == 0:
            continue
        if all(rid in times[k] for k in s):
            keep.append(i)
            for k in s:
                s[k].append(times[k][rid])
    rows = bridge[keep]
    b = rows["b"].astype(np.int64)
    t = {f"B{i}": b[:, i] for i in range(7)}
    t.update({f"S{k}": np.array(v, dtype=np.int64) for k, v in s.items()})
    t["op"] = rows["op"].astype(np.int64)
    t["offset"] = rows["offset"].astype(np.int64)
    t["length"] = rows["length"].astype(np.int64)
    t["req_id"] = rows["req_id"].astype(np.int64)
    t["client"] = client[keep].astype(np.int64)
    t["heartbeats"] = rows["heartbeats"].astype(np.int64)
    t["error"] = rows["error"].astype(np.int64)
    t["1 request"] = t["S2"] - t["B1"]
    t["2 handler"] = t["S3"] - t["S2"]
    t["3 idle"] = t["S4"] - t["S3"]
    t["4 return"] = t["B4"] - t["S4"]
    t["5 ack"] = t["B5"] - t["B4"]
    t["total"] = t["B5"] - t["B1"]
    return t


def side_metric(bridge, fio):
    """For each fio I/O, its latency minus the bridge time (B5 - B1) of the NBD requests it became.
    The kernel may split one fio I/O into several NBD requests, so pieces are followed by offset."""
    index = {}
    for i, row in enumerate(bridge):
        if row["op"] in (0, 1) and row["b"][5]:
            index.setdefault((int(row["op"]), int(row["offset"])), []).append(i)
    b0 = bridge["b"][:, 0].astype(np.int64)
    span = bridge["b"][:, 5].astype(np.int64) - bridge["b"][:, 1].astype(np.int64)
    slack = 2_000_000  # fio's completion times are whole milliseconds

    out, unmatched = [], 0
    for end_ms, lat, ddir, size, offset in fio:
        end = end_ms * 1_000_000
        start = end - lat
        pos, total, ok = offset, 0, True
        while pos < offset + size:
            found = None
            for i in index.get((int(ddir), int(pos)), ()):
                if start - slack <= b0[i] <= end + slack:
                    found = i
                    break
            if found is None:
                ok = False
                break
            total += span[found]
            pos += int(bridge["length"][found])
        if ok:
            out.append((ddir, lat, lat - total))
        else:
            unmatched += 1
    return np.array(out, dtype=np.int64).reshape(-1, 3), unmatched


COLORS = ["#534AB7", "#1D9E75", "#BA7517", "#D85A30", "#D4537E"]


def pyplot():
    try:
        import matplotlib
        matplotlib.use("Agg")
        import matplotlib.pyplot as plt
        return plt
    except ImportError:
        print("\n(matplotlib not installed: no plots)")
        return None


def plot_stacked(plt, t, out_dir, clients, bounds, sigmas):
    """Mean time in each of metrics 1-5, stacked: reads and writes side by side, each on its own
    scale, since their totals can differ a lot. The legend notes each client's clock bound
    (bounds/sigmas in ns, None when unknown), which applies to metrics 1 and 4, the two that use
    both VMs' clocks."""
    ops = [op for op in (0, 1) if (t["op"] == op).any()]  # read, write
    if not ops:
        return None
    fig, axes = plt.subplots(1, len(ops), figsize=(3 + 2.6 * len(ops), 5), squeeze=False)
    bars = []
    for ax, op in zip(axes[0], ops):
        mask = t["op"] == op
        means = [t[m][mask].mean() for m in METRICS]
        unit, scale = ("ms", 1e6) if sum(means) >= 1e6 else ("us", 1e3)
        bottom = 0.0
        for v, c in zip(means, COLORS):
            bar = ax.bar(0, v / scale, bottom=bottom, color=c, width=0.55)
            if len(bars) < len(METRICS):  # one handle per stage for the legend
                bars.append(bar)
            bottom += v / scale
        ax.text(0, bottom, f"{bottom:.2f} {unit}", ha="center", va="bottom", fontsize=9)
        ax.set_xticks([0], [f"{OPS[op]}\n(n={int(mask.sum())})"])
        ax.set_xlim(-0.6, 0.6)
        ax.set_ylim(0, bottom * 1.08)
        ax.set_ylabel(f"mean time ({unit})")
    fig.suptitle("Where a request's time goes (mean of each stage)")

    # Legend: the stages top to bottom, as stacked, then the clock bounds.
    handles = bars[::-1]
    names = METRICS[::-1]
    blank = plt.Rectangle((0, 0), 0, 0, alpha=0)
    handles.append(blank)
    names.append("clock bound, metrics 1 and 4:")
    for n, name in enumerate(clients):
        if bounds[n] is None:
            text = f"{name}: no chrony snapshot"
        else:
            text = f"{name}: ±{bounds[n] / 1000:.1f} us"
            if sigmas[n] is not None:
                text += f" (3σ ±{sigmas[n] / 1000:.2f} us)"
        handles.append(blank)
        names.append(text)
    axes[0][-1].legend(handles, names, loc="upper left", bbox_to_anchor=(1.05, 1), fontsize=8)
    fig.tight_layout()
    path = out_dir / "trace_stacked.png"
    fig.savefig(path, dpi=150)
    plt.close(fig)
    return path


def dump(path):
    kind, records, dropped = read_trace(path)
    w = csv.writer(sys.stdout)
    if kind == SERVER_KIND:
        w.writerow(["req_id", "kind", "t_ns"])
        for r in records:
            w.writerow([r["req_id"], r["kind"], r["t"]])
    else:
        w.writerow(["cookie", "op", "offset", "length", "req_id", "heartbeats", "error"]
                   + [f"B{i}" for i in range(7)])
        for r in records:
            w.writerow([r["cookie"], r["op"], r["offset"], r["length"], r["req_id"], r["heartbeats"],
                        r["error"]] + list(r["b"]))
    print(f"# {len(records)} records, {dropped} dropped", file=sys.stderr)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("paths", nargs="*")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--csv", action="store_true", help="also save the joined table as trace_joined.csv")
    ap.add_argument("--dump", metavar="FILE", help="print one trace file as CSV and exit")
    args = ap.parse_args()
    if args.dump:
        try:
            return dump(args.dump)
        except BrokenPipeError:  # e.g. piped into head
            sys.stderr.close()
            return None
    if not args.paths:
        ap.error("give trace files, fio logs, or folders")

    bins, logs = collect(args.paths)
    bridges, servers, bridge_dirs, server_dirs = [], [], [], []
    for p in bins:
        kind, records, dropped = read_trace(p)
        if kind == SERVER_KIND:
            servers.append(records)
            server_dirs.append(p.parent)
        else:
            bridges.append(records)
            bridge_dirs.append(p.parent)
        name = "server" if kind == SERVER_KIND else "bridge"
        note = f", {dropped} DROPPED" if dropped else ""
        print(f"{p}: {name}, {len(records)} records{note}")
    if not bridges or not servers:
        sys.exit("need at least one bridge trace and one server trace")
    # One client per folder (collect_traces.sh makes one per VM, named by its IP).
    client_dirs = list(dict.fromkeys(bridge_dirs))
    clients = [d.name for d in client_dirs]
    bridge = np.concatenate(bridges)
    client = np.concatenate([np.full(len(r), client_dirs.index(d)) for r, d in zip(bridges, bridge_dirs)])
    server = np.concatenate(servers)
    fio = np.concatenate([read_fio_log(p) for p in logs]) if logs else np.empty((0, 5), np.int64)
    for p in logs:
        print(f"{p}: fio log")

    # With fio logs, only bridge requests made during the fio jobs count.
    if len(fio):
        first = (fio[:, 0] * 1_000_000 - fio[:, 1]).min() - 2_000_000
        last = fio[:, 0].max() * 1_000_000 + 2_000_000
        b0 = bridge["b"][:, 0].astype(np.int64)
        during = (b0 >= first) & (b0 <= last)
        bridge, client = bridge[during], client[during]

    t = join(bridge, client, server)
    print(f"\n{len(t['op'])} requests joined (of {len(bridge)} bridge records)")
    if len(t["op"]) == 0:
        sys.exit("no bridge request matched a server request: are these traces from the same run?")

    header = f"  {'metric':<12}{'mean':>10}{'p50':>10}{'p99':>10}{'p99.9':>10}{'min':>10}{'max':>10}"
    for op, name in OPS.items():
        mask = t["op"] == op
        if not mask.any():
            continue
        hb = t["heartbeats"][mask]
        print(f"\n{name}: {int(mask.sum())} requests, heartbeats per request mean {hb.mean():.2f}, max {hb.max()}"
              f"  (times in us)")
        print(header)
        for m in METRICS + ["total"]:
            print(stats_line(m, t[m][mask]))
        print(stats_line("before B1", (t["B1"] - t["B0"])[mask]))
        print(stats_line("after B5", (t["B6"] - t["B5"])[mask]))

    # Clock bounds from chrony. A bridge's error and the server's add up in metrics 1 and 4.
    server_clock = [c for c in map(read_chrony, dict.fromkeys(server_dirs)) if c]
    server_clock = max(server_clock, key=lambda c: c["bound"]) if server_clock else None
    client_clock = [read_chrony(d) for d in client_dirs]
    bounds, sigmas = [], []
    for c in client_clock:
        if c and server_clock:
            bounds.append(c["bound"] + server_clock["bound"])
            both = c["sigma3"] is not None and server_clock["sigma3"] is not None
            sigmas.append((c["sigma3"] ** 2 + server_clock["sigma3"] ** 2) ** 0.5 if both else None)
        else:
            bounds.append(None)
            sigmas.append(None)

    print("\nclock bounds (chrony snapshot from collect_traces.sh)")
    if server_clock:
        print(f"  server: bound {fmt_us(server_clock['bound'])}, 3 sigma {fmt_us(server_clock['sigma3'])}")
    else:
        print("  server: no chrony_tracking.txt next to its trace")
    for n, c in enumerate(client_clock):
        if c:
            print(f"  bridge {clients[n]}: bound {fmt_us(c['bound'])}, 3 sigma {fmt_us(c['sigma3'])}")
        else:
            print(f"  bridge {clients[n]}: no chrony_tracking.txt next to its trace")
    for n, b in enumerate(bounds):
        if b is not None:
            typical = f", 3 sigma +-{fmt_us(sigmas[n])}" if sigmas[n] is not None else ""
            print(f"  metrics 1 and 4 for {clients[n]}: off by at most +-{fmt_us(b)}{typical}")

    # Clock check, per client. For writes and flushes the final heartbeat and its reply are both
    # small, so the two directions should take about as long: (out - back) / 2 estimates server
    # clock - bridge clock. It also includes any real difference between the directions.
    print("\nclock check")
    for n in range(len(clients)):
        small = (t["op"] != 0) & (t["client"] == n)
        if not small.any():
            continue
        out = (t["S4"] - t["B3"])[small]
        back = (t["B4"] - t["S5"])[small]
        offset = (out - back) / 2 / 1000
        line = (f"  {clients[n]}: estimated server - bridge clock offset: median {np.median(offset):.1f} us, "
                f"middle 90% {pct(offset, 5):.1f} to {pct(offset, 95):.1f} us")
        if bounds[n] is not None:
            line += f" (chrony bound +-{bounds[n] / 1000:.1f} us)"
        print(line)
    impossible = int(((t["1 request"] < 0) | (t["4 return"] < 0)).sum())
    print(f"  requests with a negative cross-VM metric: {impossible} (should be 0)")

    if len(fio):
        side, unmatched = side_metric(bridge, fio)
        print(f"\nside metric: fio latency - bridge RPC time (B5 - B1); {len(side)} fio I/Os matched, "
              f"{unmatched} not matched  (times in us)")
        print(header)
        for ddir, name in ((0, "read"), (1, "write")):
            rows = side[side[:, 0] == ddir]
            if len(rows):
                print(stats_line(f"{name} fio", rows[:, 1].astype(float)))
                print(stats_line(f"{name} side", rows[:, 2].astype(float)))

    out_dir = args.out or next((Path(p) for p in args.paths if Path(p).is_dir()), Path("."))
    out_dir.mkdir(parents=True, exist_ok=True)
    saved = []
    plt = pyplot()
    if plt:
        path = plot_stacked(plt, t, out_dir, clients, bounds, sigmas)
        if path:
            saved.append(path)
    if args.csv:
        path = out_dir / "trace_joined.csv"
        cols = ["req_id", "client", "op", "offset", "length", "heartbeats", "error"] + [f"B{i}" for i in range(7)] \
            + [f"S{k}" for k in (S1, S2, S3, S4, S5)] + METRICS + ["total"]
        with open(path, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(cols)
            for i in range(len(t["op"])):
                w.writerow([clients[t[c][i]] if c == "client" else int(t[c][i]) for c in cols])
        saved.append(path)
    for p in saved:
        print(f"saved {p}")


if __name__ == "__main__":
    main()
