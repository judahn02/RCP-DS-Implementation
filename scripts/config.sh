# Settings shared by every script in scripts/. Edit these to match your VMs.
# Any of them can also be overridden from the environment, e.g. SERVER_PORT=9000 scripts/server.sh

SERVER_IP="${SERVER_IP:-192.168.2.30}"
CLIENT_IPS="${CLIENT_IPS:-192.168.2.31 192.168.2.32}"
SSH_USER="${SSH_USER:-root}"

SERVER_PORT="${SERVER_PORT:-8080}"   # the RPC server's port
NBD_PORT="${NBD_PORT:-10809}"        # the bridge listens on 127.0.0.1:NBD_PORT on each client
NBD_DEV="${NBD_DEV:-/dev/nbd0}"

# What to build: there are no defaults, so every run says which it uses. The server and every
# client must be built the same way, since server.sh and client.sh build with these:
#   TRANSPORT  tcp, udp (udp_design.md) or tcp2 (tcp2_design.md: one TCP connection per bridge,
#              kept open). With udp the server's workers also use UDP ports SERVER_PORT+1 to +32.
#   ENCODING   length (each value a type byte and a 4-byte length, then its data) or escape (the
#              first format, with J as an escape byte); see src/stubs.rs.
#   STORAGE    the server only: memory (the first version: data.txt is kept in memory and each
#              flush rewrites the whole file) or file (reads and writes go straight to data.txt,
#              and a flush syncs only what changed); see src/shared_state.rs. The bridges don't
#              use it, so the clients don't need it.
# For example:
#   TRANSPORT=tcp2 ENCODING=length STORAGE=file scripts/server.sh   on the server VM
#   TRANSPORT=tcp2 ENCODING=length scripts/run_clients.sh          from here
#   scripts/run_traced_test.sh TAG tcp2 length file                from here (takes them as arguments)
TRANSPORT="${TRANSPORT:-}"
ENCODING="${ENCODING:-}"
STORAGE="${STORAGE:-}"
# Checks TRANSPORT and ENCODING, then sets CARGO_FEATURES (the cargo build flags), LISTENING (an ss
# command that lists the server's listening sockets) and OTHER_LISTENING (the same for the other
# protocol, TCP or UDP). The scripts that build call it; exits with a message if either is missing.
transport_settings() {
	local features=()
	case "$TRANSPORT" in
		tcp) LISTENING="ss -ltnH"; OTHER_LISTENING="ss -lunH" ;;
		udp) features+=(udp); LISTENING="ss -lunH"; OTHER_LISTENING="ss -ltnH" ;;
		tcp2) features+=(tcp2); LISTENING="ss -ltnH"; OTHER_LISTENING="ss -lunH" ;;
		"") echo "set TRANSPORT to tcp, udp or tcp2 (e.g. TRANSPORT=tcp2 ENCODING=length $0)" >&2; exit 1 ;;
		*) echo "TRANSPORT must be tcp, udp or tcp2, not '$TRANSPORT'" >&2; exit 1 ;;
	esac
	case "$ENCODING" in
		length) ;;
		escape) features+=(escape) ;;
		"") echo "set ENCODING to length or escape (e.g. TRANSPORT=$TRANSPORT ENCODING=length $0)" >&2; exit 1 ;;
		*) echo "ENCODING must be length or escape, not '$ENCODING'" >&2; exit 1 ;;
	esac
	FEATURE_LIST=("${features[@]}")
	set_cargo_features
}

# For the server's build, after transport_settings: checks STORAGE and adds its feature to
# CARGO_FEATURES. Exits with a message if it's missing.
storage_settings() {
	case "$STORAGE" in
		file) ;;
		memory) FEATURE_LIST+=(memory) ;;
		"") echo "set STORAGE to memory or file (e.g. TRANSPORT=$TRANSPORT ENCODING=$ENCODING STORAGE=file $0)" >&2; exit 1 ;;
		*) echo "STORAGE must be memory or file, not '$STORAGE'" >&2; exit 1 ;;
	esac
	set_cargo_features
}

# Sets CARGO_FEATURES (the cargo build flags) from FEATURE_LIST.
set_cargo_features() {
	CARGO_FEATURES=()
	if ((${#FEATURE_LIST[@]})); then
		CARGO_FEATURES=(--features "$(IFS=,; echo "${FEATURE_LIST[*]}")")
	fi
}

# Where the project lives on each VM, and where vm_setup.sh clones it from.
REMOTE_DIR="${REMOTE_DIR:-/root/RCP-DS-Implementation}"
REPO_URL="${REPO_URL:-https://github.com/judahn02/RCP-DS-Implementation.git}"

# fio: seconds per job (there are 4 jobs, so a full run takes about 4x this) and queue depth.
FIO_RUNTIME="${FIO_RUNTIME:-30}"
FIO_IODEPTH="${FIO_IODEPTH:-16}"
# FIO_NORANDOMMAP=1 adds norandommap=1 to the fio jobs. By default fio's random map makes each pass
# touch every block once, and it shortens an I/O that would overlap blocks already used, which
# skews the sizes small. With norandommap the sizes stay uniform (some blocks are hit twice a pass).
FIO_NORANDOMMAP="${FIO_NORANDOMMAP:-0}"
# FIO_JOB=<name> runs only that job of scripts/nbd.fio (e.g. randrw-50-50); empty runs all of them.
FIO_JOB="${FIO_JOB:-}"

# Request timeline tracing (see testing.md). With TRACE=1, the server and the bridges record a
# trace file in TRACE_DIR, and fio logs every I/O. TRACE_DIR is in RAM, so trace writes never touch
# the disk. Copy the trace files here with scripts/collect_traces.sh.
# Turn it on per command (TRACE=1 scripts/server.sh, TRACE=1 scripts/run_clients.sh attach) or here.
TRACE="${TRACE:-0}"
TRACE_DIR="${TRACE_DIR:-/dev/shm}"
# With TRACE=1 and SIZES=1, the bridge also counts the J bytes in each block (--sizes), so the report
# can compare the message sizes of both wire formats (a table, trace_wire_sizes.png). Off unless asked for:
# run_traced_test.sh's sizes argument.
SIZES="${SIZES:-0}"

# Reaching the VMs through a jump host (used by scripts/fetch_trace.sh). SSH_KEY is used for both
# the jump host and the VM.
JUMP_HOST="${JUMP_HOST:-judah@theserver2}"
SSH_KEY="${SSH_KEY:-/home/judah/.ssh/Borrowed_Private_Keys/LapTop-HP-OG}"
