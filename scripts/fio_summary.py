#!/usr/bin/env python3
"""Print a short table from fio JSON results.

usage: python3 scripts/fio_summary.py fio_results/<file>.json [more.json ...]
"""
import json
import sys


def summarize(path):
    with open(path) as f:
        text = f.read()
    # fio can print warnings before the JSON; start at the first brace.
    data = json.loads(text[text.index("{"):])
    print(f"\n{path}  (host {data.get('hostname', '?')})")
    print(f"{'job':<14}{'op':<7}{'IOPS':>10}{'MiB/s':>10}{'mean ms':>10}{'p99 ms':>10}{'errors':>8}")
    for job in data["jobs"]:
        for op in ("read", "write"):
            stats = job[op]
            if stats["total_ios"] == 0:
                continue
            lat = stats["clat_ns"]
            p99 = lat.get("percentile", {}).get("99.000000", 0)
            print(f"{job['jobname']:<14}{op:<7}{stats['iops']:>10.0f}"
                  f"{stats['bw_bytes'] / 2**20:>10.2f}{lat['mean'] / 1e6:>10.2f}"
                  f"{p99 / 1e6:>10.2f}{job['error']:>8}")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__.strip(), file=sys.stderr)
        sys.exit(1)
    for path in sys.argv[1:]:
        summarize(path)
