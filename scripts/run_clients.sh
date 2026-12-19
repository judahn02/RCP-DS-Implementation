#!/usr/bin/env bash
# Run from your own machine to test every client VM at once (CLIENT_IPS in config.sh).
# Start the server first: ssh root@<server> and run scripts/server.sh there.
# Attaching builds the bridges, so it needs TRANSPORT and ENCODING (see config.sh), the same as the
# server's: e.g. TRANSPORT=tcp2 ENCODING=length STORAGE=file scripts/server.sh there, and
# TRANSPORT=tcp2 ENCODING=length scripts/run_clients.sh here.
#
#   scripts/run_clients.sh          attach, run fio, then detach (also on Ctrl-C or failure)
#   scripts/run_clients.sh attach   git pull, build, restart the bridge and (re)attach /dev/nbd0
#   scripts/run_clients.sh fio      run fio on the clients that are already attached
#   scripts/run_clients.sh detach   detach /dev/nbd0 and stop the bridges
#
# For update/test cycles, attach once and run `fio` as often as you like. Restarting the
# server in between is fine while fio isn't running. Run `attach` again after changing the
# bridge (it detaches first). Each step runs on all clients in parallel; fio starts on every
# client at the same time. The fio JSON files are copied to fio_results/<run tag>/ here and summarized.
set -uo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

tag="$(date +%Y%m%d-%H%M%S)"
local_dir="fio_results/$tag"
mkdir -p "$local_dir"
read -ra clients <<< "$CLIENT_IPS"

remote() { # remote <ip> <command>: prefix each output line with the ip, and keep a log
	local ip="$1"
	shift
	ssh -n -o BatchMode=yes -o ConnectTimeout=10 "$SSH_USER@$ip" "$@" 2>&1 \
		| tee -a "$local_dir/$ip.log" | sed -u "s/^/[$ip] /"
	return "${PIPESTATUS[0]}"
}

on_all() { # on_all <command>: run it on every client in parallel; fail if any of them fails
	local pids=() failed=0
	for ip in "${clients[@]}"; do
		remote "$ip" "$1" &
		pids+=($!)
	done
	for i in "${!pids[@]}"; do
		if ! wait "${pids[$i]}"; then
			echo "!! failed on ${clients[$i]}" >&2
			failed=1
		fi
	done
	return "$failed"
}

detach_all() {
	echo "== detaching and stopping the bridges"
	on_all "$REMOTE_DIR/scripts/client.sh cleanup"
}

attach_all() {
	transport_settings
	echo "== pull, build and attach"
	if ! on_all "cd $REMOTE_DIR && git pull --ff-only && TRACE=$TRACE TRANSPORT=$TRANSPORT ENCODING=$ENCODING scripts/client.sh prepare"; then
		echo "== not every client is ready" >&2
		return 1
	fi
}

fio_all() {
	echo "== fio on all clients (run $tag)"
	on_all "RUN_TAG=$tag TRACE=$TRACE FIO_NORANDOMMAP=$FIO_NORANDOMMAP $REMOTE_DIR/scripts/client.sh fio"
	local fio_status=$?

	echo "== copying results to $local_dir"
	for ip in "${clients[@]}"; do
		# The JSON results, plus fio's per-I/O logs when tracing.
		scp -q -o BatchMode=yes "$SSH_USER@$ip:$REMOTE_DIR/fio_results/${tag}_*" "$local_dir/" \
			|| echo "!! no results from $ip" >&2
	done
	shopt -s nullglob
	local results=("$local_dir"/*.json)
	if (( ${#results[@]} > 0 )); then
		python3 scripts/fio_summary.py "${results[@]}"
	fi
	return "$fio_status"
}

echo "== server $SERVER_IP:$SERVER_PORT, clients ${clients[*]}"
case "${1:-all}" in
	attach) attach_all ;;
	fio) fio_all ;;
	detach) detach_all ;;
	all)
		trap 'detach_all || true' EXIT
		attach_all || exit 1
		fio_all
		;;
	*)
		echo "usage: $0 [all|attach|fio|detach]" >&2
		exit 1
		;;
esac
