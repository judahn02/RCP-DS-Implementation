#!/usr/bin/env python3
"""Request timeline report from the server and bridge trace files (see testing.md).

usage:
  python3 scripts/trace_report.py PATH [PATH ...] [--out DIR] [--csv]
  python3 scripts/trace_report.py --dump FILE.bin        print one trace file as CSV

PATH can be trace files (.bin, server or bridge: told apart by their header), fio per-I/O
latency logs (*_lat.N.log), or folders, which are searched for both. For example:
  python3 scripts/trace_report.py traces/<time>/ fio_results/<run>/

Prints metrics 1-5 per operation, a clock check, and (with fio logs) the side metric.
Saves trace_stacked.png (needs matplotlib): the mean of each metric, stacked. With fio logs, one
panel per fio job (randread, randwrite, the randrw-50-50 mix with a read and a write column, and
randwrite-flush with a write and a flush column), all on one scale, 0-6 ms, so runs can be compared by eye
(a bar past 6 ms is cut off at the top, with its real height written on it); without them, one panel for reads and one for writes. With --csv it also saves the joined table, into --out (default: the first folder given, or the current folder).

Clock bounds: chrony_tracking.txt (and chrony_sourcestats.txt) next to a trace file, as saved by
collect_traces.sh, give that VM's clock error bound. A bridge's bound plus the server's bound is
how far off metrics 1 and 4 can be; the report prints it and the plot's legend notes it.

Metrics, in ns from the trace (printed in microseconds):
  1 request  S2 - B1   request_id started -> server has the whole call, just before the handler
  2 handler  S3 - S2
  3 idle     S4 - S3   TCP: result ready -> the heartbeat that collects it has arrived
                       UDP ("3 pack reply"): result ready -> its first piece goes out, which is
                       mostly packing the reply (under TCP that packing is part of metric 4)
  4 return   B4 - S4   -> the bridge has the whole response
  5 ack      B5 - B4
Metrics 1 and 4 use both VMs' clocks; the rest use one clock each.
Side metric: fio latency - (B5 - B1) summed over the bridge requests that made up the fio I/O.

The trace files record which transport the build used (TCP, UDP or TCP2) and its wire format
(escape or length; files from before the format was recorded are escape). The server's trace
also records its storage (memory or file, see src/shared_state.rs; files from before it was
recorded are memory, the only version then), which goes in the titles. Under UDP and TCP2 the
report also prints two parts of metric 1 per operation: queue wait (server clock: a request waiting
for a free worker) and send call (the call on its way to the server). Under UDP these are
QUEUED -> ASSIGNED and B2 -> S1 (both clocks); under TCP2, S1 -> ASSIGNED and B1 -> B2 (bridge
clock: writing the call frame). What each B and S point means: trace_points.md (and udp_design.md
section 10, tcp2_design.md section 9). Under TCP2 there is no ack, so metric 5 is always 0.

Pack total (trace version 2): how long the four pack and unpack steps of a request took, added up:
the bridge packing the call, the server unpacking it, the server packing the reply, the bridge
unpacking it. Each is timed on its own machine, so the clocks don't matter. It's a separate number,
not a stage: the steps sit inside different metrics under each transport (trace_points.md).
Transfer: the call's and the reply's trips between the VMs with the packing inside them taken out,
so the same thing under every transport:
  TCP:  call (S1 - B2) - bridge pack     reply (B4 - S4) - server pack - bridge unpack
  UDP:  call (S1 - B2) - bridge pack     reply (B4 - S4)
  TCP2: call (S1 - B1)                   reply (B4 - S4)
For older traces it prints the trips as they are, with what's inside them.
Saves trace_pack_size.png too (version 2): the pack total against the NBD request's size, in
64 KiB intervals, for reads and writes.

Message sizes (version 3, with the bridge's --sizes: run_traced_test.sh's sizes argument): every
version 3 run records the size of each call and reply as sent; with --sizes the bridge also counts
the J bytes in each block. From the block's size and its J count, the report works out what each
read's and write's call and reply take in both wire formats, on this run's real data:
  length: 5 bytes per value (a type byte and a 4-byte length) + the values
  escape: per value its type name and J[ (i32: 5 bytes, u8[]: 6), J] between values, the values,
          and one more byte per J inside them
(+ 1 status byte per reply). It checks its numbers for this run's own format against the sizes
actually sent, and prints a table for the two messages that carry the block (a write's call, a
read's reply): the extra bytes each format adds as a share of the data, and how many bytes smaller
length is. Also saved as trace_wire_sizes.png.
"""
import argparse
import csv
import json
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
BRIDGE_FIELDS = [
    ("cookie", "<u8"), ("offset", "<u8"), ("b", "<u8", (7,)), ("req_id", "<i4"),
    ("length", "<u4"), ("heartbeats", "<u2"), ("error", "<u2"), ("op", "u1"), ("pad", "V3"),
]
# Version 2 added the bridge's pack and unpack times (and the server's UNPACK_CALL and PACK_REPLY);
# version 3 the bridge's message sizes and J counts.
PACK_FIELDS = [("pack_ns", "<u4"), ("unpack_ns", "<u4")]
SIZE_FIELDS = [("call_bytes", "<u4"), ("reply_bytes", "<u4"), ("j_count", "<u4")]
DTYPES = {
    (SERVER_KIND, 1): SERVER_DTYPE,
    (SERVER_KIND, 2): SERVER_DTYPE,
    (SERVER_KIND, 3): SERVER_DTYPE,
    (BRIDGE_KIND, 1): np.dtype(BRIDGE_FIELDS),
    (BRIDGE_KIND, 2): np.dtype(BRIDGE_FIELDS + PACK_FIELDS),
    (BRIDGE_KIND, 3): np.dtype(BRIDGE_FIELDS + PACK_FIELDS + SIZE_FIELDS),
}
NOT_COUNTED = 0xFFFF_FFFF  # j_count when the bridge ran without --sizes
# The encode/decode build (commit de836cc, reverted; traced6 is from it) also wrote version 2 bridge
# files, but with C0 and C1 (call_traced's start and end) after B0..B6 instead of the pack times.
# In that build TCP and UDP packed the call before B1 and unpacked the reply after B5, like TCP2.
ENCODE_DECODE_DTYPE = np.dtype(BRIDGE_FIELDS[:3] + [("c", "<u8", (2,))] + BRIDGE_FIELDS[3:])

