#!/usr/bin/env bash
# Run from your own machine: checks the NBD deliverables on the first client VM, through the jump
# host (JUMP_HOST and SSH_KEY in config.sh).
#
#   scripts/run_nbd_check.sh TAG tcp|udp|tcp2 length|escape memory|file
#
#   scripts/run_nbd_check.sh nbd1 tcp length file
#
# All four are required, in any order (as for run_traced_test.sh). TAG names the check: its evidence
# goes to nbd_check/TAG/, and a tag that's already there is refused. Steps:
#   1. server: git pull, build, start the server (no tracing) in the background
#   2. client: git pull, then scripts/client.sh verify, which builds and starts the bridge and checks:
#        1. nbd-client attaches without error, and blockdev --getsize64 reports the size the
#           bridge advertises
#        2. a pattern written with dd reads back identically with dd and hexdump
#        3. nbd-client -d detaches cleanly, and attaching again works (the pattern is still there)
#      then detaches and stops the bridge
#   3. stop the server
#   4. copy the evidence (the verify output) to nbd_check/TAG/
# The server must not already be running; the client must have nothing attached.
# Ctrl-C (or a failure) detaches the client and stops the server before exiting.
set -uo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

usage="usage: $0 TAG tcp|udp|tcp2 length|escape memory|file"
tag="" TRANSPORT="" ENCODING="" STORAGE=""
set_once() { # set_once <variable> <value>: refuses a second value for the same setting
	if [[ -n "${!1}" ]]; then
		echo "$usage  (got both '${!1}' and '$2')" >&2
		exit 1
	fi
	printf -v "$1" '%s' "$2"
}
for arg in "$@"; do
	case "$arg" in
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
if [[ -e "nbd_check/$tag" ]]; then
	echo "the tag '$tag' is already used (nbd_check/$tag): pick another" >&2
	exit 1
fi
transport_settings
storage_settings
read -ra clients <<< "$CLIENT_IPS"
client="${clients[0]}"
source scripts/vm_lib.sh

started=0
abort() {
	trap - EXIT INT TERM
	echo "!! stopping: detaching the client and stopping the server" >&2
	on "$client" "cd $REMOTE_DIR && scripts/client.sh cleanup"
	[[ "$started" == 1 ]] && stop_server
	exit 1
}

step "NBD check '$tag' over $TRANSPORT ($ENCODING, $STORAGE storage): server $SERVER_IP, client $client"
if server_busy; then
	echo "!! something is already listening on $SERVER_IP:$SERVER_PORT. Stop the server first; on the" >&2
	echo "!! server VM: pkill -TERM -f 'target/release/rcp_implementation server'" >&2
	exit 1
fi
trap abort EXIT INT TERM

step "1. starting the server"
started=1
start_server 0 || exit 1

step "2. client: pull, then scripts/client.sh verify"
on "$client" "cd $REMOTE_DIR && git pull --ff-only" || exit 1
on "$client" "cd $REMOTE_DIR && RUN_TAG=$tag TRANSPORT=$TRANSPORT ENCODING=$ENCODING scripts/client.sh verify"
verify_status=$?

step "3. stopping the server"
stop_server
started=0
trap - EXIT INT TERM

step "4. copying the evidence to nbd_check/$tag/"
mkdir -p "nbd_check/$tag"
if ! scp -q "${opts[@]}" "$SSH_USER@$client:$REMOTE_DIR/fio_results/nbd_verify_${tag}_*.txt" "nbd_check/$tag/"; then
	echo "!! could not copy the evidence from $client" >&2
	verify_status=1
fi
ls -l "nbd_check/$tag"
if [[ "$verify_status" == 0 ]]; then
	echo "== NBD check '$tag': PASS"
else
	echo "== NBD check '$tag': FAIL"
fi
exit "$verify_status"
