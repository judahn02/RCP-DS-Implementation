# Testing

## Current tests

These run from `scripts/nbd.fio` (via `scripts/client.sh` or `scripts/run_clients.sh`), on the raw `/dev/nbd0`, one after another.

| Test | What it does |
|---|---|
| `randread` | Reads at random positions; each read's length is random, 4 KiB to 1 MiB |
| `randwrite` | Writes at random positions; each write's length is random, 4 KiB to 1 MiB |
| `randrw-50-50` | Random reads and writes mixed 50/50; lengths random, 4 KiB to 1 MiB |

All use `direct=1` (skips the client's page cache), queue depth 16 and 30 s per test, set in `scripts/config.sh`.

## Tests to revisit

| Test | Why it matters | How (fio settings) | Part 3 task |
|---|---|---|---|
| Fixed 4 KiB random reads and writes | Smallest common I/O; shows the fixed cost of one request | `rw=randread` / `randwrite`, `bs=4k` | Sweep |
| Fixed 1 MiB sequential reads and writes | Shows the most data per second the system can move | `rw=read` / `write`, `bs=1M` | Sweep |
| Block size sweep | Shows where the per-request cost stops dominating and data size takes over | Same job at `bs` = 4k, 16k, 64k, 256k, 1M | 4 |
| Queue depth sweep | Shows how latency grows as more requests wait; needs the bridge to handle requests in parallel first | Same job at `iodepth` = 1, 2, 4, 8, 16, 32 | 4 |
| Read/write mix sweep | Shows whether reads and writes cost differently | `rw=randrw`, `rwmixread` = 0, 25, 50, 75, 100 | 4 |
| Tail latency for every point | p99 / p99.9 show the slow outliers the average hides | Read the `clat` percentiles from the JSON | 4 |
| Filesystem check | Proves the disk works as a real disk | `mkfs.ext4`, mount, copy a source tree in, unmount, remount, compare checksums | 2 |
| fio on a file on the mount | Shows what the filesystem adds on top of the raw device | Same jobs with `filename` set to a file on the mount | 3 |
| Flush-heavy workload | Shows what a flush costs (today: the server rewrites all of `data.txt`) | `rw=randwrite` with `fdatasync` = 1, 8, 32 | 5 |
| Per-I/O latency log | Finds when and how often the ~110 ms stalls happen | `--write_lat_log=<name> --log_avg_msec=0` | – |
| Data check (`verify`) | Catches wrong data, not just slow data | `verify=crc32c` on a write job | – |
| Skewed positions (zipf) | Some positions much more popular than others, like real workloads | `random_distribution=zipf:1.0` | – |
| Two clients at once | Shows how the server copes with more than one client | `scripts/run_clients.sh` with both client VMs | – |
| TCP vs UDP | Shows what the UDP switch changes | Same jobs before and after; overlay the latency CDFs | – |

## Request timeline tracing

Each request gets timestamps on the bridge (B) and the server (S), as wall-clock nanoseconds, so the time spent in each stage can be shown on a timeline. Tracing is off unless asked for (`--trace <file>` on `server` and `nbd`, or `TRACE=1` in the scripts).

| # | Metric | From → to | Clock(s) |
|---|---|---|---|
| 0 | Encode | `call_traced()` called (C0) → B1: making the parameters from the arguments and packing them | bridge only |
| 1 | Request | bridge starts `request_id` (B1) → server has read the whole call, data included, just before the handler starts (S2) | both VMs |
| 2 | Handler | handler start (S2) → handler done (S3) | server only |
| 3 | Idle | handler done (S3) → server receives the heartbeat that gets the result (S4) | server only |
| 4 | Return | S4 → bridge has received the whole response (B4) | both VMs |
| 5 | Ack | B4 → ack sent (B5) | bridge only |
| 6 | Decode | B5 → `call_traced()` returns (C1): unpacking the reply and writing the results out | bridge only |

- Earlier heartbeats that got IN_PROGRESS fall inside Idle.
- Every transport packs the call before B1 and unpacks the reply after B5, so metrics 0 and 6 hold the same work under each. TCP and UDP pack the arguments at the start of the call and put `[name, id]` in front once the ID arrives (`pack_joined` in `src/stubs.rs`, which gives the same bytes). C0 and C1 came with bridge trace version 2. Before them, TCP and UDP packed after B2 (inside metric 1) and TCP unpacked before B4 (inside metric 4), so metrics 1 and 4 from older runs (traced4, udp1, tcp2-1) aren't comparable with newer ones; the report shows only metrics 1–5 for those.
- Metrics 1 and 4 compare timestamps from two VMs, so the VM clocks must be synced (see below). A clock offset makes one of them longer and the other shorter by the same amount, so metrics 0–6 always add up to C0 → C1 (the report's total) and that sum can't reveal it.
- Clock check instead: for writes and flushes, the final heartbeat and its reply are both small, so they should take about as long each way. Half the difference, ((S4 − B3) − (B4 − S5)) / 2, estimates the server's clock minus the bridge's. It also picks up any real difference between the two directions: on one machine (true offset 0) it measured about 6 µs, mostly the server accepting the connection. A metric 1 or 4 below zero means the clocks are off.
- Other timestamps: B0 (NBD request read), B2 (the call starts going out, after connecting), B3 (the last heartbeat starts going out, after connecting), B6 (NBD reply written), S1 (whole call read), S5 (result reply written), plus when the server reads the ack.
- Under UDP (`--features udp`, see [udp_design.md](udp_design.md) section 10) the same points are kept with UDP meanings: B2 is the first call piece sent, B3 the call accepted, S4 the reply's first piece going out, S5 its last piece sent, the ack the reply's last piece acked. Metric 3 becomes "pack reply" (the worker packing the reply, which TCP counts in metric 4), so compare reads by metrics 3 + 4 together. The server also records QUEUED and ASSIGNED, and the report adds two lines per operation: queue wait (ASSIGNED − QUEUED, a request waiting for a free worker) and send call (B2 → S1). The clock check uses the REQUEST_ID packet (B1 → QUEUED) and the READY packet (ASSIGNED → B2) instead. The trace files record which transport made them, and the report says which it found.
- Under tcp2 (`--features tcp2`, see [tcp2_design.md](tcp2_design.md) section 9) a request is one frame each way: B1 is the call frame starting to go out, B2 = B3 once it's written, B4 = B5 once the result frame is read (there is no ack, so metric 5 is 0), S1 the reader having the whole frame, S4 and S5 the result frame starting and finishing. Metric 3 is "pack reply", as under UDP. The report adds queue wait (ASSIGNED − S1) and send call (B1 → B2, writing the call frame). The clock check uses flushes, whose call and result frames are both tiny: ((S1 − B1) − (B4 − S4)) / 2. fio sends no flushes to the raw device, so without them it compares the median read call (B1 → S1) with the median write result (S4 → B4), also tiny (−0.3 µs in tcp2-1, inside the ±10.7 µs chrony bound).
- Side metric, for notes only: fio's latency − (C0 → C1; B1 → B5 for older traces). This covers the kernel, queueing in the socket, reading the NBD request before C0 and writing the NBD reply after C1. Measure it at `iodepth=1` to get the fixed kernel cost without queueing; at higher depths the extra is time spent waiting for the bridge.

### Syncing the VM clocks to the Proxmox host

Each VM syncs its clock to the host with `ptp_kvm` and chrony. On each VM, as root:

```bash
apt install chrony
modprobe ptp_kvm && echo ptp_kvm > /etc/modules-load.d/ptp_kvm.conf
echo 'refclock PHC /dev/ptp0 poll 2 prefer' > /etc/chrony/conf.d/ptp_kvm.conf
systemctl restart chrony
```

Check with `chronyc sources` (the `PHC0` line should be marked `*`) and `chronyc tracking` (`System time` is the offset from the host). `scripts/collect_traces.sh` saves both `chronyc tracking` and `chronyc sourcestats` from every VM with each run's traces. From them, `trace_report.py` works out each VM's worst-case error, |System time| + Root dispersion + ½ Root delay, and a typical spread, 3 × the PHC0 Std Dev. A bridge's bound plus the server's is how far off metrics 1 and 4 can be.

### Running a traced test

Through the jump host (`JUMP_HOST` and `SSH_KEY` in `scripts/config.sh`), with the server and one client, one command does all of it:

```bash
FIO_RUNTIME=120 scripts/run_traced_test.sh <tag>
```

It does the following:
1. Clears the old trace files.
2. Starts the server with tracing.
3. Attaches the client, runs fio and detaches.
4. Stops the server.
5. Copies everything to `traces/<tag>/` and `fio_results/<tag>/` (with `scripts/fetch_trace.sh`).
6. Prints the report.

Add `udp` or `tcp2` (`FIO_RUNTIME=90 scripts/run_traced_test.sh udp1 norandommap udp`) to build and run the server and the bridge with that transport; `tcp` is the default (`TRANSPORT` in `scripts/config.sh`). Add `norandommap` after the tag (`FIO_RUNTIME=90 scripts/run_traced_test.sh traced4 norandommap`) to run fio with `norandommap=1`. fio then stops shortening I/Os that overlap blocks already used in a pass, so the sizes stay uniform from 4 KiB to 1 MiB. Without it, small sizes dominate. The server must not already be running. A run makes about 325 bytes of trace and fio logs per request, about 4 MB per minute at the first run's 214 requests/s.

Without the jump host, step by step:

1. Server VM: `TRACE=1 scripts/server.sh` (for UDP or tcp2: `TRACE=1 TRANSPORT=tcp2 scripts/server.sh`, and the same `TRANSPORT` on the `run_clients.sh attach` below too)
2. Here: `TRACE=1 scripts/run_clients.sh attach`, then `TRACE=1 scripts/run_clients.sh fio` (fio also writes per-I/O logs, copied back to `fio_results/<run>/`), then `scripts/run_clients.sh detach`.
3. Here, a second or more after the run: `scripts/collect_traces.sh` copies the trace files and a chrony snapshot from every VM to `traces/<time>/<vm ip>/`. The snapshot is taken at collection time, so collect soon after the run.
4. `python3 scripts/trace_report.py traces/<time>/ fio_results/<run>/` prints:
   - metrics 1–5 per operation (mean, p50, p99, p99.9);
   - the chrony clock bounds;
   - the clock check for each client, next to its bound;
   - the side metric.

   It saves `trace_stacked.png`: the mean time in each of metrics 0–6 (1–5 for older traces), stacked, with one panel per fio job: `randread`, `randwrite`, and `randrw-50-50` with a read and a write column. The jobs run one after another, so each request is assigned to a job by when it happened. It also prints the same means as a table. Each panel has its own scale (µs or ms), so compare panels by the total printed above each bar, not by bar height. The legend notes each client's clock bound, which applies to metrics 1 and 4. Without fio logs, the plot has one panel for reads and one for writes. Options:
   - `--csv` saves the joined table;
   - `--dump <file>.bin` prints one trace file as CSV.

   It needs numpy and matplotlib.

How it works: the server and bridge push fixed-size records into pre-allocated buffers (4 per process); a writer thread appends full buffers to the file as raw bytes every second. Trace files go to `/dev/shm` (RAM), so trace writes never touch the disk. If every buffer is ever full, records are dropped and the report shows how many. Measured locally: 10,000 4 KiB writes took 2.73 s untraced and 2.75 s traced (about 2 µs per request, within run-to-run noise).
