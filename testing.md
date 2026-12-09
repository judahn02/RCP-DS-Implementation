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

## Planned: request timeline metrics

Not built yet. Each request gets timestamps on the bridge (B) and the server (S), as wall-clock nanoseconds, so the time spent in each stage can be shown on a timeline.

| # | Metric | From → to | Clock(s) |
|---|---|---|---|
| 1 | Request | bridge starts `request_id` (B1) → server has read the whole call, data included, just before the handler starts (S2) | both VMs |
| 2 | Handler | handler start (S2) → handler done (S3) | server only |
| 3 | Idle | handler done (S3) → server receives the heartbeat that gets the result (S4) | server only |
| 4 | Return | S4 → bridge has received the whole response (B4) | both VMs |
| 5 | Ack | B4 → ack sent (B5) | bridge only |

- Earlier heartbeats that got IN_PROGRESS fall inside Idle.
- Metrics 1 and 4 compare timestamps from two VMs, so the VM clocks must be synced (see below).
- Check: metrics 1–5 should add up to B1 → B5 measured on the bridge's clock alone. If they don't, the clocks have drifted apart.
- Side metric, for notes only: fio's latency − (B1 → B5). This covers the kernel, queueing in the socket, NBD decoding before B1 and the NBD reply after B5. Measure it at `iodepth=1` to get the fixed kernel cost without queueing; at higher depths the extra is time spent waiting for the bridge.

### Syncing the VM clocks to the Proxmox host

Each VM syncs its clock to the host with `ptp_kvm` and chrony. On each VM, as root:

```bash
apt install chrony
modprobe ptp_kvm && echo ptp_kvm > /etc/modules-load.d/ptp_kvm.conf
echo 'refclock PHC /dev/ptp0 poll 2 prefer' > /etc/chrony/conf.d/ptp_kvm.conf
systemctl restart chrony
```

Check with `chronyc sources` (the `PHC0` line should be marked `*`) and `chronyc tracking` (`System time` is the offset from the host). Record that offset with each test run.
