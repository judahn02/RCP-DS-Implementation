#!/usr/bin/env bash
# Run from your own machine: Part 3's benchmark sweep on the first client VM, through the jump host
# (JUMP_HOST and SSH_KEY in config.sh).
#
#   scripts/run_sweep.sh TAG tcp|udp|tcp2 length|escape memory|file raw|fs [bs] [qd] [mix] [flush]
#
#   SWEEP_RUNTIME=20 scripts/run_sweep.sh sweep1 tcp length file raw
#   SWEEP_RUNTIME=20 scripts/run_sweep.sh sweep1 tcp length file fs
#
# TAG, the transport, the wire format, the storage and the mode are required, in any order:
#   raw   benchmark /dev/nbd0 itself. Run it first: fs wipes the disk.
#   fs    mkfs.ext4, mount, check the filesystem with a source tree (copy in, unmount, mount again,
#         compare checksums), then benchmark a file on the mount. Needs a raw sweep with the same
#         TAG and settings first, so the two can be compared.
# The sweeps to run (all four if none are named): bs (block size), qd (queue depth), mix (read %),
# flush (fdatasync every N writes); see sweep_client.sh for the points. SWEEP_RUNTIME (seconds per
# point, default 20, plus 2 s warm-up) and SWEEP_SIZE (default 128M) can be set in front.
# All four sweeps take about 21 x (SWEEP_RUNTIME + 3) s, plus building and, for fs, the check.
# Steps:
#   1. server: git pull, build, start the server (no tracing) in the background
#   2. client: git pull, then scripts/sweep_client.sh, which starts the bridge, attaches, (fs: mkfs,
#      mount, check), runs the points, then unmounts, detaches and stops the bridge
#   3. stop the server
#   4. copy the results to sweeps/TAG/MODE/ and draw the report (scripts/sweep_report.py) in
#      sweeps/TAG/report/
# The server must not already be running; the client must have nothing attached.
# Ctrl-C (or a failure) unmounts and detaches the client and stops the server before exiting.
set -uo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

usage="usage: $0 TAG tcp|udp|tcp2 length|escape memory|file raw|fs [bs] [qd] [mix] [flush]"
tag="" TRANSPORT="" ENCODING="" STORAGE="" mode="" sweeps=()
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
		raw | fs) set_once mode "$arg" ;;
		bs | qd | mix | flush) sweeps+=("$arg") ;;
		-*) echo "$usage" >&2; exit 1 ;;
		*) set_once tag "$arg" ;;
	esac
done
missing=()
[[ -n "$tag" ]] || missing+=(TAG)
[[ -n "$TRANSPORT" ]] || missing+=("tcp|udp|tcp2")
[[ -n "$ENCODING" ]] || missing+=("length|escape")
[[ -n "$STORAGE" ]] || missing+=("memory|file")
[[ -n "$mode" ]] || missing+=("raw|fs")
if ((${#missing[@]})); then
	echo "$usage  (missing: ${missing[*]})" >&2
	exit 1
fi
dest="sweeps/$tag/$mode"
if [[ -e "$dest" ]]; then
	echo "$dest already exists: pick another TAG, or the other mode" >&2
	exit 1
fi
settings="transport=$TRANSPORT encoding=$ENCODING storage=$STORAGE"
if [[ "$mode" == fs ]]; then
	if [[ ! -f "sweeps/$tag/run.txt" || ! -d "sweeps/$tag/raw" ]]; then
		echo "no raw sweep for '$tag' yet: run '$0 $tag $TRANSPORT $ENCODING $STORAGE raw' first (fs wipes the disk)" >&2
		exit 1
	fi
	if [[ "$(cat "sweeps/$tag/run.txt")" != "$settings" ]]; then
		echo "the raw sweep for '$tag' used $(cat "sweeps/$tag/run.txt"), not $settings: use the same settings" >&2
		exit 1
	fi
fi
transport_settings
storage_settings
read -ra clients <<< "$CLIENT_IPS"
client="${clients[0]}"
source scripts/vm_lib.sh
runtime="${SWEEP_RUNTIME:-20}"
size="${SWEEP_SIZE:-128M}"

started=0
abort() {
	trap - EXIT INT TERM
	echo "!! stopping: unmounting and detaching the client, stopping the server" >&2
	on "$client" "mountpoint -q /mnt/rcp_nbd && umount /mnt/rcp_nbd; cd $REMOTE_DIR && scripts/client.sh cleanup"
	[[ "$started" == 1 ]] && stop_server
	exit 1
}

names="${sweeps[*]:-bs qd mix flush}"
step "sweep '$tag' ($mode) over $TRANSPORT ($ENCODING, $STORAGE storage): server $SERVER_IP, client $client;" \
	"sweeps: $names; ${runtime}s per point"
if server_busy; then
	echo "!! something is already listening on $SERVER_IP:$SERVER_PORT. Stop the server first; on the" >&2
	echo "!! server VM: pkill -TERM -f 'target/release/rcp_implementation server'" >&2
	exit 1
fi
trap abort EXIT INT TERM

step "1. starting the server"
started=1
start_server 0 || exit 1

step "2. client: pull, then scripts/sweep_client.sh $mode $names"
on "$client" "cd $REMOTE_DIR && git pull --ff-only" || exit 1
on "$client" "cd $REMOTE_DIR && RUN_TAG=$tag TRANSPORT=$TRANSPORT ENCODING=$ENCODING SWEEP_RUNTIME=$runtime \
	SWEEP_SIZE=$size scripts/sweep_client.sh $mode ${sweeps[*]:-}"
sweep_status=$?

step "3. stopping the server"
stop_server
started=0
trap - EXIT INT TERM

step "4. copying the results to $dest/"
mkdir -p "$dest"
[[ -f "sweeps/$tag/run.txt" ]] || echo "$settings" > "sweeps/$tag/run.txt"
if ! scp -q -r "${opts[@]}" "$SSH_USER@$client:$REMOTE_DIR/fio_results/sweep_$tag/$mode/." "$dest/"; then
	echo "!! could not copy the results from $client" >&2
	sweep_status=1
fi
ls "$dest"
python=python3
[[ -x "$HOME/.venvs/rcp/bin/python" ]] && python="$HOME/.venvs/rcp/bin/python"
"$python" scripts/sweep_report.py "sweeps/$tag" || sweep_status=1
exit "$sweep_status"
