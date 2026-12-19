#!/usr/bin/env bash
# Run from your own machine: one complete traced test with the server and one client (or two, with
# two-clients), reached through the jump host (JUMP_HOST and SSH_KEY in config.sh).
#
#   scripts/run_traced_test.sh TAG tcp|udp|tcp2 length|escape memory|file [norandommap] [sizes] [two-clients]
#
#   FIO_RUNTIME=90 scripts/run_traced_test.sh traced9 tcp length file
#   FIO_RUNTIME=90 scripts/run_traced_test.sh tcp2-esc1 tcp2 escape memory norandommap
#   FIO_RUNTIME=90 scripts/run_traced_test.sh sizes1 tcp2 length memory norandommap sizes
#   FIO_RUNTIME=90 scripts/run_traced_test.sh both1 tcp length file norandommap two-clients
#
# All four are required, in any order; nothing is assumed:
#   TAG              names the run: its results go to traces/TAG/ and fio_results/TAG/. A tag
#                    that's already there is refused, so a run never overwrites another.
#   tcp|udp|tcp2     the transport the server and the bridge are built with
#   length|escape    the wire format they are built with (see src/stubs.rs)
#   memory|file      the server's storage (see src/shared_state.rs): memory is the first version,
#                    which keeps data.txt in memory and rewrites all of it on each flush; file reads
#                    and writes data.txt directly and syncs only what changed
#   norandommap      optional: adds norandommap=1 to the fio jobs, so the I/O sizes stay uniform
#                    from 4 KiB to 1 MiB (see FIO_NORANDOMMAP in config.sh)
#   sizes            optional: the bridge also counts the J bytes in each block, after B6 so no
#                    metric changes, and the report adds the message sizes in both wire formats
#                    (a table, also trace_wire_sizes.png). Every run records the sizes sent.
#   two-clients      optional: the first two client VMs in CLIENT_IPS both run fio's 50/50 job
#                    (randrw-50-50) against the server at the same time, each through its own
#                    bridge, over the same 256 MiB disk. Their writes may overlap; the server runs
#                    each request whole, so the later one wins. Only that job runs.
# FIO_RUNTIME (seconds per fio job, 4 jobs, or 1 with two-clients) and FIO_IODEPTH come from
# config.sh unless set.
# Steps:
#   1. clear old trace files (TRACE_DIR/rcp_*.bin) on the server and the client(s)
#   2. server: git pull, build, start the server with tracing in the background
#   3. client(s): git pull, build, start the bridge with tracing, attach the disk, run fio, detach.
#      With two clients each step runs on both at once, and fio starts on both at the same second.
#   4. stop the server with SIGTERM, which (like Ctrl-C) writes the end of its trace and saves its
#      data. Not SIGINT: a program started in the background by a script begins with SIGINT ignored.
#   5. copy the traces, chrony snapshots and fio results here (fetch_trace.sh)
#   6. print the report (trace_report.py) and save the plot in traces/TAG/
# The server must not already be running; the client must have nothing attached.
# Ctrl-C (or a failure) detaches the client and stops the server before exiting.
set -uo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

usage="usage: $0 TAG tcp|udp|tcp2 length|escape memory|file [norandommap] [sizes] [two-clients]"
# Only the arguments count, not TRANSPORT, ENCODING or STORAGE from the environment.
tag="" TRANSPORT="" ENCODING="" STORAGE="" two_clients=0
set_once() { # set_once <variable> <value>: refuses a second value for the same setting
	if [[ -n "${!1}" ]]; then
		echo "$usage  (got both '${!1}' and '$2')" >&2
		exit 1
	fi
	printf -v "$1" '%s' "$2"
}
for arg in "$@"; do
	case "$arg" in
		norandommap) FIO_NORANDOMMAP=1 ;;
		sizes) SIZES=1 ;;
		two-clients) two_clients=1 ;;
		tcp | udp | tcp2) set_once TRANSPORT "$arg" ;;
		length | escape) set_once ENCODING "$arg" ;;
		memory | file) set_once STORAGE "$arg" ;;
		-*) echo "$usage" >&2; exit 1 ;;
		*) set_once tag "$arg" ;;
	esac
