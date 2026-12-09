# UDP transport: design spec

Status: built (steps 1-4 of section 13); not yet run on the VMs. Built with `cargo build --release --features udp`; plain
`cargo build` stays TCP. Only the bridge ↔ server hop changes. The kernel ↔ bridge NBD link stays
TCP on localhost.

Diagrams: `diagrams/udp_runtime.drawio` (threads, sockets, queue), `diagrams/udp_request_sequence.drawio`
(one write with lost packets), `diagrams/udp_ports.drawio` (why one port per worker, and the window).

## 1. The idea in one paragraph

The server has a **main thread** on the well-known port (8080) that only handles tiny packets:
it hands out request IDs and answers heartbeats. The real work is done by a **fixed pool of
workers**, each with **its own UDP socket and port**. A request ID goes into a queue; the
worker that takes it tells the client "send your call to my port", receives the call in pieces,
runs the function, and sends the result back in pieces from the same socket. Because each worker
socket carries one request at a time, it has its own OS receive buffer, and putting the pieces
back together only ever involves one message. No OS settings are changed.

What goes away compared to TCP: the TCP handshake per step, ACCEPTED as a separate reply, the
heartbeat that collects the result (and the idle time waiting for it), and the separate RPC ack.

## 2. Sockets and threads

**Server**

| Thread | Socket | Does |
|---|---|---|
| main (1) | UDP `0.0.0.0:<port>` (8080) | REQUEST_ID → new ID, queue it, reply ID. HEARTBEAT → reply STATUS from the request table. Never runs a function, never blocks on anything but `recv_from`. |
| worker (`WORKERS`, 32) | UDP `0.0.0.0:<port + 1 + n>` (8081–8112), bound at startup | Takes the next job from the queue, sends READY, receives the call, runs it, sends the result, goes back to the queue. Owns its clone of the state, as today. |

Workers mostly wait on the network, so there are more of them than cores. If a worker port is
taken at startup, the server exits with an error naming the port.

The **queue** is a `Mutex<VecDeque<Job>>` plus a `Condvar`: idle workers sleep on the condvar,
the main thread pushes and wakes one. `Job = { id, client token, counter, client address, queued_at }`.

**Client (bridge or test client)**

One UDP socket per `RpcClient`, bound to `0.0.0.0:0` at `new()` and kept for its whole life. One
thread: it sends, then waits with a read timeout, and sends a heartbeat when a wait times out.
`call()` becomes `&mut self` (TCP too), so the compiler guarantees one call at a time on the socket.

The client picks a random 32-bit **client token** at `new()`. It identifies this client in every
packet, and with a per-client **counter** (1, 2, 3, … one per call) lets the server recognise a
repeated REQUEST_ID.

`new()` checks the server is there by sending HEARTBEAT for id −1 to each resolved address until
one answers with STATUS (ERROR is the expected answer), resending every 50 ms, up to 10 s.

## 3. Packet format

Every datagram starts with a 12-byte header, big-endian like the rest of the protocol:

| Offset | Type | Field |
|---|---|---|
| 0 | u8 | version = 1 (anything else is dropped) |
| 1 | u8 | kind |
| 2 | u16 | 0 (spare) |
| 4 | u32 | client token |
| 8 | i32 | request ID, −1 when there isn't one yet |

Then a body by kind:

| Kind | Name | Direction | Body |
|---|---|---|---|
| 1 | REQUEST_ID | client → main | counter u32 |
| 2 | ID | main → client | counter u32 (the ID is in the header) |
| 3 | HEARTBEAT | client → main | none |
| 4 | STATUS | main → client | status u8, port u16 (only for READY, else 0) |
| 5 | READY | worker → client | counter u32, port u16 |
| 6 | DATA | both ways | piece u32, count u32, then up to `PIECE` bytes |
| 7 | ACK | both ways | next u32, bitmap u64, window u16, count u32 |

A datagram that is too short for its kind, or has an unknown kind, is dropped. The largest
datagram is 12 + 8 + 1400 = 1420 bytes, plus 28 bytes of IP and UDP headers: 1448, under the 1500-byte
MTU, so the network never fragments it.

