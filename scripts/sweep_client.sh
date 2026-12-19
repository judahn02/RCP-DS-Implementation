#!/usr/bin/env bash
# Part 3's benchmark sweep, on a client VM as root (scripts/run_sweep.sh runs it from your machine):
#
#   RUN_TAG=TAG TRANSPORT=tcp ENCODING=length scripts/sweep_client.sh raw|fs [bs] [qd] [mix] [flush]
#
# Builds and starts the bridge, attaches /dev/nbd0, then:
#   raw  benchmarks the device itself. Run it first: fs runs mkfs, which wipes the disk.
#   fs   mkfs.ext4, mount, then checks the filesystem with ordinary work: copies a source tree in
#        (/usr/include and this repository's files), unmounts, mounts again, and compares every
#        file's SHA-256 with the original (fs_check.txt). Then benchmarks a file on the mount.
# The sweeps (all of them if none are named), each point a separate fio run of SWEEP_RUNTIME
# seconds after a 2 s warm-up, over the first SWEEP_SIZE of the device (or a file that big):
#   bs     block size 4k, 16k, 64k, 256k, 1m        random 50/50 read/write, queue depth 16
#   qd     queue depth 1, 2, 4, 8, 16, 32           random 50/50, 64k
#   mix    reads 0, 25, 50, 75, 100 %               random, 64k, queue depth 16
#   flush  random writes, fdatasync after every N writes: never, 64, 16, 4, 1 (64k, queue depth 16)
# bs_64k, qd_16 and mix_50 are the same point, run three times: they should agree.
# Every run uses direct=1, so the client's page cache is never what's measured.
# Results: fio_results/sweep_TAG/MODE/<point>.json (fio's JSON), settings.txt and, for fs,
# fs_check.txt. Ends by unmounting, detaching and stopping the bridge.
set -euo pipefail

cd "$(dirname "$0")"
source ./config.sh
scripts_dir="$PWD"
cd ..
project_dir="$PWD"

