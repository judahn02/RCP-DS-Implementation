#!/usr/bin/env bash
# Shows that every request is checked against the store before it reaches a system call.
# Runs here (or on any machine with cargo and strace), not on the VMs:
#
#   scripts/bounds_strace.sh tcp|udp|tcp2 length|escape
#
# The transport and the wire format are required (any order); the server uses file storage, the
# one that makes a system call per request (memory storage makes none: it copies to and from a
# Vec). Steps:
#   1. build, and start the server under strace in a fresh folder, recording every pread64,
#      pwrite64 and fdatasync, and every openat and close (to know which fd is data.txt when)
#   2. client bounds: reads and writes inside the store, at its very end, and outside it (past the
#      end, negative, 2 GiB); the server must accept exactly the ones inside
#   3. stop the server, then compare: the server's pread64/pwrite64 calls on data.txt must be exactly
#      the ones the accepted requests need, in order, and all inside [0, 256 MiB). A refused
#      request must have made none.
# Leaves strace.txt (the raw system calls) and probe.txt (the requests) in the folder it prints.
# BOUNDS_PORT picks the server's port (UDP also uses the 32 after it).
set -uo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

usage="usage: $0 tcp|udp|tcp2 length|escape"
TRANSPORT="" ENCODING="" STORAGE=file
for arg in "$@"; do
	case "$arg" in
		tcp | udp | tcp2) [[ -z "$TRANSPORT" ]] || { echo "$usage" >&2; exit 1; }; TRANSPORT="$arg" ;;
		length | escape) [[ -z "$ENCODING" ]] || { echo "$usage" >&2; exit 1; }; ENCODING="$arg" ;;
		*) echo "$usage" >&2; exit 1 ;;
	esac
done
if [[ -z "$TRANSPORT" || -z "$ENCODING" ]]; then
	echo "$usage" >&2
	exit 1
fi
transport_settings
storage_settings
command -v strace > /dev/null || { echo "strace is not installed (apt install strace)" >&2; exit 1; }
port="${BOUNDS_PORT:-18280}"
bin="$PWD/target/release/rcp_implementation"

echo "== 1. building ($TRANSPORT, $ENCODING, file storage) and starting the server under strace"
cargo build --release -q "${CARGO_FEATURES[@]}" || exit 1
dir="$(mktemp -d /tmp/rcp_bounds.XXXXXX)"
# -f: every thread. -e: only these calls, so the record stays short and easy to check. openat and
# close tell which file each file descriptor is at each moment: numbers are reused (at startup,
# fd 3 is a library being loaded before it is data.txt).
(cd "$dir" && exec strace -f -o "$dir/strace.txt" -e trace=openat,close,pread64,pwrite64,fdatasync \
	"$bin" server "$port" > "$dir/server.log" 2>&1) &
strace_pid=$!
for _ in $(seq 50); do
	$LISTENING "sport = :$port" | grep -q . && break
	sleep 0.1
done
if ! $LISTENING "sport = :$port" | grep -q .; then
	echo "!! the server did not start; its log:" >&2
	cat "$dir/server.log" >&2
	kill "$strace_pid" 2>/dev/null
	exit 1
fi

echo "== 2. client bounds"
"$bin" client 127.0.0.1 "$port" bounds | tee "$dir/probe.txt" | grep -v '^expect:'
probe_status=${PIPESTATUS[0]}

echo "== 3. stopping the server and checking its system calls"
server_pid="$(pgrep -P "$strace_pid" -f 'rcp_implementation server' | head -n 1)"
[[ -n "$server_pid" ]] && kill -TERM "$server_pid"
wait "$strace_pid" 2>/dev/null

python3 - "$dir/strace.txt" "$dir/probe.txt" <<'EOF'
import re, sys
MAX = 256 * 1024 * 1024
strace, probe = (open(p).read().splitlines() for p in sys.argv[1:3])
# Follow the file descriptors in order: a pread64/pwrite64 counts only if its fd was data.txt at
# that moment (opened as data.txt and not closed since).
fds, data_fds, calls, unparsed = set(), set(), [], []
for line in strace:
    if m := re.search(r'openat\(AT_FDCWD, "([^"]*)", .*\) = (\d+)$', line):
        if re.fullmatch(r"(\./)?data\.txt", m.group(1)):
            fds.add(m.group(2)); data_fds.add(m.group(2))
        else:
            fds.discard(m.group(2))
    elif m := re.search(r'close\((\d+)\) = 0', line):
        fds.discard(m.group(1))
    elif m := re.search(r'(pread64|pwrite64)\((\d+), .*, (\d+), (\d+)\) = (-?\d+)', line):
        if m.group(2) in fds:
            calls.append((m.group(1), int(m.group(3)), int(m.group(4)), int(m.group(5))))
    elif re.search(r'(pread64|pwrite64)', line) and ("unfinished" in line or "resumed" in line):
        unparsed.append(line)
if not data_fds:
    sys.exit("!! no openat of data.txt in the strace record")
expected = [(c, int(n), int(o)) for c, n, o in (l.split()[1:] for l in probe if l.startswith("expect:"))]

print(f"system calls on data.txt (fd {', '.join(sorted(data_fds))}):")
print(f"  {'call':<10}{'count':>10}{'offset':>12}{'end':>12}  inside [0, {MAX})?")
outside = 0
for call, count, offset, result in calls:
    inside = 0 <= offset and offset + count <= MAX
    outside += not inside
    print(f"  {call:<10}{count:>10}{offset:>12}{offset + count:>12}  {'yes' if inside else 'NO'}")
ok = True
if outside:
    print(f"!! {outside} system calls reach outside the store"); ok = False
if unparsed:
    print(f"!! {len(unparsed)} pread64/pwrite64 lines were split by strace and not checked:")
    print("\n".join("   " + l for l in unparsed)); ok = False
got = [(c, n, o) for c, n, o, _ in calls]
if got != expected:
    print("!! the system calls differ from what the accepted requests need:")
    print(f"   expected {expected}")
    print(f"   got      {got}")
    ok = False
else:
    print(f"  {len(got)} system calls, exactly one per accepted request that moves data;"
          f" the refused requests made none")
print("PASS: every request was checked before reaching a system call" if ok else "FAIL")
sys.exit(0 if ok else 1)
EOF
check_status=$?
echo "(records in $dir: strace.txt, probe.txt, server.log)"
[[ "$probe_status" == 0 && "$check_status" == 0 ]]
