#!/usr/bin/env bash
# Run from your own machine to test every client VM at once (CLIENT_IPS in config.sh).
# Start the server first: ssh root@<server> and run scripts/server.sh there.
#
#   scripts/run_clients.sh
#
# Steps, each on all clients in parallel:
#   1. git pull, build, start the bridge and attach /dev/nbd0
#   2. run fio on every client at the same time (only after all of them are attached)
#   3. detach and stop the bridges (also on Ctrl-C or failure)
# Then the fio JSON files are copied to fio_results/<run tag>/ here and summarized.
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

cleanup_all() {
	echo "== detaching and stopping the bridges"
	on_all "$REMOTE_DIR/scripts/client.sh cleanup" || true
}
trap cleanup_all EXIT

echo "== run $tag: server $SERVER_IP:$SERVER_PORT, clients ${clients[*]}"
echo "== pull, build and attach"
if ! on_all "cd $REMOTE_DIR && git pull --ff-only && scripts/client.sh prepare"; then
	echo "== not every client is ready; stopping before fio" >&2
	exit 1
fi

echo "== fio on all clients"
on_all "RUN_TAG=$tag $REMOTE_DIR/scripts/client.sh fio"
fio_status=$?

echo "== copying results to $local_dir"
for ip in "${clients[@]}"; do
	scp -q -o BatchMode=yes "$SSH_USER@$ip:$REMOTE_DIR/fio_results/${tag}_*.json" "$local_dir/" \
		|| echo "!! no results from $ip" >&2
done
shopt -s nullglob
results=("$local_dir"/*.json)
if (( ${#results[@]} > 0 )); then
	python3 scripts/fio_summary.py "${results[@]}"
fi
exit "$fio_status"
