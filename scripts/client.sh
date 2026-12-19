#!/usr/bin/env bash
# Run on a client VM as root, after `git pull`:
#   scripts/client.sh            build, start the bridge, attach /dev/nbd0, run fio, then detach
#   scripts/client.sh prepare    build, start the bridge and attach /dev/nbd0
#   scripts/client.sh fio        run the fio jobs against /dev/nbd0 (it must be attached)
#   scripts/client.sh cleanup    detach /dev/nbd0 and stop the bridge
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

prepare() {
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

	nbd-client -b 4096 localhost "$NBD_PORT" "$NBD_DEV"
	echo "attached $NBD_DEV: $(blockdev --getsize64 "$NBD_DEV") bytes"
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
	all)
		trap cleanup EXIT
		prepare
		run_fio
		;;
	*)
		echo "usage: $0 [all|prepare|fio|cleanup]" >&2
		exit 1
		;;
esac
