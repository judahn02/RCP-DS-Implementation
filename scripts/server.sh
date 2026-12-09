#!/usr/bin/env bash
# Run on the server VM: pull the latest code, build it, and start the RPC server in the foreground.
# Stop it with Ctrl-C. Its data.txt / metadata.txt are kept in the project folder.
# With TRACE=1 (see config.sh), it also records a request trace in TRACE_DIR.
set -euo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

git pull --ff-only
cargo build --release
args=(server "$SERVER_PORT")
if [[ "$TRACE" == 1 ]]; then
	args+=(--trace "$TRACE_DIR/rcp_server_$(date +%Y%m%d-%H%M%S).bin")
fi
exec ./target/release/rcp_implementation "${args[@]}"