STATUS values, added to the status bytes in `stubs.rs`:

| Value | Meaning |
|---|---|
| 1 ERROR | unknown ID (never issued, already finished, or the server restarted) |
| 3 IN_PROGRESS | the call has arrived and is running, or its result is being sent |
| 5 QUEUED (new) | waiting for a free worker |
| 6 READY (new) | a worker is waiting for the call on `port` |

## 4. The two messages

Exactly the bodies TCP sends today, so the shared code parses them the same way:

- **Call** (client → worker): `pack([U8s(name), I32(id), args...])`
- **Reply** (worker → client): one status byte, then `pack(results)` for OK. OK, FAILED (the
  function ran and failed), or ERROR (unknown function, or the ID in the call doesn't match the
  header).

Each is cut into pieces of `PIECE` bytes; `count` is the number of pieces (an empty message is
one piece of 0 bytes). A receiver refuses a `count` above `MAX_MESSAGE / PIECE + 1` (64 MiB).

## 5. Pieces, window and acks

Both directions work the same way: the side with the message is the **sender**, the other the
**receiver**.

**Receiver.** Keeps `next` (every piece below it has arrived) and which later pieces arrived.
It sends an ACK:
- after every `ACK_EVERY` (8) new pieces,
- as soon as the last missing piece arrives (the **final ack**),
- when a piece arrives out of order or twice (the sender is probably resending),
- when nothing has arrived for `RESEND` while the message is incomplete.

ACK fields: `next`; `bitmap`, bit *i* set = piece `next + 1 + i` has arrived; `window`, the
number of pieces from `next` on that the sender may have out (fixed at `WINDOW` for now; the
field lets the receiver shrink it later); `count`, echoed.

**Sender.** May send piece *p* only when `p < next + window`. Both sides assume `WINDOW` until
the first ACK. If an ACK doesn't move `next` within the resend timeout, it resends every piece in
`[next, next + window)` that the bitmap doesn't show. The timeout starts at `RESEND` (5 ms),
doubles each time it fires with no progress (up to 100 ms), and resets on progress.

**Fast resend.** The timeout is for when acks stop coming. When an ACK arrives whose bitmap shows
later pieces got through but `next` hasn't moved, the pieces below the highest one shown are
missing, not just slow: the sender resends them right away, without waiting for the timer. Each
piece is fast-resent at most once; if that copy is lost too, the timer covers it. On a network
with a 150 µs round trip this turns a lost piece's cost from 5 ms into about one round trip.

**Why 32 pieces.** The window must fit the receive buffer, which stays at its default size
(about 208 KB; check `sysctl net.core.rmem_default` on the VMs). The kernel charges each datagram
more than its size (its "truesize": 2–4 KB for a 1420-byte datagram, depending on the network
driver), so 32 × 4 KB = 128 KB fits with room to spare. One worker socket carries one request,
so there's no budget to share between clients. In-flight data is 32 × 1400 = 44.8 KB per round
trip, which is about 300 MB/s per request at a 150 µs round trip.

**Stale DATA rule.** A DATA packet for a message the receiver isn't currently receiving (an old
ID, or one already complete) gets an ACK with `next = count`, built from the packet alone. This
is how a lost final ack is recovered after the receiver has moved on: the sender's resend is
answered and it stops. The ACK goes back to the address the DATA came from, which may not be the
peer the receiver is talking to now (a worker can get the previous job's leftovers).

## 6. One request, normal path

| # | Packets | Notes |
|---|---|---|
| 1 | client → main: REQUEST_ID (counter 17) | B1 |
| 2 | main: new ID 1042, table entry Queued, push a job, wake a worker; → client: ID 1042 | server event QUEUED |
| 3 | worker 7 takes the job: table → Assigned(port 8088); → client: READY (17, port 8088) | server event ASSIGNED. If 1042 was queued behind busy workers, this comes later. |
| 4 | client → worker 7: call in pieces; worker acks; final ack | B2 at the first piece, B3 at the final ack (the call is accepted); server event CALL_RECEIVED |
| 5 | worker: table → Running; runs the function | HANDLER_START, HANDLER_DONE |
| 6 | worker → client: reply in pieces; client acks; final ack | RESULT_START at the first piece; B4 when complete; B5 when the final ack is sent |
| 7 | worker: final ack in → remove 1042 from the table → back to the queue | ACK_RECEIVED |

The client may get READY before ID: they come from different sockets. Both carry the counter, so
either one tells the client its ID. The call goes to the server's IP (the one the client already
sends to) at READY's port, whether the port came in READY or in a STATUS reply.