# Server event kinds (src/trace.rs). QUEUED is UDP only, ASSIGNED UDP and TCP2. UNPACK_CALL and
# PACK_REPLY (version 2) hold durations, not times.
S1, S2, S3, S4, S5, ACK, QUEUED, ASSIGNED, UNPACK_CALL, PACK_REPLY = 1, 2, 3, 4, 5, 6, 7, 8, 9, 10
# The four parts of the pack total, in the order they happen.
PACK_PARTS = ["bridge pack", "server unpack", "server pack", "bridge unpack"]
TRANSPORTS = {0: "TCP", 1: "UDP", 2: "TCP2"}
# The wire format (src/stubs.rs). Files from before it was recorded have 0 there: they were escape.
ENCODINGS = {0: "escape", 1: "length"}
# The server's storage (src/shared_state.rs). Files from before it was recorded have 0 there: the
# server always kept its data in memory then. Bridge files always have 0, since the bridge has none.
STORAGES = {0: "memory", 1: "memory", 2: "file"}
OPS = {0: "read", 1: "write", 3: "flush"}
METRICS_TCP = ["1 request", "2 handler", "3 idle", "4 return", "5 ack"]
# Under UDP and TCP2 metric 3 isn't waiting for a heartbeat: it's the worker packing the reply before
# it starts going out (under TCP the same packing falls inside metric 4).
METRICS_UDP = ["1 request", "2 handler", "3 pack reply", "4 return", "5 ack"]
METRICS = METRICS_TCP  # main() switches it to METRICS_UDP for UDP and TCP2 traces

# The plot's legend: what each metric holds under each transport (trace_points.md). None leaves a
# metric out of the legend (TCP2 has no ack, so metric 5 is always 0).
LEGEND = {
    "TCP": ["1 request: get an ID, pack + send the call, unpack it", "2 handler",
            "3 idle: the result waits for a heartbeat", "4 return: pack, send, unpack the reply", "5 ack"],
    "UDP": ["1 request: get an ID + worker, pack + send the call, unpack it", "2 handler",
            "3 pack reply", "4 return: send the reply's pieces", "5 ack"],
    "TCP2": ["1 request: send the call frame, queue, unpack it", "2 handler", "3 pack reply",
             "4 return: send the result frame", None],
}
# The encode/decode build (see ENCODE_DECODE_DTYPE): TCP and UDP packed and unpacked like TCP2.
LEGEND["TCP*"] = ["1 request: get an ID, send the call, unpack it", "2 handler",
                  "3 idle: the result waits for a heartbeat", "4 return: pack, send the reply", "5 ack"]
LEGEND["UDP*"] = ["1 request: get an ID + worker, send the call, unpack it", "2 handler",
                  "3 pack reply", "4 return: send the reply's pieces", "5 ack"]
LEGEND["TCP2*"] = LEGEND["TCP2"]
# Where the bridge packs before B1 and unpacks after B5, neither is in any bar.
NOT_IN_BARS = ["not in the bars: the bridge packing the call", "and unpacking the reply (see pack total)"]
LEGEND_NOTE = {"TCP2": NOT_IN_BARS, "TCP*": NOT_IN_BARS[:1] + ["and unpacking the reply"],
               "UDP*": NOT_IN_BARS[:1] + ["and unpacking the reply"], "TCP2*": NOT_IN_BARS}


def read_trace(path):
    """Returns (kind, records, dropped, transport, encoding, storage) for one trace file. transport:
    "TCP", "UDP" or "TCP2"; encoding: the wire format, "escape" or "length"; storage: the server's,
    "memory" or "file" (None for a bridge file)."""
    data = Path(path).read_bytes()
    if len(data) < 16 or data[:8] != MAGIC:
        raise ValueError(f"{path}: not a trace file")
    version, kind, transport, size, encoding, storage = struct.unpack_from("<HBBHBB", data, 8)
    dtype = DTYPES.get((kind, version))
    if (kind, version, size) == (BRIDGE_KIND, 2, ENCODE_DECODE_DTYPE.itemsize):
        dtype = ENCODE_DECODE_DTYPE
    if dtype is None or size != dtype.itemsize or transport not in TRANSPORTS or encoding not in ENCODINGS \
            or storage not in STORAGES:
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
    storage = STORAGES[storage] if kind == SERVER_KIND else None
    return kind, records, dropped, TRANSPORTS[transport], ENCODINGS[encoding], storage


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


