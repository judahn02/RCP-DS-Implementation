# RCP Implementation

This RPC is bundled into a single Rust Cargo project and uses the following commands to test.

This is a horrible implementation but demonstrates RPC.

## Running

Start the server:

```bash
cargo run --release -- server 8080
```

In a second terminal, run the client:

```bash
cargo run --release -- client localhost 8080
```

The test fills all 256 MiB of the server's data, and the client and the server each keep a copy of it, so it needs about 600 MB of free memory. On a machine short on memory, `size=<MiB>` fills and tests only that much (16 MiB here):

```bash
cargo run --release -- client localhost 8080 size=16
```

### TCP or UDP

The client and the server talk over TCP unless built with the `udp` feature (see [udp_design.md](udp_design.md)). Both sides must be built the same way:

```bash
cargo run --release --features udp -- server 8080
cargo run --release --features udp -- client localhost 8080 size=16
```

The UDP server also uses UDP ports 8081–8112 for its workers (the port given + 1 to + 32). `RCP_UDP_DROP=0.05` in front of either command makes it drop 5% of the UDP packets it sends, to test recovery from loss. On the VMs, `TRANSPORT=udp` picks it for the scripts (`scripts/config.sh`).

A third transport, `tcp2` (one TCP connection per bridge that stays open, with the result sent as soon as it's ready), is described in [tcp2_design.md](tcp2_design.md). Build it with `--features tcp2`, the same way on both sides; on the VMs, `TRANSPORT=tcp2`.

### Wire format

The parameters and results are packed by `src/stubs.rs`, in one of two formats picked at build time:

- **length** (the default): each value is a 1-byte type, a 4-byte big-endian length, then its data, copied as it is ([src/stubs/length.rs](src/stubs/length.rs)).
- **escape** (`--features escape`): the first format, with `J` as an escape byte between values and doubled inside them ([src/stubs/escape.rs](src/stubs/escape.rs)). Every byte is checked for `J`, so it's much slower on large blocks: about 1.5 ms to pack 1 MiB, against about 36 µs for the length format.

Both sides must be built the same way. A mismatch is refused (every call fails with `Rejected`), not misread. It combines with any transport, e.g. `--features tcp2,escape`; on the VMs, `ENCODING=escape` (`scripts/config.sh`). To time the two formats on your machine: `cargo test --release pack_timing -- --ignored --nocapture`.

### Batch of clients

To run a batch of clients at the same time (change the `10` if you don't want to use 10):

```bash
cargo build --release -q
for i in $(seq 10); do ./target/release/rcp_implementation client localhost 8080 > run_$i.txt 2>&1 & done; wait
for i in $(seq 10); do echo "--- run $i"; cat run_$i.txt; done > results.txt; rm run_*.txt
```

The results are saved to `results.txt`.

## Initial results

These were recorded with the client as a debug build, which is why its `local` times are slower than the server's.

From server:

```
listening on port 8080 with 7 worker threads
hash_compute: 1.79 µs
sorted_array: 13.93 µs
matrix_multiply: 0.60 µs
```

From client:

```
hash_compute     ok        rpc     357.78 µs   local       1.46 µs
sorted_array     ok        rpc     495.27 µs   local      13.71 µs
matrix_multiply  ok        rpc     336.39 µs   local       0.55 µs
```

Its clear there is space for optimization
## Testing on the VMs (NBD + fio)

The scripts in `scripts/` set up and run the NBD test: one server VM and any number of client VMs. Addresses, ports and paths are in `scripts/config.sh`.

One-time setup, as root on each VM (installs git, cargo, and on clients nbd-client, fio and python3; clones and builds; loads the `nbd` driver):

```bash
scripts/vm_setup.sh server   # on the server VM
scripts/vm_setup.sh client   # on each client VM
```

Each test run:

```bash
scripts/server.sh            # on the server VM: git pull, build, start the server (Ctrl-C to stop)
```

Then, on one client VM after `git pull`: `scripts/client.sh` (attach `/dev/nbd0`, run fio, detach). Or, from your own machine, run every client at once:

```bash
scripts/run_clients.sh
```

fio runs three simple tests from `scripts/nbd.fio` (random reads, random writes, and a 50/50 mix, each with random lengths from 4 KiB to 1 MiB; see [testing.md](testing.md), which also lists tests to revisit) on the raw `/dev/nbd0` with no filesystem, so all clients share the server's one disk and overwrite each other's data. Results are saved to `fio_results/<run>/` and summarized with `scripts/fio_summary.py`.

For update/test cycles, attach once with `scripts/run_clients.sh attach`, then run `scripts/run_clients.sh fio` as often as you like and `scripts/run_clients.sh detach` at the end. You can restart the server between fio runs while the clients stay attached: on Ctrl-C or `kill` it saves unflushed data first, and each start hands out new request IDs, so leftover requests from before the restart are rejected rather than mixed up. Requests made while the server is down fail with an I/O error. After changing the bridge, run `attach` again; it detaches and reattaches each client.
