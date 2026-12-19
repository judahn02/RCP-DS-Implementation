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

The UDP server also uses UDP ports 8081–8112 for its workers (the port given + 1 to + 32). `RCP_UDP_DROP=0.05` in front of either command makes it drop 5% of the UDP packets it sends, to test recovery from loss.

A third transport, `tcp2` (one TCP connection per bridge that stays open, with the result sent as soon as it's ready), is described in [tcp2_design.md](tcp2_design.md). Build it with `--features tcp2`, the same way on both sides.

### Wire format

The parameters and results are packed by `src/stubs.rs`, in one of two formats picked at build time:

- **length** (what a plain `cargo build` uses): each value is a 1-byte type, a 4-byte big-endian length, then its data, copied as it is ([src/stubs/length.rs](src/stubs/length.rs)).
- **escape** (`--features escape`): the first format, with `J` as an escape byte between values and doubled inside them ([src/stubs/escape.rs](src/stubs/escape.rs)). Every byte is checked for `J`, so it's much slower on large blocks: about 1.5 ms to pack 1 MiB, against about 36 µs for the length format.

Both sides must be built the same way. A mismatch is refused (every call fails with `Rejected`), not misread. It combines with any transport, e.g. `--features tcp2,escape`. To time the two formats on your machine: `cargo test --release pack_timing -- --ignored --nocapture`.

Building by hand, the features combine like this. The VM scripts have no defaults: they always ask for both (see below).

| Build | Transport | Wire format |
|---|---|---|
| `cargo build --release` | TCP | length |
| `--features escape` | TCP | escape |
| `--features udp` / `udp,escape` | UDP | length / escape |
| `--features tcp2` / `tcp2,escape` | tcp2 | length / escape |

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

The scripts in `scripts/` set up and run the NBD test: one server VM and any number of client VMs. Addresses, ports, paths and the jump host are in `scripts/config.sh`.

One-time setup, as root on each VM (installs git, cargo, and on clients nbd-client, fio and python3; clones and builds; loads the `nbd` driver):

```bash
scripts/vm_setup.sh server   # on the server VM
scripts/vm_setup.sh client   # on each client VM
```

The VMs `git pull` and build before every run, so commit and push a change before testing it.

### Every run names its transport, wire format and storage

There are no defaults: every script that builds needs these, and stops with a message if one is missing or misspelled. The server and the clients must use the same transport and wire format. Storage is the server's alone, so only the scripts that build the server need it.

| Setting | Values | What it picks |
|---|---|---|
| transport | `tcp`, `udp`, `tcp2` | how calls travel (see [udp_design.md](udp_design.md), [tcp2_design.md](tcp2_design.md)) |
| wire format | `length`, `escape` | how parameters are packed (see Wire format above) |
| storage (server) | `memory`, `file` | how the server keeps `data.txt` (see `src/shared_state.rs`): `memory` is the first version, which holds it all in memory and rewrites the whole file on each flush; `file` reads and writes the file directly, and a flush syncs only what changed |

### A traced test, from your own machine (the usual way)

```bash
FIO_RUNTIME=90 scripts/run_traced_test.sh TAG TRANSPORT FORMAT STORAGE [norandommap]
```

| Argument | Required | Meaning |
|---|---|---|
| `TAG` | yes | the run's name; results go to `traces/TAG/` and `fio_results/TAG/`. A tag that's already used is refused, so a run never overwrites another |
| `tcp`, `udp` or `tcp2` | yes | the transport |
| `length` or `escape` | yes | the wire format |
| `memory` or `file` | yes | the server's storage |
| `norandommap` | no | fio keeps the I/O sizes uniform from 4 KiB to 1 MiB (without it, small sizes dominate) |
| `FIO_RUNTIME=…` in front | no | seconds per fio job, 4 jobs (`config.sh` has 30); `FIO_IODEPTH` likewise (16) |

The arguments can come in any order. For example:

```bash
FIO_RUNTIME=90 scripts/run_traced_test.sh tcp2-len1 tcp2 length file norandommap
```

It builds and starts the traced server, builds the traced bridge on the first client, attaches `/dev/nbd0`, runs the four fio jobs, detaches, stops the server, copies the traces and fio logs here, and prints the report. A run takes about 4 × `FIO_RUNTIME` plus a minute. Its first line repeats the settings, e.g. `traced test 'tcp2-len1' over tcp2 (length, file storage)`, and the plot titles name them too ("TCP2, length, file storage"). Traces from before storage was recorded show as memory storage, the only version then.

To run several in a row, join them with `;` (or `&&` to stop at the first failure):

```bash
FIO_RUNTIME=90 scripts/run_traced_test.sh tcp2-mem1 tcp2 length memory norandommap; FIO_RUNTIME=90 scripts/run_traced_test.sh tcp2-file1 tcp2 length file norandommap
```

To print a run's report again later: `python3 scripts/trace_report.py traces/TAG/ fio_results/TAG/`. What the report and plots show: [testing.md](testing.md) and [trace_points.md](trace_points.md).

### Running the pieces by hand

The server, on the server VM (git pull, build, start; Ctrl-C to stop):

```bash
TRANSPORT=tcp2 ENCODING=length STORAGE=file scripts/server.sh
```

Then, from your own machine, every client at once, with the same transport and wire format (no storage: the clients don't use it):

```bash
TRANSPORT=tcp2 ENCODING=length scripts/run_clients.sh
```

Or on one client VM after `git pull`: `TRANSPORT=tcp2 ENCODING=length scripts/client.sh` (attach `/dev/nbd0`, run fio, detach). Add `TRACE=1` in front of each to record traces (see [testing.md](testing.md)).

fio runs four simple tests from `scripts/nbd.fio` (random reads, random writes, a 50/50 mix, and random writes with a flush after every 3 writes, each with random lengths from 4 KiB to 1 MiB; see [testing.md](testing.md), which also lists tests to revisit) on the raw `/dev/nbd0` with no filesystem, so all clients share the server's one disk and overwrite each other's data. Results are saved to `fio_results/<run>/` and summarized with `scripts/fio_summary.py`.

For update/test cycles, attach once with `TRANSPORT=… ENCODING=… scripts/run_clients.sh attach`, then run `scripts/run_clients.sh fio` as often as you like and `scripts/run_clients.sh detach` at the end (only `attach` builds, so only it needs the pair). You can restart the server between fio runs while the clients stay attached: on Ctrl-C or `kill` it saves unflushed data first, and each start hands out new request IDs, so leftover requests from before the restart are rejected rather than mixed up. Requests made while the server is down fail with an I/O error. After changing the bridge, run `attach` again; it detaches and reattaches each client.