usage="usage: RUN_TAG=TAG TRANSPORT=... ENCODING=... $0 raw|fs [bs] [qd] [mix] [flush]"
mode="${1:-}"
[[ "$mode" == raw || "$mode" == fs ]] || { echo "$usage" >&2; exit 1; }
shift
sweeps=("$@")
(( ${#sweeps[@]} )) || sweeps=(bs qd mix flush)
for s in "${sweeps[@]}"; do
	[[ "$s" =~ ^(bs|qd|mix|flush)$ ]] || { echo "$usage  (unknown sweep '$s')" >&2; exit 1; }
done
[[ -n "${RUN_TAG:-}" ]] || { echo "$usage  (RUN_TAG is required)" >&2; exit 1; }
runtime="${SWEEP_RUNTIME:-20}"
size="${SWEEP_SIZE:-128M}"
mnt=/mnt/rcp_nbd
out="$project_dir/fio_results/sweep_$RUN_TAG/$mode"
if [[ -e "$out" ]]; then
	echo "$out already exists: pick another RUN_TAG" >&2
	exit 1
fi
mkdir -p "$out"

finish() {
	mountpoint -q "$mnt" && umount "$mnt"
	"$scripts_dir/client.sh" cleanup
}
trap finish EXIT
"$scripts_dir/client.sh" prepare

{
	echo "tag: $RUN_TAG"
	echo "mode: $mode"
	echo "transport: $TRANSPORT"
	echo "encoding: $ENCODING"
	echo "client: $(hostname)"
	echo "date: $(date '+%F %T')"
	echo "fio: $(fio --version)"
	echo "runtime per point: ${runtime}s (+2s warm-up)"
	echo "size: $size"
	echo "sweeps: ${sweeps[*]}"
} > "$out/settings.txt"

if [[ "$mode" == raw ]]; then
	target="$NBD_DEV"
else
	echo "== mkfs.ext4 on $NBD_DEV and mount at $mnt"
	mkfs.ext4 -F -q "$NBD_DEV"
	mkdir -p "$mnt"
	mount "$NBD_DEV" "$mnt"
	df -h "$mnt" | tail -n 1

	echo "== filesystem check: copy a source tree in, unmount, mount again, compare"
	src="$(mktemp -d)"
	mkdir -p "$src/repo"
	git -C "$project_dir" archive HEAD | tar -x -C "$src/repo"
	cp -a /usr/include "$src/include"
	(cd "$src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$out/source.sha256"
	files=$(wc -l < "$out/source.sha256")
	bytes=$(du -sb "$src" | cut -f1)
	start=$(date +%s.%N)
	cp -a "$src/." "$mnt/tree"
	sync
	copied=$(date +%s.%N)
	umount "$mnt"  # drops the cached files: what's read next comes from the server
	mount "$NBD_DEV" "$mnt"
	remounted=$(date +%s.%N)
	if (cd "$mnt/tree" && sha256sum --quiet -c "$out/source.sha256") > "$out/fs_mismatches.txt" 2>&1; then
		result="identical"
	else
		result="DIFFERENT ($(grep -c FAILED "$out/fs_mismatches.txt" || true) files)"
	fi
	compared=$(date +%s.%N)
	{
		echo "source tree: /usr/include and this repository's files ($(git -C "$project_dir" rev-parse --short HEAD))"
		echo "files: $files, bytes: $bytes"
		echo "copy in + sync: $(awk "BEGIN { printf \"%.1f\", $copied - $start }") s"
		echo "read back after unmount + mount, SHA-256 of every file: $(awk "BEGIN { printf \"%.1f\", $compared - $remounted }") s"
		echo "result: $result"
	} | tee "$out/fs_check.txt"
	rm -rf "$src" "$mnt/tree"
	sync
	[[ "$result" == identical ]] || { echo "!! the filesystem check failed: see $out/fs_mismatches.txt" >&2; exit 1; }
	target="$mnt/fio.dat"
fi

point() { # point NAME fio-options...: one fio run, saved as NAME.json
	local name="$1"
	shift
	echo "== $mode $name: $*"
	fio --name="$name" --filename="$target" --size="$size" --ioengine=libaio --direct=1 \
		--time_based --runtime="$runtime" --ramp_time=2 --norandommap --group_reporting \
		--percentile_list=50:90:99:99.9 --output-format=json --output="$out/$name.json" "$@"
	python3 - "$out/$name.json" <<'EOF'
import json, sys
j = json.load(open(sys.argv[1]))["jobs"][0]
parts = []
for d in ("read", "write"):
    if j[d]["total_ios"]:
        p = j[d]["clat_ns"]["percentile"]
        parts.append(f"{d} {j[d]['bw_bytes'] / 2**20:.1f} MiB/s, p50 {p['50.000000'] / 1e3:.0f} us, "
                     f"p99 {p['99.000000'] / 1e3:.0f} us")
print("   " + "; ".join(parts))
EOF
}

for s in "${sweeps[@]}"; do
	case "$s" in
		bs) for bs in 4k 16k 64k 256k 1m; do point "bs_$bs" --rw=randrw --rwmixread=50 --bs="$bs" --iodepth=16; done ;;
		qd) for qd in 1 2 4 8 16 32; do point "qd_$qd" --rw=randrw --rwmixread=50 --bs=64k --iodepth="$qd"; done ;;
		mix) for m in 0 25 50 75 100; do point "mix_$m" --rw=randrw --rwmixread="$m" --bs=64k --iodepth=16; done ;;
		flush)
			point flush_none --rw=randwrite --bs=64k --iodepth=16
			for n in 64 16 4 1; do point "flush_$n" --rw=randwrite --bs=64k --iodepth=16 --fdatasync="$n"; done
			;;
	esac
done
echo "== sweep done: $out"
