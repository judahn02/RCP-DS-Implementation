#!/usr/bin/env bash
# Run on a client VM as root, after `git pull`:
#   scripts/client.sh            build, start the bridge, attach /dev/nbd0, run fio, then detach
#   scripts/client.sh prepare    build, start the bridge and attach /dev/nbd0
#   scripts/client.sh fio        run the fio jobs against /dev/nbd0 (it must be attached)
#   scripts/client.sh cleanup    detach /dev/nbd0 and stop the bridge
#   scripts/client.sh verify     build, start the bridge, and check the NBD deliverables: attach,
#                                the size, a dd pattern read back with dd and hexdump, detach and
#                                attach again. Prints the evidence and saves it in fio_results/.
#
# The RPC server must already be running (scripts/server.sh on the server VM).
# fio uses the raw block device with no filesystem, so several clients can share one disk.
# fio results are saved as JSON in fio_results/ in the project folder.
# With TRACE=1 (see config.sh), the bridge records a request trace in TRACE_DIR, and fio also
# writes a per-I/O latency log next to its JSON.
# Building (the default and prepare) needs TRANSPORT and ENCODING (see config.sh), the same as the
# server's: e.g. TRANSPORT=tcp2 ENCODING=length scripts/client.sh. A tcp2 bridge facing another kind
# of server stops with an error at startup.
set -euo pipefail

cd "$(dirname "$0")"
source ./config.sh
scripts_dir="$PWD"
cd ..
project_dir="$PWD"

bridge_pid_file=/run/rcp_nbd_bridge.pid
bridge_log="$project_dir/nbd_bridge.log"

bridge_running() {
	[[ -f "$bridge_pid_file" ]] && kill -0 "$(cat "$bridge_pid_file")" 2>/dev/null
}

# Build and start the bridge (it listens for nbd-client), without attaching.
start_bridge() {
	transport_settings
	cleanup
	echo "building the bridge with TRANSPORT=$TRANSPORT ENCODING=$ENCODING"
	cargo build --release "${CARGO_FEATURES[@]}"
	modprobe nbd

	# setsid + nohup keep the bridge running after the ssh session that started it closes.
	local args=(nbd "$SERVER_IP" "$SERVER_PORT" "$NBD_PORT")
	if [[ "$TRACE" == 1 ]]; then
		args+=(--trace "$TRACE_DIR/rcp_bridge_$(hostname)_$(date +%Y%m%d-%H%M%S).bin")
		if [[ "$SIZES" == 1 ]]; then
			args+=(--sizes)
		fi
	fi
	echo "starting the bridge to $SERVER_IP:$SERVER_PORT (log: $bridge_log)"
	setsid nohup ./target/release/rcp_implementation "${args[@]}" \
		> "$bridge_log" 2>&1 < /dev/null &
	echo $! > "$bridge_pid_file"

	# Wait for its listening socket. (Probing it with a connection would use up the bridge's
	# one-at-a-time slot, so check the socket table instead.)
	for _ in $(seq 50); do
		if ! bridge_running; then
			echo "the bridge exited early:" >&2
			cat "$bridge_log" >&2
			exit 1
		fi
		if ss -ltnH "sport = :$NBD_PORT" | grep -q .; then
			break
		fi
		sleep 0.1
	done
}

attach() {
	nbd-client -b 4096 localhost "$NBD_PORT" "$NBD_DEV"
}

prepare() {
	start_bridge
	attach
	echo "attached $NBD_DEV: $(blockdev --getsize64 "$NBD_DEV") bytes"
}