def fio_jobs(logs):
    """The fio jobs, from the per-I/O logs (fio numbers them: <name>_lat.<job>.log) and, for their
    names, the fio JSON next to them. The jobs run one after another (stonewall), so each one's
    time window says which bridge requests it made. Returns a list of dicts sorted by job number:
    num, name, start and end (ns)."""
    windows = {}
    for p in logs:
        m = re.search(r"_lat\.(\d+)\.log$", p.name)
        rows = read_fio_log(p)
        if not m or not len(rows):
            continue
        num = int(m.group(1))
        start = int((rows[:, 0] * 1_000_000 - rows[:, 1]).min())
        end = int(rows[:, 0].max() * 1_000_000)
        old = windows.get(num)  # several clients: the same job number in each client's logs
        windows[num] = (min(start, old[0]), max(end, old[1])) if old else (start, end)
    names = {}
    for folder in dict.fromkeys(p.parent for p in logs):
        for j in sorted(folder.glob("*.json")):
            try:
                for num, job in enumerate(json.loads(j.read_text())["jobs"], 1):
                    names.setdefault(num, job["jobname"])
            except (ValueError, KeyError, TypeError):
                pass
    return [{"num": n, "name": names.get(n, f"job {n}"), "start": w[0], "end": w[1]}
            for n, w in sorted(windows.items())]


def assign_jobs(b0, jobs):
    """For each bridge request (by B0, when the bridge read it), the index in jobs of the fio job
    that made it, or -1. fio's times are whole milliseconds, hence the 2 ms of slack."""
    out = np.full(len(b0), -1, dtype=np.int64)
    for i, job in enumerate(jobs):
        out[(b0 >= job["start"] - 2_000_000) & (b0 <= job["end"] + 2_000_000)] = i
    return out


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
    client[i] numbers the bridge trace file (so the client VM) that bridge[i] came from.
    "queued" and "assigned" are the UDP and TCP2 events, 0 where there are none. With version 2
    traces, also the four pack parts and "pack total" (server parts 0 where missing)."""
    times = {}
    for kind in (S1, S2, S3, S4, S5, ACK, QUEUED, ASSIGNED, UNPACK_CALL, PACK_REPLY):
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
    ids = rows["req_id"].tolist()
    t["queued"] = np.array([times[QUEUED].get(r, 0) for r in ids], dtype=np.int64)
    t["assigned"] = np.array([times[ASSIGNED].get(r, 0) for r in ids], dtype=np.int64)
    t["op"] = rows["op"].astype(np.int64)
    t["offset"] = rows["offset"].astype(np.int64)
    t["length"] = rows["length"].astype(np.int64)
    t["req_id"] = rows["req_id"].astype(np.int64)
    t["client"] = client[keep].astype(np.int64)
    t["heartbeats"] = rows["heartbeats"].astype(np.int64)
    t["error"] = rows["error"].astype(np.int64)
    t["1 request"] = t["S2"] - t["B1"]
    t["2 handler"] = t["S3"] - t["S2"]
    t[METRICS[2]] = t["S4"] - t["S3"]
    t["4 return"] = t["B4"] - t["S4"]
    t["5 ack"] = t["B5"] - t["B4"]
    t["total"] = t["B5"] - t["B1"]
    if "pack_ns" in rows.dtype.names:
        t["bridge pack"] = rows["pack_ns"].astype(np.int64)
        t["server unpack"] = np.array([times[UNPACK_CALL].get(r, 0) for r in ids], dtype=np.int64)
        t["server pack"] = np.array([times[PACK_REPLY].get(r, 0) for r in ids], dtype=np.int64)
        t["bridge unpack"] = rows["unpack_ns"].astype(np.int64)
        t["pack total"] = sum(t[p] for p in PACK_PARTS)
    if "j_count" in rows.dtype.names:
        t["call bytes"] = rows["call_bytes"].astype(np.int64)
        t["reply bytes"] = rows["reply_bytes"].astype(np.int64)
        t["j count"] = rows["j_count"].astype(np.int64)
    return t


# ---- Message sizes in both wire formats (version 3 with --sizes) ----

TAG_I32, TAG_U8S = len("i32"), len("u8[]")  # the escape format's type names


def j_in_i32(x):
    """How many of each i32's 4 bytes are J (0x4A)."""
    x = np.asarray(x, dtype=np.int64) & 0xFFFF_FFFF
    return sum(((x >> s) & 0xFF) == 0x4A for s in (0, 8, 16, 24)).astype(np.int64)


def packed_sizes(values):
    """values: one (type name length, byte count, J count) per parameter, each an array over the
    requests. Returns (value bytes, escape size, length size) per request (stubs/escape.rs and
    stubs/length.rs)."""
    raw = sum(v[1] for v in values)
    escape = sum(tag + 2 + n + j for tag, n, j in values) + 2 * (len(values) - 1)
    length = sum(5 + n for _, n, _ in values)
    return raw, escape, length


