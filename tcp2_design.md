# tcp2 transport: design spec

Status: steps 1-3 of section 12 built and tested locally (frames, front ends, tracing and scripts); step 4 (the VM run) left. It will be built with `cargo build --release --features tcp2`
(`TRANSPORT=tcp2` in the scripts). Plain `cargo build` stays the original TCP transport, and
`--features udp` stays the UDP one, so all three can be compared with the same traced fio runs.
Only the bridge ↔ server hop changes. The kernel ↔ bridge NBD link stays TCP on localhost.

## 1. The idea in one paragraph

Each bridge opens **one TCP connection** to the server when it starts and keeps it open. On it, a
request is **one frame out and one frame back**: the bridge sends the call, tagged with an ID it
picked itself, and the server sends the result, tagged with the same ID, as soon as the handler
finishes. On the server, the main thread only accepts connections. Each connection gets a
**reader thread** that reads call frames and hands them to a **worker pool** through a queue. A
worker runs the handler and writes the result frame back on that connection.

There is no request_id round trip, no heartbeat and no final ack. They existed because every
message used to open a new connection: the server had to hand out IDs to tie the messages of one
request together, and the client had to poll for the result. With a connection that stays open,
TCP already ties them together and delivers the result reliably.

## 2. Why, from the traces

From the traced fio runs on the VMs (traces/traced4 for TCP, traces/udp1 for UDP):

- TCP spent 751 µs per request from B1 to B2 getting an ID (two new connections), and reads
  spent 0.7–1.6 ms in metric 3 waiting for the heartbeat that collects the result.
- UDP removed both and made reads faster, but its writes were slower. Sending a call ran at
  about 100 MiB/s against TCP's 267, because a 32-piece window over a 0.33 ms round trip allows
  no more. A bigger window needs bigger socket buffers, which needs an OS change (a sysctl) or
  root. That is not acceptable for this project.