While it waits (steps 2–6), the client heartbeats the main port **whenever 50 ms pass with no
progress**: no ID or READY yet, no ack moving `next`, no new result piece.

## 7. What happens when a packet is lost

| Lost | Noticed by | Recovery |
|---|---|---|
| REQUEST_ID, or its ID reply | client: no ID or READY within 50 ms | Resend REQUEST_ID with the **same counter**. The main thread keeps `(token, counter) → ID` until the request is removed, and answers with the same ID. |
| READY | client: no READY within 50 ms | Heartbeat; STATUS READY carries the port. The worker waits up to `CALL_WAIT` (1 s) for the first piece before giving up. |
| A call piece | worker: gap in the pieces | ACK with the bitmap; the client resends the gap at once (fast resend). |
| A call ack (not the final one) | client: resend timeout | The client resends; the worker re-acks (a piece arriving twice). |
| The final call ack | client: resend timeout | The worker may already be running the function and not reading. Either of two things tells the client the call arrived: its 50 ms heartbeat gets IN_PROGRESS, or a result piece for this ID arrives. It stops resending and waits for (or starts taking) the result. The resent pieces sit in the worker's buffer and get the stale DATA rule later. |
| A result piece or ack | the usual gap, resend | as for the call |
| The final result ack | worker: resend timeout | The client's next call or its idle socket gets the resent piece and answers by the stale DATA rule. |
| Everything (the client vanished) | worker: no progress for `GIVE_UP` (2 s) | The worker removes the entry and goes back to the queue. |
| Everything (the server vanished) | client: no answer to heartbeats for `SERVER_SILENT` (10 s) | `RpcError::Io` (timed out), as a dead TCP server gives today. |

If the client gets STATUS ERROR for its ID, the call fails with `RpcError::Rejected` (for
example, the server restarted). A call still running after `CALL_TIMEOUT` (60 s) fails with
`RpcError::Timeout`, as today.

A REQUEST_ID repeated after its request has finished gets a new ID. Its worker sends a READY
that the client ignores (wrong counter) and gives up after `CALL_WAIT`. That is wasted but
harmless.

## 8. Request table states

The table keeps one entry per ID from REQUEST_ID until the result's final ack (or give-up). Under
UDP it holds state only: the result stays with the worker that sends it.

| State | Set by | Heartbeat answer |
|---|---|---|
| Queued | main, at REQUEST_ID | QUEUED |
| Assigned(port) | worker, when it takes the job | READY + port |
| Running | worker, when the whole call has arrived | IN_PROGRESS |
| Sending | worker, when the function returns | IN_PROGRESS |
| (removed) | worker, at the final ack or give-up | ERROR |

Each entry also keeps the client token and counter, so removing it removes the
`(token, counter) → ID` entry used for repeated REQUEST_IDs. `Progress` grows `Queued` and `Assigned(port)`. `Done(results)` and `Failed` stay for TCP, which
stores the result for a heartbeat to collect.

## 9. Code layout

```
src/transport.rs            picks tcp or udp (the udp feature)
src/transport/tcp.rs        as now
src/transport/udp.rs        new: packets, pieces, window (below)
src/server/rpc_runtime_server.rs                 shared core: RpcServer::new/link, slots, dispatch, run_call
src/server/rpc_runtime_server/serve_tcp.rs       today's accept loop, call(), heartbeat()
src/server/rpc_runtime_server/serve_udp.rs       main thread, queue, workers
src/server/requests.rs                           + Queued, Assigned(port)
src/client/rpc_runtime_client.rs                 shared: RpcClient, CallTrace, RpcError, call()
src/client/rpc_runtime_client/call_tcp.rs        Link: today's request_id / call / heartbeat steps
src/client/rpc_runtime_client/call_udp.rs        Link: the UDP steps (sections 6 and 7)
```

