# Settings shared by every script in scripts/. Edit these to match your VMs.
# Any of them can also be overridden from the environment, e.g. SERVER_PORT=9000 scripts/server.sh

SERVER_IP="${SERVER_IP:-192.168.2.30}"
CLIENT_IPS="${CLIENT_IPS:-192.168.2.31 192.168.2.32}"
SSH_USER="${SSH_USER:-root}"

SERVER_PORT="${SERVER_PORT:-8080}"   # the RPC server's port
NBD_PORT="${NBD_PORT:-10809}"        # the bridge listens on 127.0.0.1:NBD_PORT on each client
NBD_DEV="${NBD_DEV:-/dev/nbd0}"

# The RPC transport between the bridges and the server: tcp, udp (udp_design.md) or tcp2
# (tcp2_design.md: one TCP connection per bridge, kept open). The server and every client must use
# the same one, since server.sh and client.sh build with it:
#   TRANSPORT=tcp2 scripts/server.sh                on the server VM
#   TRANSPORT=tcp2 scripts/run_clients.sh           from here (or scripts/run_traced_test.sh tcp2)
# With udp the server's workers also use UDP ports SERVER_PORT+1 to SERVER_PORT+32.
TRANSPORT="${TRANSPORT:-tcp}"
# The wire format the parameters are packed in (src/stubs.rs): length (each value a type byte and a
# 4-byte length, then its data) or escape (the first format, with J as an escape byte). Like
# TRANSPORT, the server and every client must use the same one:
#   ENCODING=escape TRANSPORT=tcp2 scripts/server.sh, and the same on run_clients.sh
#   (or scripts/run_traced_test.sh tcp2 escape)
ENCODING="${ENCODING:-length}"
# Sets CARGO_FEATURES (the cargo build flags), LISTENING (an ss command that lists the server's
# listening sockets) and OTHER_LISTENING (the same for the other protocol, TCP or UDP) from
# TRANSPORT and ENCODING. Call it again after changing either.
transport_settings() {
	local features=()
	case "$TRANSPORT" in
		tcp) LISTENING="ss -ltnH"; OTHER_LISTENING="ss -lunH" ;;
		udp) features+=(udp); LISTENING="ss -lunH"; OTHER_LISTENING="ss -ltnH" ;;
		tcp2) features+=(tcp2); LISTENING="ss -ltnH"; OTHER_LISTENING="ss -lunH" ;;
		*) echo "TRANSPORT must be tcp, udp or tcp2, not '$TRANSPORT'" >&2; exit 1 ;;
	esac
	case "$ENCODING" in
		length) ;;
		escape) features+=(escape) ;;
		*) echo "ENCODING must be length or escape, not '$ENCODING'" >&2; exit 1 ;;
	esac
	CARGO_FEATURES=()
	if ((${#features[@]})); then
		CARGO_FEATURES=(--features "$(IFS=,; echo "${features[*]}")")
	fi
}
transport_settings

# Where the project lives on each VM, and where vm_setup.sh clones it from.
REMOTE_DIR="${REMOTE_DIR:-/root/RCP-DS-Implementation}"
REPO_URL="${REPO_URL:-https://github.com/judahn02/RCP-DS-Implementation.git}"

# fio: seconds per job (there are 3 jobs, so a full run takes about 3x this) and queue depth.
FIO_RUNTIME="${FIO_RUNTIME:-30}"
FIO_IODEPTH="${FIO_IODEPTH:-16}"
# FIO_NORANDOMMAP=1 adds norandommap=1 to the fio jobs. By default fio's random map makes each pass
# touch every block once, and it shortens an I/O that would overlap blocks already used, which
# skews the sizes small. With norandommap the sizes stay uniform (some blocks are hit twice a pass).
FIO_NORANDOMMAP="${FIO_NORANDOMMAP:-0}"

# Request timeline tracing (see testing.md). With TRACE=1, the server and the bridges record a
# trace file in TRACE_DIR, and fio logs every I/O. TRACE_DIR is in RAM, so trace writes never touch
# the disk. Copy the trace files here with scripts/collect_traces.sh.
# Turn it on per command (TRACE=1 scripts/server.sh, TRACE=1 scripts/run_clients.sh attach) or here.
TRACE="${TRACE:-0}"
TRACE_DIR="${TRACE_DIR:-/dev/shm}"

# Reaching the VMs through a jump host (used by scripts/fetch_trace.sh). SSH_KEY is used for both
# the jump host and the VM.
JUMP_HOST="${JUMP_HOST:-judah@theserver2}"
SSH_KEY="${SSH_KEY:-/home/judah/.ssh/Borrowed_Private_Keys/LapTop-HP-OG}"
