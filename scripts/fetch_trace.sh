#!/usr/bin/env bash
# Run from your own machine after a traced run, to copy one VM's results here through the jump
# host (JUMP_HOST and SSH_KEY in config.sh). For when run_clients.sh / collect_traces.sh can't
# reach the VMs directly.
#
#   scripts/fetch_trace.sh TAG [VM_IP]
#
# TAG is the RUN_TAG the client's fio run used (TRACE=1 RUN_TAG=TAG scripts/client.sh fio).
# VM_IP defaults to the first client in config.sh. From that VM it copies:
#   - its trace files (TRACE_DIR/rcp_*.bin)             -> traces/TAG/VM_IP/
#   - a chrony snapshot (chronyc tracking, sourcestats)  -> traces/TAG/VM_IP/
#   - for a client, fio's results for TAG (JSON + logs)  -> fio_results/TAG/
# Run it again with the server's IP to get the server's trace, then:
#   python3 scripts/trace_report.py traces/TAG/ fio_results/TAG/
# The chrony snapshot is taken now, so fetch soon after the run.
set -uo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

if [[ $# -lt 1 || $# -gt 2 ]]; then
	echo "usage: $0 TAG [VM_IP]" >&2
	exit 1
fi
tag="$1"
read -ra clients <<< "$CLIENT_IPS"
ip="${2:-${clients[0]}}"

opts=(-i "$SSH_KEY" -o "ProxyCommand=ssh -i $SSH_KEY -W %h:%p $JUMP_HOST" -o ConnectTimeout=10)
dest="traces/$tag/$ip"
mkdir -p "$dest"
status=0

echo "trace files from $ip"
if ! scp -q "${opts[@]}" "$SSH_USER@$ip:$TRACE_DIR/rcp_*.bin" "$dest/"; then
	echo "!! no trace files from $ip" >&2
	status=1
fi

echo "chrony snapshot from $ip"
for what in tracking sourcestats; do
	if ! ssh "${opts[@]}" "$SSH_USER@$ip" "chronyc $what" > "$dest/chrony_$what.txt"; then
		echo "!! no chronyc $what from $ip (is chrony installed?)" >&2
		rm -f "$dest/chrony_$what.txt"
		status=1
	fi
done

if [[ "$ip" != "$SERVER_IP" ]]; then
	echo "fio results for $tag from $ip"
	mkdir -p "fio_results/$tag"
	if ! scp -q "${opts[@]}" "$SSH_USER@$ip:$REMOTE_DIR/fio_results/${tag}_*" "fio_results/$tag/"; then
		echo "!! no fio results for $tag on $ip" >&2
		status=1
	fi
	ls -l "fio_results/$tag"
fi
ls -l "$dest"
exit "$status"
