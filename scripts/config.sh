# Settings shared by every script in scripts/. Edit these to match your VMs.
# Any of them can also be overridden from the environment, e.g. SERVER_PORT=9000 scripts/server.sh

SERVER_IP="${SERVER_IP:-192.168.2.30}"
CLIENT_IPS="${CLIENT_IPS:-192.168.2.31 192.168.2.32}"
SSH_USER="${SSH_USER:-root}"

SERVER_PORT="${SERVER_PORT:-8080}"   # the RPC server's port
NBD_PORT="${NBD_PORT:-10809}"        # the bridge listens on 127.0.0.1:NBD_PORT on each client
NBD_DEV="${NBD_DEV:-/dev/nbd0}"

# Where the project lives on each VM, and where vm_setup.sh clones it from.
REMOTE_DIR="${REMOTE_DIR:-/root/RCP-DS-Implementation}"
REPO_URL="${REPO_URL:-https://github.com/judahn02/RCP-DS-Implementation.git}"

# fio: seconds per job (there are 4 jobs, so a full run takes about 4x this) and queue depth.
FIO_RUNTIME="${FIO_RUNTIME:-30}"
FIO_IODEPTH="${FIO_IODEPTH:-16}"
