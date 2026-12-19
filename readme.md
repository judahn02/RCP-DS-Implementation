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

## Unit tests

Rust keeps unit tests in the same file as the code they test, in a `#[cfg(test)] mod tests` block (usually at the bottom). They are compiled only by `cargo test`.

| File | What the tests cover |
|---|---|
| [src/shared_state.rs](src/shared_state.rs) | The store (`data.txt`): writing and reading back, gaps reading as zeros, flush, reopening. Also the limits: a range may end exactly at 256 MiB but not past it, and refused requests leave the store and the file untouched. Each test runs against both storages (file and memory) through the `storage_tests!` macro |
| [src/functions.rs](src/functions.rs) | `read` and `write` refuse negative offsets and lengths, and ranges past the store, before touching it |
| [src/stubs.rs](src/stubs.rs) | Both wire formats: round trips, NaN bits, the reply's status byte, exact message overhead, and that neither format reads the other's messages |
| [src/stubs/length.rs](src/stubs/length.rs) | The length format's exact bytes, exact buffer sizes, values over 4 GiB, and malformed messages |
| [src/transport/tcp2.rs](src/transport/tcp2.rs) | tcp2: frames back to back, partial writes, a close inside a frame, oversized lengths, big frames over a real socket, the hello, and request ID blocks |
| [src/transport/udp.rs](src/transport/udp.rs) | UDP: every message kind, malformed datagrams, the sliding window, acks for gaps and duplicates, resend timing, a whole message over a lossy network, and over localhost |

Run all of them, or only those whose names contain some text:

```bash
cargo test --release
```

```bash
cargo test --release shared_state
```

The storage, transport and format features change what is built, so run the tests under the builds you use, e.g. `cargo test --release --features tcp2,escape,memory`.

Two tests are `#[ignore]`d because they print numbers instead of checking them. They time and size the two wire formats:

```bash
cargo test --release pack_timing -- --ignored --nocapture
```

```bash
cargo test --release pack_size -- --ignored --nocapture
```

### Requests stay inside the store: checked with strace

`scripts/bounds_strace.sh` shows that every read and write is checked against the store (256 MiB) before it reaches a system call. It runs on this machine and needs `strace`.

```bash
scripts/bounds_strace.sh tcp length
```

The transport and wire format are required. The server uses file storage: the memory version makes no system call per request.