def wire_sizes(t, transport):
    """For each traced read and write that succeeded and has a J count: its call and reply sizes
    in both formats. Returns {(op, "call" or "reply"): dict(mask, block, values, escape, length,
    sent)}, sizes in bytes per request; or None if the J bytes weren't counted (no --sizes)."""
    if "j count" not in t:
        return None
    usable = (t["error"] == 0) & (t["j count"] != NOT_COUNTED)
    out = {}
    for op in (0, 1):
        mask = usable & (t["op"] == op)
        if not mask.any():
            continue
        n, j = t["length"][mask], t["j count"][mask]
        offset = t["offset"][mask]
        name = b"read" if op == 0 else b"write"
        # The call: [name, request ID (TCP and UDP), offset, length (read) or data (write)].
        call = [(TAG_U8S, np.full_like(n, len(name)), 0)]
        if transport != "TCP2":
            call.append((TAG_I32, 4, j_in_i32(t["req_id"][mask])))
        call.append((TAG_I32, 4, j_in_i32(offset)))
        call.append((TAG_I32, 4, j_in_i32(n)) if op == 0 else (TAG_U8S, n, j))
        # The reply: a status byte, then [the data] (read) or [bytes written] (write).
        reply = [(TAG_U8S, n, j)] if op == 0 else [(TAG_I32, 4, j_in_i32(n))]
        for trip, values, sent, status in (("call", call, t["call bytes"][mask], 0),
                                           ("reply", reply, t["reply bytes"][mask], 1)):
            raw, escape, length = (np.broadcast_to(x, n.shape) + status for x in packed_sizes(values))
            out[(op, trip)] = dict(mask=mask, block=n, values=raw, escape=escape, length=length, sent=sent)
    return out


SIZE_COLUMNS = ["Message", "Escape (old) extra", "Length (new) extra", "New is smaller by"]


def size_table(sizes, encoding):
    """The size table: for the two messages that carry the block (a write's call, a read's reply),
    the mean extra bytes each format adds beyond the values, as a share of them, and how many bytes
    smaller length is. Returns (rows of strings, a summary line per row's message, the check line)."""
    rows, summary, mismatched = [], [], 0
    for op, trip in ((1, "call"), (0, "reply")):
        if (op, trip) not in sizes:
            continue
        r = sizes[(op, trip)]
        v, e, l = r["values"].mean(), r["escape"].mean(), r["length"].mean()
        rows.append([f"{OPS[op]} {trip}", f"{(e - v) / v * 100:.3f}%", f"{(l - v) / v * 100:.3f}%",
                     f"{e - l:,.0f} B"])
        summary.append(f"{len(r['block']):,} {OPS[op]}s, mean block {r['block'].mean() / 1024:.0f} KiB")
        # Every message of these two kinds, and the small ones, must match this run's own format.
        mismatched += int((r["sent"] != r[encoding]).sum())
    for key in ((0, "call"), (1, "reply")):
        if key in sizes:
            mismatched += int((sizes[key]["sent"] != sizes[key][encoding]).sum())
    if mismatched:
        check = (f"!! {mismatched} messages differ from the {encoding} sizes worked out here: "
                 f"don't trust the other format's numbers")
    else:
        check = f"check: every message this run sent matches the {encoding} size worked out here"
    return rows, summary, check


def print_wire_sizes(sizes, encoding):
    """The size table, printed (also saved as trace_wire_sizes.png)."""
    rows, summary, check = size_table(sizes, encoding)
    print(f"\nmessage sizes in both wire formats, on this run's data ({'; '.join(summary)}; "
          f"trace_wire_sizes.png)")
    widths = [max(len(c), *(len(r[i]) for r in rows)) + 2 for i, c in enumerate(SIZE_COLUMNS)]
    for r in [SIZE_COLUMNS] + rows:
        print("  " + r[0].ljust(widths[0]) + "".join(x.rjust(w) for x, w in zip(r[1:], widths[1:])))
    print(f"  extra: bytes beyond the data itself, as a share of it")
    print(f"  {check}")


def plot_size_table(plt, sizes, encoding, out_dir, label):
    """The size table as an image: trace_wire_sizes.png."""
    rows, summary, check = size_table(sizes, encoding)
    fig, ax = plt.subplots(figsize=(8, 0.4 * len(rows) + 1.6))
    ax.set_axis_off()
    table = ax.table(cellText=rows, colLabels=SIZE_COLUMNS, loc="upper center", cellLoc="right",
                     colLoc="center", bbox=[0, 0.3, 1, 0.7])
    table.auto_set_font_size(False)
    table.set_fontsize(10)
    for (r, c), cell in table.get_celld().items():
        cell.set_edgecolor("#cccccc")
        if r == 0:
            cell.set_facecolor("#eeeeee")
            cell.set_text_props(weight="bold")
        elif c == 0:
            cell.set_text_props(ha="left")
    ax.text(0, 0.12, f"extra: bytes beyond the data itself, as a share of it\n{check}",
            transform=ax.transAxes, fontsize=9, va="center",
            color="#b00000" if check.startswith("!!") else "black")
    ax.set_title(f"Message sizes in both wire formats ({label})\n{'; '.join(summary)}", fontsize=11)
    fig.tight_layout()
    path = out_dir / "trace_wire_sizes.png"
    fig.savefig(path, dpi=150, bbox_inches="tight")
    plt.close(fig)
    return path