The `udp` feature chooses `serve_tcp` or `serve_udp` and `call_tcp` or `call_udp`. The front ends are
child modules of the runtimes, so they can use the runtimes' private fields without making them public.
On the client, each front end provides a `Link` with `open(host, port)` and
`exchange(&mut self, name, args, trace) -> Result<results, RpcError>`.

**Shared core.** `run_call(&self, state, id, name, args) -> Progress` writes HANDLER_START, runs
`dispatch`, writes HANDLER_DONE and returns Done or Failed. The TCP side stores it in the table;
the UDP side sends it.

**`udp.rs`**: no knowledge of the RPC protocol beyond the header.

```rust
pub struct Header { pub client: u32, pub id: i32 }
pub struct Ack { pub next: u32, pub bitmap: u64, pub window: u16, pub count: u32 }
impl Ack { pub fn stale(count: u32) -> Ack; }          // the stale DATA rule's answer

pub enum Packet<'a> {
    RequestId { counter: u32 },
    Id { counter: u32 },
    Heartbeat,
    Status { status: u8, port: u16 },
    Ready { counter: u32, port: u16 },
    Data { piece: u32, count: u32, bytes: &'a [u8] },   // borrows the receive buffer
    Ack(Ack),
}

pub fn encode(header: Header, packet: &Packet, out: &mut Vec<u8>);
pub fn decode(datagram: &[u8]) -> Option<(Header, Packet<'_>)>;
pub fn send_packet(socket: &UdpSocket, to: SocketAddr, header: Header, packet: &Packet) -> io::Result<()>;
// Waits up to timeout for one well-formed datagram. Ok(None) means it timed out.
pub fn recv_packet<'a>(socket: &UdpSocket, buf: &'a mut [u8], timeout: Duration)
    -> io::Result<Option<(SocketAddr, Header, Packet<'a>)>>;

// One message going out. No I/O: says what to send, learns from acks. Time is passed in.
impl Outgoing {
    pub fn new(body: Vec<u8>, now: Instant) -> Outgoing;
    pub fn due(&mut self, now: Instant) -> Vec<u32>;     // fast resends, timer resends, new pieces
    pub fn piece(&self, i: u32) -> Packet<'_>;
    pub fn on_ack(&mut self, ack: Ack, now: Instant);
    pub fn done(&self) -> bool;
    pub fn timer(&self) -> Instant;                      // when the resend timer fires
    pub fn idle(&self, now: Instant) -> Duration;        // time since the last progress
}

// One message coming in. No I/O: takes pieces, says when to ack.
impl Incoming {
    pub fn new() -> Incoming;
    pub fn on_data(&mut self, piece: u32, count: u32, bytes: &[u8]) -> bool;  // true = ack now
    pub fn ack(&mut self) -> Ack;
    pub fn started(&self) -> bool;
    pub fn done(&self) -> bool;
    pub fn into_body(self) -> Vec<u8>;
}

// Blocking helpers for workers, which talk to one peer about one ID at a time.
pub fn send_message(socket: &UdpSocket, peer: SocketAddr, header: Header, body: Vec<u8>)
    -> io::Result<()>;   // until the final ack, or GIVE_UP without progress
pub fn recv_message(socket: &UdpSocket, peer: SocketAddr, header: Header, first_wait: Duration)
    -> io::Result<Vec<u8>>;   // until complete; first_wait = CALL_WAIT
```

The client doesn't use `send_message`/`recv_message`: its loop also has to heartbeat and read
STATUS packets, so it drives `Outgoing`/`Incoming` and `recv_packet` itself.

`Outgoing` and `Incoming` do no I/O, so they get the project's first unit tests: lost, repeated
and reordered pieces and acks, fed in by hand.