done
missing=()
[[ -n "$tag" ]] || missing+=(TAG)
[[ -n "$TRANSPORT" ]] || missing+=("tcp|udp|tcp2")
[[ -n "$ENCODING" ]] || missing+=("length|escape")
[[ -n "$STORAGE" ]] || missing+=("memory|file")
if ((${#missing[@]})); then
	echo "$usage  (missing: ${missing[*]})" >&2
	exit 1
fi
if [[ -e "traces/$tag" || -e "fio_results/$tag" ]]; then
	echo "the tag '$tag' is already used (traces/$tag or fio_results/$tag): pick another" >&2
	exit 1
fi
transport_settings
storage_settings
read -ra clients <<< "$CLIENT_IPS"
if [[ "$two_clients" == 1 ]]; then
	if (( ${#clients[@]} < 2 )); then
		echo "two-clients needs two client VMs in CLIENT_IPS (config.sh), not '$CLIENT_IPS'" >&2
		exit 1
	fi
	run_on=("${clients[0]}" "${clients[1]}")
	FIO_JOB=randrw-50-50
	fio_jobs=1
else
	run_on=("${clients[0]}")
	FIO_JOB=""
	fio_jobs=4
fi
opts=(-i "$SSH_KEY" -o "ProxyCommand=ssh -i $SSH_KEY -W %h:%p $JUMP_HOST" -o ConnectTimeout=10
	-o ServerAliveInterval=15)
server_log="$REMOTE_DIR/rcp_server.log"
server_pid_file=/run/rcp_server.pid

on() {  # on IP COMMAND: run COMMAND on that VM, with its output prefixed by the VM's IP
	local ip="$1"
	shift
	ssh "${opts[@]}" "$SSH_USER@$ip" "$@" 2>&1 | sed -u "s/^/[$ip] /"
	return "${PIPESTATUS[0]}"
}

step() {
	echo "== [$(date +%T)] $*"
}

on_clients() {  # on_clients COMMAND: run COMMAND on every client of this run at once; fails if any does
	local pids=() ip failed=0
	for ip in "${run_on[@]}"; do
		on "$ip" "$1" &
		pids+=($!)
	done
	for i in "${!pids[@]}"; do
		if ! wait "${pids[$i]}"; then
			echo "!! failed on ${run_on[$i]}" >&2
			failed=1
		fi
	done
	return "$failed"
}

# The server's PID: from the PID file, or else found by its command line ([r] keeps pgrep from
# matching this command itself).
find_server="pid=\$(cat $server_pid_file 2>/dev/null)
	if [[ -z \$pid ]] || ! kill -0 \$pid 2>/dev/null; then pid=\$(pgrep -f '[r]cp_implementation server' | head -n 1); fi"

stop_server() {
	on "$SERVER_IP" "
		$find_server
		if [[ -n \$pid ]]; then
			echo \"sending SIGTERM to the server (PID \$pid) and waiting for it to save and exit\"
			kill -TERM \$pid
			for _ in \$(seq 100); do kill -0 \$pid 2>/dev/null || break; sleep 0.1; done
			kill -0 \$pid 2>/dev/null && echo '!! the server is still running after 10 s'
			tail -n 3 $server_log
		else
			echo 'the server is not running'
		fi
		rm -f $server_pid_file"
}

started=0
abort() {
	trap - EXIT INT TERM
	echo "!! stopping: detaching the client(s) and stopping the server" >&2
	on_clients "cd $REMOTE_DIR && scripts/client.sh cleanup"
	[[ "$started" == 1 ]] && stop_server
	exit 1
}
trap abort EXIT INT TERM

if [[ -e "traces/$tag" || -e "fio_results/$tag" ]]; then
	echo "!! traces/$tag or fio_results/$tag already exists; pick another TAG" >&2
	trap - EXIT
	exit 1
fi
fio_note=""
[[ "$FIO_NORANDOMMAP" == 1 ]] && fio_note=", norandommap"
[[ "$SIZES" == 1 ]] && fio_note+=", counting J bytes (sizes)"
if [[ "$two_clients" == 1 ]]; then
	who="clients ${run_on[*]} at the same time, fio ${FIO_RUNTIME}s x the $FIO_JOB job"
else
	who="client ${run_on[0]}, fio ${FIO_RUNTIME}s x 4 jobs"
fi
step "traced test '$tag' over $TRANSPORT ($ENCODING, $STORAGE storage): server $SERVER_IP, $who$fio_note"

step "1. clearing old trace files"
on "$SERVER_IP" "rm -f $TRACE_DIR/rcp_*.bin" || exit 1
on_clients "rm -f $TRACE_DIR/rcp_*.bin" || exit 1

step "2. starting the server"
if on "$SERVER_IP" "ss -ltnH 'sport = :$SERVER_PORT' | grep -q . || ss -lunH 'sport = :$SERVER_PORT' | grep -q ."; then
	echo "!! something is already listening on $SERVER_IP:$SERVER_PORT. Stop the server first; on the" >&2
	echo "!! server VM: pkill -TERM -f 'target/release/rcp_implementation server'" >&2
	trap - EXIT
	exit 1
fi
# setsid + nohup keep the server running after this ssh session closes. Only the server command is
# put in the background, with all its output in the log, so this ssh session can end right away.
# server.sh execs the server, so the saved PID is the server's own.
started=1
on "$SERVER_IP" "cd $REMOTE_DIR || exit 1
	TRACE=1 TRACE_DIR=$TRACE_DIR TRANSPORT=$TRANSPORT ENCODING=$ENCODING STORAGE=$STORAGE setsid nohup scripts/server.sh > $server_log 2>&1 < /dev/null &
	echo \$! > $server_pid_file
	echo \"started scripts/server.sh (PID \$!); it pulls, builds, then listens. Log: $server_log\"" || exit 1
# Wait for it to pull, build and listen, showing its log as it goes.
on "$SERVER_IP" "
	shown=0
	for i in \$(seq 600); do
		total=\$(wc -l < $server_log)
		if (( total > shown )); then
			sed -n \"\$((shown + 1)),\${total}p\" $server_log | sed 's/^/  server log: /'
			shown=\$total
		fi
		if ! kill -0 \$(cat $server_pid_file) 2>/dev/null; then
			echo '!! the server exited'; tail -n +\$((shown + 1)) $server_log; exit 1
		fi
		if $LISTENING 'sport = :$SERVER_PORT' | grep -q .; then
			sleep 0.2; sed -n \"\$((shown + 1)),\\\$p\" $server_log | sed 's/^/  server log: /'
			echo 'the server is listening on port $SERVER_PORT'; exit 0
		fi
		if $OTHER_LISTENING 'sport = :$SERVER_PORT' | grep -q .; then
			echo '!! the server is listening on port $SERVER_PORT, but not over $TRANSPORT: it was built'
			echo '!! for another transport. Check that the server VM has the latest scripts.'; exit 1
		fi
		(( i % 20 == 0 )) && echo \"  still waiting for the server (\$((i / 2)) s)\"
		sleep 0.5
	done
	echo '!! the server did not start listening in 5 minutes'; exit 1" || exit 1

step "3. client: pull, attach, fio, detach"
on_clients "cd $REMOTE_DIR && git pull --ff-only" || exit 1
step "3. client: build, start the bridge, attach the disk"
on_clients "cd $REMOTE_DIR && TRACE=1 SIZES=$SIZES TRANSPORT=$TRANSPORT ENCODING=$ENCODING scripts/client.sh prepare" || exit 1
# fio starts on every client at the same whole second, a few seconds from now: each VM waits for it
# by its own clock, and chrony keeps the VMs' clocks within a millisecond or so.
start_at=$(( $(date +%s) + 5 ))
step "3. client: fio, $fio_jobs job(s) x ${FIO_RUNTIME}s from $(date -d "@$start_at" +%T), should finish about $(date -d "@$((start_at + fio_jobs * FIO_RUNTIME + 5))" +%T)"
on_clients "cd $REMOTE_DIR && while (( \$(date +%s) < $start_at )); do sleep 0.01; done
	TRACE=1 RUN_TAG=$tag FIO_RUNTIME=$FIO_RUNTIME FIO_IODEPTH=$FIO_IODEPTH FIO_NORANDOMMAP=$FIO_NORANDOMMAP \
	FIO_JOB=$FIO_JOB scripts/client.sh fio" || exit 1
step "3. client: detach the disk and stop the bridge"
on_clients "cd $REMOTE_DIR && scripts/client.sh cleanup" || exit 1

step "4. stopping the server"
stop_server
started=0
trap - EXIT INT TERM

step "5. copying the results here"
status=0
for ip in "${run_on[@]}"; do
	scripts/fetch_trace.sh "$tag" "$ip" || status=1
done
scripts/fetch_trace.sh "$tag" "$SERVER_IP" || status=1

step "6. report"
python=python3
[[ -x "$HOME/.venvs/rcp/bin/python" ]] && python="$HOME/.venvs/rcp/bin/python"
"$python" scripts/trace_report.py "traces/$tag/" "fio_results/$tag/" || status=1
exit "$status"