1. The script starts the server under `strace`.
2. `client ... bounds` sends 14 reads and writes: inside the store, ending exactly at its end, one byte past it, negative, and 2 GiB long.
3. The script checks two things:
   - the server accepted exactly the requests inside the store;
   - its `pread64`/`pwrite64` calls on `data.txt` are exactly one per accepted request that moves data, all inside `[0, 256 MiB)`.

   A refused request must make no system call at all. It ends with `PASS` or `FAIL`, and keeps the raw `strace` record.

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
FIO_RUNTIME=90 scripts/run_traced_test.sh TAG TRANSPORT FORMAT STORAGE [norandommap] [sizes] [two-clients]
```

| Argument | Required | Meaning |
|---|---|---|
| `TAG` | yes | the run's name; results go to `traces/TAG/` and `fio_results/TAG/`. A tag that's already used is refused, so a run never overwrites another |
| `tcp`, `udp` or `tcp2` | yes | the transport |
| `length` or `escape` | yes | the wire format |
| `memory` or `file` | yes | the server's storage |
| `norandommap` | no | fio keeps the I/O sizes uniform from 4 KiB to 1 MiB (without it, small sizes dominate) |
| `sizes` | no | compares the two wire formats' message sizes on the run's real data, as a table in the report and `trace_wire_sizes.png` (see below) |
| `two-clients` | no | both client VMs run fio's 50/50 job (`randrw-50-50`) against the server at the same time; only that job runs (see below) |
| `FIO_RUNTIME=…` in front | no | seconds per fio job, 4 jobs, or 1 with `two-clients` (`config.sh` has 30); `FIO_IODEPTH` likewise (16) |

The arguments can come in any order. For example:

```bash
FIO_RUNTIME=90 scripts/run_traced_test.sh tcp2-len1 tcp2 length file norandommap
```

It builds and starts the traced server, builds the traced bridge on the first client, attaches `/dev/nbd0`, runs the four fio jobs, detaches, stops the server, copies the traces and fio logs here, and prints the report. A run takes about 4 × `FIO_RUNTIME` plus a minute. Its first line repeats the settings, e.g. `traced test 'tcp2-len1' over tcp2 (length, file storage)`, and the plot titles name them too ("TCP2, length, file storage"). Traces from before storage was recorded show as memory storage, the only version then.

To run several in a row, join them with `;` (or `&&` to stop at the first failure):

```bash
FIO_RUNTIME=90 scripts/run_traced_test.sh tcp2-mem1 tcp2 length memory norandommap; FIO_RUNTIME=90 scripts/run_traced_test.sh tcp2-file1 tcp2 length file norandommap
```

With `two-clients`, the first two VMs in `CLIENT_IPS` each build and attach their own bridge, then start fio's 50/50 job at the same second (each waits for it by its own chrony-synced clock). Both bridges' traces are fetched. `trace_stacked.png` then has the usual 50/50 figure once per client, side by side on the same scale, and the per-job means table splits by client to match. The report also adds a per-client table: requests, reads, writes, NBD errors sent back, mean and p99 latency, MiB moved, and how long the clients were active at the same time. Both clients share the server's one 256 MiB disk, so their writes may overlap. The server runs each request whole, under the store's lock, so where two writes overlap the later one wins; a read never sees part of a write. For example:

```bash
FIO_RUNTIME=90 scripts/run_traced_test.sh both1 tcp length file norandommap two-clients
```

With `sizes`, the bridge also counts the `J` bytes in every block it sends or receives, after the request's last timestamp so no metric changes. From that, the report works out each read's and write's call and reply in **both** wire formats, whichever one the run used. It checks its numbers for the run's own format against the sizes actually sent (every traced run records those), and prints a table of the mean sizes, also saved as `traces/TAG/trace_wire_sizes.png`. For example:

```bash
FIO_RUNTIME=90 scripts/run_traced_test.sh store-mem1 tcp2 length memory norandommap sizes
```

To print a run's report again later: `python3 scripts/trace_report.py traces/TAG/ fio_results/TAG/`. What the report and plots show: [testing.md](testing.md) and [trace_points.md](trace_points.md).

### Checking the NBD device (the deliverables)

One command, from your own machine, checks that the device works:

```bash
scripts/run_nbd_check.sh nbd1 tcp length file
```

The tag, transport, wire format and storage are required, as for `run_traced_test.sh`, and a used tag is refused. The script starts the server (without tracing), then runs `scripts/client.sh verify` on the first client VM, which checks:

| Deliverable | How it's checked |
|---|---|
| `nbd-client` attaches without error, and `blockdev --getsize64` reports the size the server advertises | `nbd-client` must exit 0; the size must equal the one in the bridge's own log line (`NBD bridge: 256 MiB disk`), 268,435,456 bytes |
| A pattern written with `dd` reads back identically with `dd` and `hexdump` | 1 MiB written with `dd` at the start, the middle and the last MiB of the disk (ending exactly at its size), with direct I/O and fsync, so it reaches the server. Read back with `dd` (direct I/O) and compared byte for byte, and `hexdump` of the disk itself (after dropping the cache) compared with `hexdump` of the pattern. Each 16-byte line of the pattern reads `RCP-NBD xxxxxxxx`, its own offset on the disk / 16, so a misplaced block would show |
| `nbd-client -d /dev/nbd0` detaches cleanly, and you can attach again | `nbd-client -d` must exit 0 and `nbd-client -c` then report the device free; attaching again must work with the same size, and the pattern must still be there (it lives on the server) |

It prints each check with `PASS` or `FAIL`, and the first `hexdump` lines of each region as evidence, then detaches, stops the bridge and the server, and copies the output to `nbd_check/TAG/`. It overwrites those 3 MiB of the disk. On a client VM with the server already running, `TRANSPORT=tcp ENCODING=length scripts/client.sh verify` runs the same check, saving its output in `fio_results/`.

### Part 3: the benchmark sweep (raw device, then filesystem)

Two commands from your own machine, raw first, since the filesystem run wipes the disk:

```bash
SWEEP_RUNTIME=20 scripts/run_sweep.sh sweep1 tcp length file raw
```

```bash
SWEEP_RUNTIME=20 scripts/run_sweep.sh sweep1 tcp length file fs
```

The tag, transport, wire format, storage and mode (`raw` or `fs`) are required. `fs` is refused until a `raw` sweep with the same tag and settings exists, and a tag's mode can't be run twice. Each runs `scripts/sweep_client.sh` on the first client VM:

- **`raw`** benchmarks `/dev/nbd0` itself.
- **`fs`** runs `mkfs.ext4` and mounts the disk, then checks the filesystem with ordinary work. It copies a source tree in (`/usr/include` and this repository's files, about 60 MB), unmounts, mounts again, and compares every file's SHA-256 (`fs_check.txt`). Then it benchmarks a file on the mount.

Each point is a separate fio run with `direct=1`, over 128 MiB (`SWEEP_SIZE`), for `SWEEP_RUNTIME` seconds after a 2 s warm-up:

| Sweep | Points | Fixed |
|---|---|---|
| `bs` | block size 4k, 16k, 64k, 256k, 1m | random 50/50, queue depth 16 |
| `qd` | queue depth 1, 2, 4, 8, 16, 32 | random 50/50, 64 KiB |
| `mix` | reads 0, 25, 50, 75, 100 % | random, 64 KiB, queue depth 16 |
| `flush` | random writes, `fdatasync` after every N writes: never, 64, 16, 4, 1 | 64 KiB, queue depth 16 |

`bs_64k`, `qd_16` and `mix_50` are the same point run three times, so they should agree. Name sweeps after the mode to run only those (e.g. `... raw bs mix flush`). All four take about 21 × (`SWEEP_RUNTIME` + 3) s per mode.

The results land in `sweeps/TAG/raw/` and `sweeps/TAG/fs/` (fio's JSON per point). `scripts/sweep_report.py sweeps/TAG` (run automatically) draws `sweeps/TAG/report/`:
- `sweep_bs.png`, `sweep_qd.png`, `sweep_mix.png`, `sweep_flush.png`: throughput, then read and write completion latency at p50, p99 and p99.9, with raw device and filesystem on the same axes. The flush figure adds the latency of the `fdatasync` calls;
- `points.md`: every point's throughput, IOPS and latency percentiles, and the filesystem check.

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
