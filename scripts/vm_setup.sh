#!/usr/bin/env bash
# One-time setup of a fresh Debian 13 VM. Run it on the VM as root:
#   scripts/vm_setup.sh server      (on the server VM)
#   scripts/vm_setup.sh client      (on each client VM)
#
# On a VM that doesn't have the project yet, copy this file over first, e.g.
#   scp scripts/vm_setup.sh scripts/config.sh root@192.168.2.31:/root/
#   ssh root@192.168.2.31 'bash /root/vm_setup.sh client'
set -euo pipefail

cd "$(dirname "$0")"
source ./config.sh

role="${1:-}"
if [[ "$role" != "server" && "$role" != "client" ]]; then
	echo "usage: $0 server|client" >&2
	exit 1
fi

# Debian 13's cargo is Rust 1.85, the minimum this project (edition 2024, rand 0.10) needs.
packages=(git cargo)
if [[ "$role" == "client" ]]; then
	packages+=(nbd-client fio python3)
fi
apt-get update
apt-get install -y "${packages[@]}"

if [[ ! -d "$REMOTE_DIR/.git" ]]; then
	git clone "$REPO_URL" "$REMOTE_DIR"
fi
cd "$REMOTE_DIR"
cargo build --release

if [[ "$role" == "client" ]]; then
	# Load the NBD driver now and at every boot.
	modprobe nbd
	echo nbd > /etc/modules-load.d/nbd.conf
	ls -l "$NBD_DEV"
fi

echo "setup done ($role): project at $REMOTE_DIR"
