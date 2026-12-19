# Trace points

Where each timestamp is taken, under each transport, and where the packing and unpacking (the stubs in `src/stubs.rs`) runs between them. The points are the same for both wire formats (escape and length, see [readme.md](readme.md)); only how long packing takes changes. How tracing works and how to run it: [testing.md](testing.md). Design details: [udp_design.md](udp_design.md) section 10, [tcp2_design.md](tcp2_design.md) section 9.

## Bridge points (B#, bridge clock)

| Point | TCP | UDP | tcp2 |
|---|---|---|---|
| B0 | NBD request header read | same | same |
| B1 | `request_id` started (before connecting) | first REQUEST_ID packet sent | the call frame starts going out (after packing) |
| B2 | connected, the call starts going out (before packing) | first call piece about to go out (before packing) | the call frame is written |
| B3 | last heartbeat starts going out | the call accepted (its final ack, or a reply piece) | = B2 |
| B4 | whole response read (after unpacking) | whole result received (before unpacking) | result frame read (before unpacking) |
| B5 | ack written | final result ack sent | = B4 (no ack) |
| B6 | NBD reply written to the kernel | same | same |

## Server points (S#, server clock)

| Point | TCP | UDP | tcp2 |
|---|---|---|---|
| S1 CALL_RECEIVED | whole call read | last call piece in | reader has the whole frame |
| QUEUED (7) | – | main thread queued the ID | – |
| ASSIGNED (8) | – | a worker took it and sent READY | a worker took the job off the queue |
| S2 HANDLER_START | just before the handler | same | same |
| S3 HANDLER_DONE | the handler returned | same | same |
| S4 RESULT_START | the heartbeat that collects the result read (before packing) | first result piece about to go out (after packing) | result frame starts going out (after packing) |
| S5 RESULT_SENT | the result reply written | last result piece sent the first time | result frame written |
| ACK_RECEIVED (6) | ack read | final result ack in | – |
| UNPACK_CALL (9) | a duration: unpacking the call | same | same |
| PACK_REPLY (10) | a duration: building the reply (status byte + pack) | same | same |

UNPACK_CALL and PACK_REPLY, and the bridge record's `pack_ns` and `unpack_ns`, came with trace version 2. Older runs (traced4, udp1, tcp2-1) don't have them.

## Metrics

| # | Metric | From → to | Clock(s) |
|---|---|---|---|
| 1 | request | B1 → S2 | both VMs |
| 2 | handler | S2 → S3 | server |
| 3 | idle (TCP) / pack reply (UDP, tcp2) | S3 → S4 | server |
| 4 | return | S4 → B4 | both VMs |
| 5 | ack | B4 → B5 | bridge |

## Where the stubs run

| Stub work | Where | TCP | UDP | tcp2 |
|---|---|---|---|---|
| `to_params`: arguments → Params (copies a write's data) | bridge | before B1 (in no metric) | before B1 | before B1 |
| **pack the call** | bridge | **1 request** (after B2) | **1 request** (after B2) | before B1 (in no metric) |
| **unpack the call** | server | **1 request** (S1 → S2) | **1 request** (S1 → S2) | **1 request** (S1 → S2, with the queue wait) |
| file stubs (`read_stub`, `write_stub`): match the params, no copying | server | 2 handler | 2 handler | 2 handler |
| **pack the reply** (`ok_reply`) | server | **4 return** (S4 → S5, once the heartbeat arrives) | **3 pack reply** | **3 pack reply** |
| **unpack the reply** | bridge | **4 return** (before B4) | after B5 (in no metric) | after B5 (in no metric) |
| `write_from`: Params → the caller's buffer (copies a read's data) | bridge | after B5 (in no metric) | after B5 | after B5 |

TCP also packs and unpacks its small `request_id`, heartbeat and ack messages, inside metrics 1, 3 and 5; those are tiny and not counted below.

## Pack total and transfer (trace version 2)

**Pack total**: the four bold steps above, each timed on its own machine and added up: bridge pack + server unpack + server pack + bridge unpack. It's a separate number, not a stage, since the steps sit in different metrics under each transport. The clocks don't matter, as each part is a duration on one machine. `trace_report.py` prints it and its four parts per operation, a table of it by request size, and plots that as `trace_pack_size.png`.

**Transfer**: the call's and the reply's trips between the VMs, with the packing inside them taken out, so they mean the same under every transport:

| | Call trip | Reply trip |
|---|---|---|
| TCP | (S1 − B2) − bridge pack | (B4 − S4) − server pack − bridge unpack |
| UDP | (S1 − B2) − bridge pack | B4 − S4 |
| tcp2 | S1 − B1 | B4 − S4 |

These use both VMs' clocks, so they carry the clock bound. TCP's call trip still includes the server accepting a new connection; that is part of how TCP sends a call. For older traces the report prints the trips as they are and says what else is inside.

Only one request is on the server at a time in these tests: the bridge sends one call at a time, and the traced test uses one client. None of the requests in traced4, udp1 or tcp2-1 overlapped between S1 and S5, so pack times aren't inflated by workers competing for the CPU.