def trips(t, transport, encode_decode=False):
    """The call's and the reply's trips between the VMs, (call, reply, note), in ns per request.
    With the pack parts (version 2), the packing inside each trip is taken out, so they are pure
    transfer under every transport; without them, note says what else is inside. encode_decode:
    the traces come from the encode/decode build (see ENCODE_DECODE_DTYPE)."""
    if encode_decode and transport == "TCP":
        return t["S1"] - t["B2"], t["B4"] - t["S4"], "encode/decode build: reply includes server packing"
    if encode_decode and transport == "UDP":
        return t["S1"] - t["B2"], t["B4"] - t["S4"], "encode/decode build: pure transfer"
    if transport == "TCP2":
        return t["S1"] - t["B1"], t["B4"] - t["S4"], "pure transfer"
    call, reply = t["S1"] - t["B2"], t["B4"] - t["S4"]
    if "pack total" in t:
        call = call - t["bridge pack"]
        if transport == "TCP":
            reply = reply - t["server pack"] - t["bridge unpack"]
        return call, reply, "packing taken out"
    if transport == "TCP":
        return call, reply, "call includes bridge packing; reply includes server packing and bridge unpacking"
    return call, reply, "call includes bridge packing"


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


BIN = 64 * 1024  # the size graph's interval


def size_bins(length):
    """Index of each request's 64 KiB interval: (0, 64 KiB] is 0, (64, 128] is 1, and so on."""
    return (length - 1) // BIN


def size_rows(t, op, values):
    """Per 64 KiB interval for one operation: (index, n, mean, p10, p50, p90) of values, in ns.
    Intervals with fewer than 5 requests are left out."""
    mask = t["op"] == op
    bins, v = size_bins(t["length"][mask]), values[mask]
    rows = []
    for b in np.unique(bins):
        x = v[bins == b]
        if len(x) >= 5:
            rows.append((int(b), len(x), x.mean(), pct(x, 10), pct(x, 50), pct(x, 90)))
    return rows