- TCP sizes its own buffers (up to `net.ipv4.tcp_rmem`'s maximum, 6 MB by default), so a TCP
  connection gets full throughput with no OS change. gRPC relies on the same thing.

tcp2 keeps TCP's throughput and removes the connection setup and the polling.

## 3. Threads

**Server:**

| Thread | Count | Does |
|---|---|---|
| main | 1 | `accept()` on port 8080, sends the hello, spawns a reader for the connection |
| reader | 1 per connection | reads call frames, pushes `Job`s onto the queue |
| worker | `(cores - 1).max(2)`, as today | takes a `Job`, runs the handler, writes the result frame |

The queue is the Mutex + Condvar `Queue` that was in `serve_udp.rs`, now `Queue<J>` in
`rpc_runtime_server.rs`, so both front ends use it with their own kind of job. Each worker owns its own clone of the server state, as today.

Each connection is shared by its reader and the workers as `Arc<Conn>`:

```rust
struct Conn {
    addr: SocketAddr,
    writer: Mutex<TcpStream>, // a try_clone of the stream; the reader owns the original
    alive: AtomicBool,        // false once the reader or a writer has seen the connection fail
}

struct Job {
    conn: Arc<Conn>,
    id: i32,
    body: Vec<u8>, // the packed call
    received: u64, // when the whole frame had arrived (S1), for tracing
}
```

**Bridge:** no new threads. The bridge's one thread sends a call frame and then blocks reading
until the result frame comes back.

## 4. Frame format

Both directions use the same 8-byte header, big-endian:

```
id i32 | length u32 | body (length bytes)
```

- `length` is at most `MAX_MESSAGE` (64 MiB, as today). A larger value closes the connection.
- The header and body go out together in one `writev`, without copying the body, so with
  `TCP_NODELAY` a small frame is one segment. (`write_all_vectored` isn't stable in Rust yet, so
  `tcp2.rs` has the same loop: a write timeout can make `writev` return partway through a frame.)
- Both ends set `TCP_NODELAY` and leave `SO_RCVBUF`/`SO_SNDBUF` alone, so the kernel keeps
  sizing the buffers itself. Setting them by hand turns that off.

## 5. Messages

**Hello (server → bridge), right after accept.** One frame with `id = 0` and an 8-byte body:
the magic `RCP2` and `base u32`. `base` is where this connection's IDs start: the connection
number × 2²⁴, counting connections from 1. That keeps IDs unique across bridges and reconnects
within one server run, which the trace report needs to match bridge records to server records.
(i32 IDs allow 127 connections per server run and 16.7 million calls per connection, far beyond
a test run.)

If the bridge gets no hello within `HELLO_WAIT`, or the magic is wrong, it fails with a message
saying the server is probably not built with `TRANSPORT=tcp2`. That catches a mismatched build,
since an old TCP server accepts the connection but never sends anything.

**Call (bridge → server):** `id` = the bridge's next ID (base, base + 1, ...), body =
`pack([U8s(function name), parameters...])`. This is today's call without the ID parameter,
since the ID is in the header.

**Result (server → bridge):** the same `id`, body = one status byte, then `pack(results)` when
the status is OK. These statuses are used:

| Status | When |
|---|---|
| OK | the handler returned results |
| FAILED | the handler ran and failed (e.g. wrong parameter types) |
| ERROR | the call couldn't be run: malformed body, unknown function, or `request_id` |

The server doesn't check IDs. It only copies the call's ID into the result. The IDs exist to
match results to calls and for tracing.

## 6. One request

1. **Bridge:** B1, then writes the call frame, then B2.
2. **Reader:** reads the whole frame, stamps S1, pushes `Job { conn, id, body, received }`.
3. **Worker:** takes the job (ASSIGNED). It checks `conn.alive` and skips the job if the
   connection is gone. Otherwise it unpacks the call, checks the name, and runs the handler
   through `run_call` (S2 and S3).
4. **Worker:** packs the reply (S4 when the frame starts going out), locks `conn.writer`, writes
   the frame, unlocks (S5).
5. **Bridge:** reads the result frame (B4 = B5), checks the ID and unpacks it as today.

## 7. When things go wrong

| What | Server | Bridge |
|---|---|---|
| bridge disconnects or dies | reader gets EOF or an error, sets `alive = false`, exits. Queued jobs for it are skipped. | – |
| server stops or restarts | (the connection is gone) | the read fails: close, reconnect, resubmit once (below) |
| result write fails or blocks for `WRITE_TIMEOUT` | the worker sets `alive = false` and shuts the stream down, which also ends the reader | as above |
| malformed frame (length too big) | the reader closes the connection | as above |
| no result within `CALL_TIMEOUT` | – | closes the connection (it's out of step now) and returns `Timeout`; no resubmit |
| bridge can't connect | – | returns `Io`, so NBD gets EIO. The next call tries to connect again. |

**Resubmitting.** When the connection breaks during a call, the bridge reconnects (getting a new
hello and a new base) and sends the same call once more with a new ID. That's safe because NBD
reads, writes and flushes are idempotent: running a write twice leaves the same bytes. If the
second try also fails, the call returns the error.

The server's reader has no read timeout: a connection may sit idle for as long as the bridge has
no requests. A peer that vanishes without closing (its VM loses power) leaves a reader blocked
until the server stops. That's acceptable here; TCP keepalive would fix it (section 11).

## 8. Code layout

```
src/transport.rs                                 picks tcp, udp or tcp2 by feature
src/transport/tcp2.rs                            new: frames and hello, with tests
src/server/rpc_runtime_server.rs                 shared core, as now; Queue moves here
src/server/rpc_runtime_server/serve_tcp2.rs      new: accept loop, readers, workers
src/client/rpc_runtime_client/call_tcp2.rs       new: Link for tcp2
```

`Cargo.toml` gets a `tcp2` feature next to `udp`. Turning both on is a `compile_error!`. The
`tcp` front ends are picked when neither is on. As with `udp.rs`, `tcp2.rs` is also built for
`cargo test`, so its tests run in every build.

`requests.rs` (the request table) isn't used by tcp2: there are no progress states to report,
because nothing asks.

**`tcp2.rs`:**

```rust
pub const MAX_MESSAGE: usize = 64 << 20;
pub const HELLO_WAIT: Duration = Duration::from_secs(10);
pub fn id_base(conn: u32) -> i32;  // conn * 2^24, wrapping to 1 after 127
pub fn send_frame(stream: &mut impl Write, id: i32, body: &[u8]) -> io::Result<()>;
// Ok(None) on a clean EOF between frames; an error on EOF inside a frame.
pub fn recv_frame(stream: &mut impl Read) -> io::Result<Option<(i32, Vec<u8>)>>;
pub fn send_hello(stream: &mut impl Write, base: i32) -> io::Result<()>;
// Called with HELLO_WAIT. Leaves the read timeout at wait; the caller sets the next one.
pub fn recv_hello(stream: &mut TcpStream, wait: Duration) -> io::Result<i32>;
```

**Client `Link`** (same interface as the other front ends):

```rust
pub(super) struct Link {
    addr: SocketAddr,
    stream: Option<TcpStream>, // None until connected, and after a failure
    next_id: i32,
}
// open(host, port): connects now (trying each address), so a missing or mismatched server
//   shows up when the bridge starts. After a failure it reconnects on the next call.
// exchange(&mut self, name, args, trace) -> Result<Box<[Param]>, RpcError>
```

`nbd_bridge.rs` and `client.rs` don't change.

## 9. Tracing

The transport byte in the trace file header becomes 2 for tcp2. The record formats stay the same.

| Point | tcp2 meaning |
|---|---|
| C0 | `call_traced()` called (every transport) |
| B1 | the call frame starts going out (after packing) |
| B2, B3 | the call frame is written (B3 = B2: nothing is accepted separately) |
| B4, B5 | the result frame is read (B5 = B4: there is no ack), before unpacking |
| C1 | the results are unpacked and written out (every transport) |
| S1 CALL_RECEIVED | the reader has the whole frame |
| ASSIGNED (8) | a worker took the job off the queue |
| S2, S3 | handler start, done |
| S4 RESULT_START | the result frame starts going out (after packing) |
| S5 RESULT_SENT | the result frame is written |

`heartbeats` is always 0. There is no ACK_RECEIVED or QUEUED event.

**In `trace_report.py`:**

- Metric 0 (encode, C0 → B1) and metric 6 (decode, B5 → C1) are the bridge packing and unpacking,
  the same under every transport since bridge trace version 2.
- Metric 3 is "3 pack reply", as for UDP.
- Metric 5 is always 0.
- Per operation it adds **queue wait** (ASSIGNED − S1, server clock) and **send call** (B2 − B1,
  bridge clock).
- The clock check uses flushes, whose call and reply frames are both tiny:
  ((S1 − B1) − (B4 − S4)) / 2. fio on the raw device sends no flushes, so without them it compares
  the median read call frame (B1 → S1) with the median write result frame (S4 → B4), also tiny.

## 10. Constants

| Name | Value | What |
|---|---|---|
| workers | `(cores - 1).max(2)` | as today's TCP server |
| `MAX_MESSAGE` | 64 MiB | largest frame body |
| `HELLO_WAIT` | 10 s | bridge waits this long for the hello |
| `WRITE_TIMEOUT` | 10 s | a worker gives up writing a result to a bridge that isn't reading |
| `CALL_TIMEOUT` | 60 s | as today |

## 11. Not in this step

- **More than one call in flight per bridge.** This is the next big win: in udp1, fio waited about
  85 ms per I/O, while the RPC took about 4 ms, because the bridge sends one call at a time while
  fio keeps 16 outstanding. The frames already carry IDs and the server already runs calls in
  parallel, so only the bridge needs to change. Then the per-connection queue should be bounded.
- TCP keepalive, to notice a bridge that vanished without closing.
- Faster packing: unpacking a write takes about 1.1 ms on the server, and packing a read reply
  about 0.8 ms, under every transport.
- Encryption or authentication, as today.

## 12. Build order

1. `tcp2.rs`: frames and hello, with tests (round trip over localhost, an oversized length, EOF
   inside a frame, a wrong magic).
2. The `tcp2` feature, `serve_tcp2.rs` and `call_tcp2.rs`. Test locally, memory-capped: the client
   test (`size=16`), qemu-io, two bridges at once, and a server restart in the middle of a run
   (the bridge must reconnect and resubmit).
3. Tracing (transport byte 2, the B and S points above), `trace_report.py`, and `TRANSPORT=tcp2`
   in the scripts. A traced local run.
4. A traced run on the VMs, compared with traced4 (TCP) and udp1 (UDP).