**Testing loss on purpose.** An environment variable `RCP_UDP_DROP=0.05` makes `udp.rs` drop
that fraction of the packets it sends, for checking recovery locally (with `size=16`, as usual on
the laptop). On the VMs `tc qdisc add dev <if> root netem loss 1%` does the same without code.

## 10. Tracing

Same record formats; the spare byte in the trace file header records the transport (0 TCP,
1 UDP) so `trace_report.py` knows which meanings apply.

| Point | TCP (now) | UDP |
|---|---|---|
| B1 | request_id started | first REQUEST_ID sent |
| B2 | call starts going out | first call piece sent (after READY) |
| B3 | last heartbeat goes out | final call ack received (accepted) |
| B4 | whole response read | whole result received |
| B5 | ack written | final result ack sent |
| QUEUED (new, 7) | – | main thread queued the ID |
| ASSIGNED (new, 8) | – | a worker took it and sent READY |
| S1 CALL_RECEIVED | call read | last call piece in |
| S2, S3 | handler start, done | same |
| S4 | the heartbeat that collects the result | first result piece goes out (renamed RESULT_START) |
| S5 | result written | last result piece sent the first time |
| ACK_RECEIVED | ack read | final result ack in |

Metrics keep their definitions. Since bridge trace version 2, the call's arguments are packed
before B1 and the reply unpacked after B5, under TCP too, and the report adds metric 0 (encode,
C0 → B1) and metric 6 (decode, B5 → C1); see testing.md. Under UDP, metric 3 (S4 − S3) has no heartbeat wait in it: it
is the worker packing the reply before the first piece goes out, so the report calls it
**3 pack reply** (TCP packs inside metric 4; compare reads by metrics 3 + 4). The report adds
**queue wait** = ASSIGNED − QUEUED (server clock) and **send call** = S1 − B2 (both clocks) per
operation. `heartbeats` counts heartbeats sent while waiting. The clock check uses the two
one-packet trips: REQUEST_ID (B1 → QUEUED) out and READY (ASSIGNED → B2) back.

Scripts: `TRANSPORT=udp` (scripts/config.sh) builds the server and the bridges with the feature,
and `scripts/run_traced_test.sh TAG udp` runs a whole traced test over UDP.

## 11. Constants (starting values, to tune with traces)

| Name | Value | What |
|---|---|---|
| `WORKERS` | 32 | worker threads and sockets |
| `PIECE` | 1400 B | data per DATA packet |
| `WINDOW` | 32 pieces | pieces out before an ack |
| `ACK_EVERY` | 8 pieces | receiver acks this often |
| `RESEND` | 5 ms, doubling to 100 ms | resend timeout (gaps an ACK shows are resent at once, see fast resend) |
| `HEARTBEAT` | 50 ms | client heartbeat after this long without progress |
| `CALL_WAIT` | 1 s | worker waits this long for the first call piece |
| `GIVE_UP` | 2 s | worker gives up on a silent client |
| `SERVER_SILENT` | 10 s | client gives up on a silent server |
| `CALL_TIMEOUT` | 60 s | as today |

## 12. Not in this step

- More than one call in flight per bridge (the parallel bridge). The header already carries
  the ID and the dedup key is `(token, counter)`, so it can be added without changing the format.
- `sendmmsg`/`recvmmsg` to send several pieces per system call, and larger pieces with jumbo
  frames.
- Changing the window while running (the ACK field is there).
- Encryption or authentication: anyone who can reach the ports can send packets, the same as
  with TCP today.

## 13. Build order

1. Split the server and client runtimes into the shared core plus the TCP front-ends, and make
   `call()` take `&mut self` (the bridge and test client pass `&mut RpcClient`). No behaviour
   change; check with the local test and a traced VM run.
2. `udp.rs`: the packet codec, `Outgoing`, `Incoming`, with unit tests.
3. `serve_udp.rs` and `call_udp.rs`; local test with `--features udp`, then with `RCP_UDP_DROP`.
4. Tracing changes and `trace_report.py`; traced UDP run on the VMs; compare with the TCP run.
