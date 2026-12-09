#!/usr/bin/env bash
# Run from your own machine after a traced run: copies the trace files (TRACE_DIR/rcp_*.bin) from
# the server and every client into traces/<time>/<vm ip>/, then lists them. It also saves each
# VM's `chronyc tracking` and `chronyc sourcestats` there, which trace_report.py reads for the
# clock error bounds. That is a snapshot taken now, so collect soon after the run.
#
#   scripts/collect_traces.sh
#
# The server writes its trace every second, so wait a second after the run before collecting.
# The bridge's trace is complete once its disk is detached (scripts/run_clients.sh detach);
# collected while attached, it has everything up to the last second.
# The files stay on the VMs (in RAM, so a reboot clears them).
# fio's per-I/O logs come back with the fio results (fio_results/<run>/).
# Then analyse with: python3 scripts/trace_report.py --help
set -uo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

dest="traces/$(date +%Y%m%d-%H%M%S)"
read -ra clients <<< "$CLIENT_IPS"
status=0
for ip in "$SERVER_IP" "${clients[@]}"; do
	mkdir -p "$dest/$ip"
	if ! scp -q -o BatchMode=yes -o ConnectTimeout=10 "$SSH_USER@$ip:$TRACE_DIR/rcp_*.bin" "$dest/$ip/"; then
		echo "!! no trace files from $ip" >&2
		status=1
	fi
	for what in tracking sourcestats; do
		if ! ssh -o BatchMode=yes -o ConnectTimeout=10 "$SSH_USER@$ip" "chronyc $what" > "$dest/$ip/chrony_$what.txt"; then
			echo "!! no chronyc $what from $ip (is chrony installed?)" >&2
			rm -f "$dest/$ip/chrony_$what.txt"
			status=1
		fi
	done
done
ls -l "$dest"/*/
exit "$status"