# ---- verify: the NBD deliverables ----
#   1. nbd-client attaches without error, and blockdev --getsize64 reports the size the bridge
#      advertises (read from its log, so it's what the server side really sent)
#   2. a pattern written with dd reads back identically with dd and with hexdump, at the start of
#      the disk, its middle, and its last MiB (ending exactly at the advertised size)
#   3. nbd-client -d detaches cleanly, and attaching again works, with the pattern still there
# Writes use direct I/O and fsync, so they go through NBD, the bridge and the RPC to the server
# (and send a flush), not into this VM's page cache; dd reads use direct I/O too, and hexdump reads
# after the cache is dropped, so what comes back comes from the server.
# The pattern: 16-byte lines "RCP-NBD xxxxxxxx", xxxxxxxx being the line's own offset on the disk / 16,
# so a block landing in the wrong place shows. Every client writes the same bytes at an offset, so
# two clients verifying at once can't spoil each other's check.
# Overwrites those 3 MiB of the disk. Ends by detaching and stopping the bridge.
verify() {
	mkdir -p "$project_dir/fio_results"
	local out="$project_dir/fio_results/nbd_verify_${RUN_TAG:-$(date +%Y%m%d-%H%M%S)}_$(hostname).txt"
	exec > >(tee "$out") 2>&1
	trap cleanup EXIT
	echo "NBD check on $(hostname), $(date '+%F %T'): server $SERVER_IP:$SERVER_PORT," \
		"TRANSPORT=$TRANSPORT ENCODING=$ENCODING"
	start_bridge
	local tmp mib=$((1024 * 1024)) failed=0 step1=0 step2=0
	tmp="$(mktemp -d)"

	# What the bridge advertises, from its log line "NBD bridge: <N> MiB disk on ...", written just
	# after it starts listening.
	local advertised="" _
	for _ in $(seq 50); do
		advertised="$(sed -n 's/^NBD bridge: \([0-9]*\) MiB disk.*/\1/p' "$bridge_log" | head -n 1)"
		[[ -n "$advertised" ]] && break
		sleep 0.1
	done
	if [[ -z "$advertised" ]]; then
		echo "!! no 'NBD bridge: <N> MiB disk' line in $bridge_log"
		exit 1
	fi
	advertised=$((advertised * mib))
	local regions=(0 $((advertised / mib / 2)) $((advertised / mib - 1)))  # in MiB

	echo
	echo "== 1. attach, and the size"
	local size
	if attach; then
		size="$(blockdev --getsize64 "$NBD_DEV")"
		echo "nbd-client -b 4096 localhost $NBD_PORT $NBD_DEV: exited 0"
		echo "blockdev --getsize64 $NBD_DEV: $size bytes; the bridge advertises $advertised bytes"
		if [[ "$size" == "$advertised" ]]; then
			echo "1. PASS"
		else
			echo "1. FAIL: the sizes differ"
			step1=1
		fi
	else
		echo "1. FAIL: nbd-client could not attach"
		exit 1
	fi

	echo
	echo "== 2. a pattern written with dd, read back with dd and hexdump"
	local r
	for r in "${regions[@]}"; do
		python3 -c "import sys
first = $r * $mib // 16
sys.stdout.buffer.write(b''.join(b'RCP-NBD %08x' % (first + i) for i in range($mib // 16)))" \
			> "$tmp/pattern_$r"
		dd if="$tmp/pattern_$r" of="$NBD_DEV" bs=1M seek="$r" count=1 oflag=direct conv=fsync,notrunc status=none
		dd if="$NBD_DEV" of="$tmp/dd_$r" bs=1M skip="$r" count=1 iflag=direct status=none
		blockdev --flushbufs "$NBD_DEV"  # drop the page cache, so hexdump reads from the server
		# hexdump the pattern, dd's copy, and the disk itself, as bytes only (no offset column:
		# the disk's lines are numbered from where the region starts, the files' from 0).
		local bytes=(-v -e '16/1 "%02x " "\n"')
		hexdump "${bytes[@]}" "$tmp/pattern_$r" > "$tmp/pattern_$r.hex"
		hexdump "${bytes[@]}" "$tmp/dd_$r" > "$tmp/dd_$r.hex"
		hexdump "${bytes[@]}" -s $((r * mib)) -n "$mib" "$NBD_DEV" > "$tmp/dev_$r.hex"
		local where="at $r MiB (bytes $((r * mib)) to $(((r + 1) * mib)))" ok=1
		cmp -s "$tmp/pattern_$r" "$tmp/dd_$r" || { echo "$where: dd read back DIFFERENT bytes"; ok=0; }
		cmp -s "$tmp/pattern_$r.hex" "$tmp/dev_$r.hex" || { echo "$where: hexdump of the disk DIFFERS"; ok=0; }
		cmp -s "$tmp/pattern_$r.hex" "$tmp/dd_$r.hex" || ok=0
		if (( ok )); then
			echo "$where: dd read back identical; hexdump of the disk identical"
		else
			{ diff "$tmp/pattern_$r.hex" "$tmp/dev_$r.hex" || true; } | head -n 6 | sed 's/^/    /'
			step2=1
		fi
		# The evidence: the region's first lines, as hexdump shows them on the disk.
		hexdump -C -s $((r * mib)) -n 32 "$NBD_DEV" | head -n 2 | sed 's/^/    /'
	done
	if (( step2 == 0 )); then echo "2. PASS"; else echo "2. FAIL"; fi

	echo
	echo "== 3. detach, then attach again"
	local step3=0
	if nbd-client -d "$NBD_DEV"; then
		echo "nbd-client -d $NBD_DEV: exited 0"
	else
		echo "nbd-client -d $NBD_DEV: FAILED"
		step3=1
	fi
	local _ free=0
	for _ in $(seq 50); do
		if ! nbd-client -c "$NBD_DEV" > /dev/null 2>&1; then free=1; break; fi
		sleep 0.1
	done
	if (( free )); then echo "nbd-client -c $NBD_DEV: not connected (detached)"; else echo "$NBD_DEV is still attached"; step3=1; fi
	if attach; then
		size="$(blockdev --getsize64 "$NBD_DEV")"
		echo "attached again: nbd-client exited 0, $size bytes"
		[[ "$size" == "$advertised" ]] || { echo "the size differs from $advertised"; step3=1; }
		for r in "${regions[@]}"; do
			dd if="$NBD_DEV" of="$tmp/again_$r" bs=1M skip="$r" count=1 iflag=direct status=none
			if cmp -s "$tmp/pattern_$r" "$tmp/again_$r"; then
				echo "pattern at $r MiB still there after attaching again (stored on the server)"
			else
				echo "pattern at $r MiB DIFFERS after attaching again"
				step3=1
			fi
		done
	else
		echo "attaching again FAILED"
		step3=1
	fi
	if (( step3 == 0 )); then echo "3. PASS"; else echo "3. FAIL"; fi
	failed=$(( step1 || step2 || step3 ))

	rm -rf "$tmp"
	echo
	if (( failed == 0 )); then echo "NBD check: PASS (evidence saved in $out)"; else echo "NBD check: FAIL (see $out)"; fi
	return "$failed"
}

run_fio() {
	if ! nbd-client -c "$NBD_DEV" > /dev/null; then
		echo "$NBD_DEV is not attached; run '$0 prepare' first" >&2
		exit 1
	fi
	mkdir -p "$project_dir/fio_results"
	local tag="${RUN_TAG:-$(date +%Y%m%d-%H%M%S)}"
	local out="$project_dir/fio_results/${tag}_$(hostname).json"

	# Options added to a copy of the job file's [global] section:
	# - with tracing, fio also logs every I/O: completion time (Unix ms), latency (ns), read/write,
	#   size and offset, in fio_results/<tag>_<host>_lat.<job>.log;
	# - with FIO_NORANDOMMAP=1, norandommap=1 (see config.sh).
	local extra=()
	if [[ "$TRACE" == 1 ]]; then
		extra+=("write_lat_log=$project_dir/fio_results/${tag}_$(hostname)" log_avg_msec=0 log_offset=1 log_unix_epoch=1)
	fi
	if [[ "$FIO_NORANDOMMAP" == 1 ]]; then
		extra+=(norandommap=1)
	fi
	local job="$scripts_dir/nbd.fio"
	if (( ${#extra[@]} )); then
		job="$(mktemp --suffix=.fio)"
		local lines
		lines="$(printf '%s\\n' "${extra[@]}")"
		sed "/^\[global\]/a ${lines%\\n}" "$scripts_dir/nbd.fio" > "$job"
	fi

	local note="" jobs="4 jobs" only=()
	[[ "$FIO_NORANDOMMAP" == 1 ]] && note=", norandommap"
	# FIO_JOB (see config.sh): run only that job of nbd.fio.
	if [[ -n "$FIO_JOB" ]]; then
		jobs="the $FIO_JOB job"
		only=(--section="$FIO_JOB")
	fi
	echo "running fio on $NBD_DEV: $jobs x ${FIO_RUNTIME}s, queue depth $FIO_IODEPTH$note"
	NBD_DEV="$NBD_DEV" FIO_RUNTIME="$FIO_RUNTIME" FIO_IODEPTH="$FIO_IODEPTH" \
		fio --output-format=json --output="$out" "${only[@]}" "$job"
	[[ "$job" != "$scripts_dir/nbd.fio" ]] && rm -f "$job"
	echo "fio results: $out"
	python3 "$scripts_dir/fio_summary.py" "$out"
}

cleanup() {
	if nbd-client -c "$NBD_DEV" > /dev/null 2>&1; then
		nbd-client -d "$NBD_DEV" || true
		echo "detached $NBD_DEV"
	fi
	if bridge_running; then
		kill "$(cat "$bridge_pid_file")" || true
		echo "stopped the bridge"
	fi
	rm -f "$bridge_pid_file"
}

case "${1:-all}" in
	prepare) prepare ;;
	fio) run_fio ;;
	cleanup) cleanup ;;
	verify) verify ;;
	all)
		trap cleanup EXIT
		prepare
		run_fio
		;;
	*)
		echo "usage: $0 [all|prepare|fio|cleanup|verify]" >&2
		exit 1
		;;
esac
