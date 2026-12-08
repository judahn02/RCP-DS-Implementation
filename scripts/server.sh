#!/usr/bin/env bash
# Run on the server VM: pull the latest code, build it, and start the RPC server in the foreground.
# Stop it with Ctrl-C. Its data.txt / metadata.txt are kept in the project folder.
set -euo pipefail

cd "$(dirname "$0")"
source ./config.sh
cd ..

git pull --ff-only
cargo build --release
exec ./target/release/rcp_implementation server "$SERVER_PORT"