def plot_pack_size(plt, t, out_dir, transport):
    """The pack total against the NBD request's size: per 64 KiB interval, the median (dot), the
    10th to 90th percentiles (bar) and the mean (cross, dashed), reads and writes side by side.
    The mean can fall outside the bar when a few requests in the interval were very slow."""
    fig, ax = plt.subplots(figsize=(10, 5.5))
    any_rows = False
    for op, color, shift in ((0, "#534AB7", -0.12), (1, "#D85A30", 0.12)):
        rows = size_rows(t, op, t["pack total"])
        if not rows:
            continue
        any_rows = True
        x = np.array([b + 0.5 + shift for b, *_ in rows]) * BIN / 1024
        mean, p10, p50, p90 = (np.array([r[i] for r in rows]) / 1000 for i in (2, 3, 4, 5))
        ax.errorbar(x, p50, yerr=[p50 - p10, p90 - p50], fmt="o-", color=color, capsize=3,
                    markersize=5, linewidth=1.5,
                    label=f"{OPS[op]}s: median, bar 10th to 90th percentile")
        ax.plot(x, mean, "x--", color=color, linewidth=1, markersize=6, alpha=0.8,
                label=f"{OPS[op]}s: mean")
    if not any_rows:
        plt.close(fig)
        return None
    edges = np.arange(0, 1024 + 1, BIN // 1024)
    ax.set_xticks(edges[::2])
    ax.set_xlim(0, edges[-1])
    for e in edges:
        ax.axvline(e, color="#dddddd", linewidth=0.8, zorder=0)
    ax.set_ylim(bottom=0)
    ax.set_xlabel("NBD request size (KiB), in 64 KiB intervals")
    ax.set_ylabel("pack total (us)")
    ax.set_title(f"Packing and unpacking time per request by size ({transport})\n"
                 "bridge pack + server unpack + server pack + bridge unpack", fontsize=11)
    ax.legend(loc="upper left", fontsize=9)
    fig.tight_layout()
    path = out_dir / "trace_pack_size.png"
    fig.savefig(path, dpi=150)
    plt.close(fig)
    return path


def plot_stacked(plt, t, out_dir, clients, bounds, sigmas, jobs, legend, label):
    """Mean time in each of metrics 1-5, stacked. With fio logs, one panel per fio job, showing
    the operations that job made (randrw-50-50: a read and a write column; randwrite-flush: a write
    and a flush column). Without fio logs, one panel per operation. With several clients
    (run_traced_test.sh two-clients), each of those panels once per client, side by side, so the
    clients' figures can be compared. Every panel has the same scale, 0-6 ms, so panels and runs can
    be compared by eye.
    A bar taller than that is cut off at the top, with its real height written on it.
    The legend notes each client's clock bound (bounds/sigmas in ns, None when unknown), which
    applies to metrics 1 and 4, the two that use both VMs' clocks. legend: the LEGEND entry to use;
    label: the run's transport, wire format and storage, for the title."""
    panels = []  # (title, [(op, mask)])
    # Whose requests each panel shows: everyone's, or with several clients, one client's per panel.
    if len(clients) > 1:
        whose = [(f"\n{name}", t["client"] == n) for n, name in enumerate(clients)]
    else:
        whose = [("", np.ones(len(t["op"]), dtype=bool))]
    if jobs:
        for i, job in enumerate(jobs):
            for suffix, mine in whose:
                in_job = (t["job"] == i) & mine
                # Leave out an operation the job barely made (e.g. a stray read at a job boundary).
                cols = [(op, in_job & (t["op"] == op)) for op in (0, 1, 3)]
                cols = [(op, m) for op, m in cols if m.sum() >= max(1, 0.01 * in_job.sum())]
                if cols:
                    panels.append((job["name"] + suffix, cols))
    else:
        for op in (0, 1, 3):
            for suffix, mine in whose:
                mask = (t["op"] == op) & mine
                if mask.any():
                    panels.append((OPS[op] + suffix, [(op, mask)]))
    if not panels:
        return None

    # One scale for every panel, in ms. Change it here to suit a set of runs.
    limit = 6

    widths = [len(cols) for _, cols in panels]
    fig, axes = plt.subplots(1, len(panels), figsize=(3 + 2.2 * sum(widths), 5), squeeze=False,
                             gridspec_kw={"width_ratios": widths})
    bars = []
    for ax, (title, cols) in zip(axes[0], panels):
        means = [[t[m][mask].mean() / 1e6 for m in METRICS] for _, mask in cols]  # ms
        for x, col in enumerate(means):
            bottom = 0.0
            for v, c in zip(col, COLORS):
                bar = ax.bar(x, v, bottom=bottom, color=c, width=0.55)  # drawing stops at the limit
                if len(bars) < len(METRICS):  # one handle per stage for the legend
                    bars.append(bar)
                bottom += v
            text = f"{bottom:.2f} ms" if bottom < 1000 else f"{bottom / 1000:.2f} s"
            if bottom <= limit:
                ax.text(x, bottom, text, ha="center", va="bottom", fontsize=9)
            else:  # cut off: write the real height inside the top of the bar
                ax.text(x, limit * 0.98, f"▲ {text}", ha="center", va="top", fontsize=9,
                        color="white", fontweight="bold")
        ax.set_xticks(range(len(cols)), [f"{OPS[op]}\n(n={int(mask.sum())})" for op, mask in cols])
        ax.set_xlim(-0.6, len(cols) - 0.4)
        ax.set_ylim(0, limit)
        ax.set_ylabel("mean time (ms)")
        ax.set_title(title, fontsize=10)
    fig.suptitle(f"Where a request's time goes (mean of each stage, {label})")

    # Legend: the stages top to bottom, as stacked, then any note and the clock bounds.
    blank = plt.Rectangle((0, 0), 0, 0, alpha=0)
    pairs = [(bar, name) for bar, name in zip(bars, LEGEND[legend]) if name is not None]
    handles = [bar for bar, _ in pairs][::-1]
    names = [name for _, name in pairs][::-1]
    for line in LEGEND_NOTE.get(legend, []):
        handles.append(blank)
        names.append(line)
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
    kind, records, dropped, transport, encoding, storage = read_trace(path)
    w = csv.writer(sys.stdout)
    if kind == SERVER_KIND:
        w.writerow(["req_id", "kind", "t_ns"])
        for r in records:
            w.writerow([r["req_id"], r["kind"], r["t"]])
    else:
        packs = [f for f in ("pack_ns", "unpack_ns", "call_bytes", "reply_bytes", "j_count")
                 if f in records.dtype.names]
        w.writerow(["cookie", "op", "offset", "length", "req_id", "heartbeats", "error"]
                   + [f"B{i}" for i in range(7)] + packs)
        for r in records:
            w.writerow([r["cookie"], r["op"], r["offset"], r["length"], r["req_id"], r["heartbeats"],
                        r["error"]] + list(r["b"]) + [r[k] for k in packs])
    where = f", {storage} storage" if storage else ""
    print(f"# {len(records)} records, {dropped} dropped, {transport}, {encoding}{where}", file=sys.stderr)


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
    bridges, servers, bridge_dirs, server_dirs, transports, storages = [], [], [], [], set(), set()
    for p in bins:
        kind, records, dropped, transport, encoding, storage = read_trace(p)
        transports.add((transport, encoding))
        if storage:
            storages.add(storage)
        if kind == SERVER_KIND:
            servers.append(records)
            server_dirs.append(p.parent)
        else:
            if bridges and records.dtype != bridges[0].dtype:
                sys.exit("these bridge traces come from builds with different trace versions: "
                         "report on one run at a time")
            bridges.append(records)
            bridge_dirs.append(p.parent)
        name = "server" if kind == SERVER_KIND else "bridge"
        note = f", {dropped} DROPPED" if dropped else ""
        where = f", {storage} storage" if storage else ""
        print(f"{p}: {name}, {transport}, {encoding}{where}, {len(records)} records{note}")
    if not servers:
        sys.exit("no server trace (rcp_server_*.bin) found: copy it from the server VM too, "
                 "e.g. scripts/fetch_trace.sh TAG <server ip>")
    if not bridges:
        sys.exit("no bridge trace (rcp_bridge_*.bin) found: copy it from the client VM, "
                 "e.g. scripts/fetch_trace.sh TAG <client ip>")
    if len(transports) > 1:
        sys.exit("these traces come from builds with different transports or wire formats: "
                 "report on one run at a time")
    if len(storages) > 1:
        sys.exit("these server traces come from builds with different storage (memory and file): "
                 "report on one run at a time")
    transport, encoding = transports.pop()
    storage = storages.pop()
    label = f"{transport}, {encoding}, {storage} storage"  # for titles
    encode_decode = "c" in bridges[0].dtype.names
    legend = transport + ("*" if encode_decode else "")  # which LEGEND entry the plot uses
    if encode_decode:
        label += ", encode/decode build"
        print("(bridge traces from the encode/decode build, commit de836cc: the bridge packed the call "
              "before B1 and unpacked the reply after B5, so neither is in metrics 1-5 (they are in "
              "'before B1' and 'after B5'), unlike the TCP and UDP builds before and after it)")
    udp = transport == "UDP"
    tcp2 = transport == "TCP2"
    global METRICS
    METRICS = METRICS_TCP if transport == "TCP" else METRICS_UDP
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
    print(f"\n{label}: {len(t['op'])} requests joined (of {len(bridge)} bridge records)")
    if len(t["op"]) == 0:
        sys.exit("no bridge request matched a server request: are these traces from the same run?")
    jobs = fio_jobs(logs)
    t["job"] = assign_jobs(t["B0"], jobs)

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
        if udp:
            queued = mask & (t["queued"] > 0) & (t["assigned"] > 0)
            print(stats_line("queue wait", (t["assigned"] - t["queued"])[queued]))
            print(stats_line("send call", (t["S1"] - t["B2"])[mask]))
        elif tcp2:
            queued = mask & (t["assigned"] > 0)
            print(stats_line("queue wait", (t["assigned"] - t["S1"])[queued]))
            print(stats_line("send call", (t["B2"] - t["B1"])[mask]))
        print(stats_line("before B1", (t["B1"] - t["B0"])[mask]))
        print(stats_line("after B5", (t["B6"] - t["B5"])[mask]))
        if "pack total" in t:
            print(stats_line("pack total", t["pack total"][mask]))
            for part in PACK_PARTS:
                print(stats_line(f" {part}", t[part][mask]))

    # Several clients at once (run_traced_test.sh two-clients): each one's share, and how long they
    # ran together. Errors are the NBD errors the bridge sent back to its kernel.
    if len(clients) > 1:
        print(f"\nper client (times in us)")
        print(f"  {'client':<16}{'requests':>9}{'reads':>8}{'writes':>8}{'flushes':>9}{'errors':>8}"
              f"{'mean total':>12}{'p99 total':>11}{'MiB moved':>11}")
        spans = []
        for n, name in enumerate(clients):
            m = t["client"] == n
            if not m.any():
                print(f"  {name:<16}{0:>9}")
                continue
            ops = t["op"][m]
            spans.append((t["B0"][m].min(), t["B6"][m].max()))
            print(f"  {name:<16}{int(m.sum()):>9}{int((ops == 0).sum()):>8}{int((ops == 1).sum()):>8}"
                  f"{int((ops == 3).sum()):>9}{int((t['error'][m] != 0).sum()):>8}"
                  f"{t['total'][m].mean() / 1000:>12.1f}{pct(t['total'][m], 99) / 1000:>11.1f}"
                  f"{t['length'][m].sum() / 2**20:>11.0f}")
        if len(spans) > 1:
            together = (min(e for _, e in spans) - max(s for s, _ in spans)) / 1e9
            longest = max(e - s for s, e in spans) / 1e9
            print(f"  all clients active at once for {max(together, 0):.1f} s of the longest client's {longest:.1f} s")

    # Means per fio job: the numbers in the plot.
    if jobs:
        print(f"\nmeans per fio job (us; the plot's numbers)")
        # With several clients, one set of rows per client, as the plot has one panel per client.
        whose = [(name, t["client"] == c) for c, name in enumerate(clients)] if len(clients) > 1 \
            else [("", np.ones(len(t["op"]), dtype=bool))]
        width = max(len(name) for name, _ in whose) + 2 if len(clients) > 1 else 0
        print(f"  {'job':<16}{'client' if width else '':<{width}}{'op':<7}{'n':>7}"
              + "".join(f"{m:>11}" for m in METRICS + ["total"]))
        for i, job in enumerate(jobs):
            for name, mine in whose:
                for op in (0, 1, 3):
                    mask = (t["job"] == i) & (t["op"] == op) & mine
                    if mask.any():
                        print(f"  {job['name']:<16}{name:<{width}}{OPS[op]:<7}{int(mask.sum()):>7}"
                              + "".join(f"{t[m][mask].mean() / 1000:>11.1f}" for m in METRICS + ["total"]))
        outside = int((t["job"] < 0).sum())
        if outside:
            print(f"  ({outside} requests fell outside every job's time window)")

    # The trips between the VMs: how long the call and the reply took to cross. The one carrying
    # the data (a write's call, a read's reply) also gets a rate.
    call, reply, note = trips(t, transport, encode_decode)
    print(f"\ntrips between the VMs ({note}; us)")
    print(f"  {'op':<7}{'trip':<7}{'n':>7}{'mean':>10}{'median':>10}{'mean size':>12}{'data rate':>13}")
    for op in (1, 0, 3):
        mask = t["op"] == op
        if not mask.any():
            continue
        size = t["length"][mask]
        for trip, x, data in (("call", call[mask], op == 1), ("reply", reply[mask], op == 0)):
            rate = f"{size.sum() / x.sum() * 1e9 / 2**20:.0f} MiB/s" if data and x.sum() > 0 else ""
            print(f"  {OPS[op]:<7}{trip:<7}{len(x):>7}{x.mean() / 1000:>10.1f}{np.median(x) / 1000:>10.1f}"
                  f"{size.mean() / 1024:>8.0f} KiB{rate:>13}")

    # The pack total by request size: the numbers in trace_pack_size.png.
    if "pack total" in t:
        print(f"\npack total by NBD request size (us; trace_pack_size.png)")
        print(f"  {'op':<7}{'size (KiB)':<14}{'n':>7}{'mean':>10}{'p10':>10}{'median':>10}{'p90':>10}")
        for op in (0, 1):
            for b, n, *values in size_rows(t, op, t["pack total"]):
                lo, hi = b * BIN // 1024, (b + 1) * BIN // 1024
                print(f"  {OPS[op]:<7}{f'{lo}-{hi}':<14}{n:>7}" + "".join(f"{v / 1000:>10.1f}" for v in values))

    # Message sizes in both formats (version 3, with --sizes).
    sizes = wire_sizes(t, transport)
    if sizes:
        print_wire_sizes(sizes, encoding)
    elif "j count" in t:
        print("\n(message sizes: the bridge ran without --sizes, so there are no J counts to compare "
              "the formats with; run_traced_test.sh's sizes argument turns it on)")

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

    print("\nclock bounds (chrony snapshot taken when the traces were copied)")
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

    # Clock check, per client. Two one-packet trips, one each way, should take about as long:
    # (out - back) / 2 estimates server clock - bridge clock. It also includes any real difference
    # between the directions.
    #   TCP: writes and flushes, whose final heartbeat (B3 -> S4) and reply (S5 -> B4) are small.
    #   UDP: every request: REQUEST_ID (B1 -> QUEUED) and READY (ASSIGNED -> B2). A lost packet
    #        or a request that waited in the queue only moves a few of them; the median holds.
    #   TCP2: flushes, whose call frame (B1 -> S1) and result frame (S4 -> B4) are both tiny. fio on a
    #         raw device sends no flushes, so without them: the call frames of reads (B1 -> S1) out
    #         and the result frames of writes (S4 -> B4) back, also tiny. Those come from different
    #         requests, so only their medians are compared.
    print("\nclock check")
    for n in range(len(clients)):
        if udp:
            small = (t["client"] == n) & (t["queued"] > 0) & (t["assigned"] > 0)
            out = (t["queued"] - t["B1"])[small]
            back = (t["B2"] - t["assigned"])[small]
        elif tcp2:
            small = (t["client"] == n) & (t["op"] == 3)
            out = (t["S1"] - t["B1"])[small]
            back = (t["B4"] - t["S4"])[small]
            reads = (t["client"] == n) & (t["op"] == 0)
            writes = (t["client"] == n) & (t["op"] == 1)
            if not small.any() and reads.any() and writes.any():
                out = (t["S1"] - t["B1"])[reads]
                back = (t["B4"] - t["S4"])[writes]
                offset = (np.median(out) - np.median(back)) / 2 / 1000
                line = (f"  {clients[n]}: estimated server - bridge clock offset: {offset:.1f} us "
                        f"(read calls out, write results back; medians only)")
                if bounds[n] is not None:
                    line += f" (chrony bound +-{bounds[n] / 1000:.1f} us)"
                print(line)
                continue
        else:
            small = (t["op"] != 0) & (t["client"] == n)
            out = (t["S4"] - t["B3"])[small]
            back = (t["B4"] - t["S5"])[small]
        if not small.any():
            continue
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
        path = plot_stacked(plt, t, out_dir, clients, bounds, sigmas, jobs, legend, label)
        if path:
            saved.append(path)
        if "pack total" in t:
            path = plot_pack_size(plt, t, out_dir, label)
            if path:
                saved.append(path)
        if sizes:
            saved.append(plot_size_table(plt, sizes, encoding, out_dir, label))
    if args.csv:
        path = out_dir / "trace_joined.csv"
        cols = ["req_id", "client", "job", "op", "offset", "length", "heartbeats", "error"] + [f"B{i}" for i in range(7)] \
            + [f"S{k}" for k in (S1, S2, S3, S4, S5)] + (["queued", "assigned"] if udp else ["assigned"] if tcp2 else []) \
            + METRICS + ["total"] + (PACK_PARTS + ["pack total"] if "pack total" in t else [])
        with open(path, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(cols)
            names = {"client": lambda v: clients[v], "job": lambda v: jobs[v]["name"] if v >= 0 else ""}
            for i in range(len(t["op"])):
                w.writerow([names[c](t[c][i]) if c in names else int(t[c][i]) for c in cols])
        saved.append(path)
    for p in saved:
        print(f"saved {p}")


if __name__ == "__main__":
    main()
