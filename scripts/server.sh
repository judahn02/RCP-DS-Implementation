#!/usr/bin/env bash
# Run on the server VM: pull the latest code, build it, and start the RPC server in the foreground.
# Stop it with Ctrl-C. Its data.txt / metadata.txt are kept in the project folder.
# With TRACE=1 (see config.sh), it also records a request trace in TRACE_DIR.
# TRANSPORT, ENCODING and STORAGE (see config.sh) must be set:
#   TRANSPORT=tcp2 ENCODING=length STORAGE=file scripts/server.sh
set -euo pipefail

cd "$(dirname "$0")/.."

# Pull first, then start this script again from the pulled copy. Bash keeps running the version
# of a script (and of config.sh) it started with, so without this a pull that changes them only
# takes effect on the next run. RCP_PULLED stops it from pulling a second time.
if [[ -z "${RCP_PULLED:-}" ]]; then
	git pull --ff-only
	RCP_PULLED=1 exec scripts/server.sh "$@"
fi
source scripts/config.sh
transport_settings
storage_settings

echo "building the server with TRANSPORT=$TRANSPORT ENCODING=$ENCODING STORAGE=$STORAGE"
cargo build --release "${CARGO_FEATURES[@]}"
args=(server "$SERVER_PORT")
if [[ "$TRACE" == 1 ]]; then
	args+=(--trace "$TRACE_DIR/rcp_server_$(date +%Y%m%d-%H%M%S).bin")
fi
exec ./target/release/rcp_implementation "${args[@]}"
