// Request timeline tracing, switched on with --trace <file> on the server and the NBD bridge.
// See testing.md ("Planned: request timeline metrics") for what each timestamp means.
//
// Overhead is kept off the hot path:
//   - Hot path: read the clock, lock, push one fixed-size record into a pre-allocated buffer, unlock.
//     No allocation, no formatting, no I/O. With tracing off, each trace point is one check.
//   - A writer thread wakes every second (or as soon as a buffer fills), takes the full buffers,
//     and appends them to the file as raw bytes. The lock is held only to move buffers around.
//   - If every buffer is full, records are dropped (and counted in the file) rather than
//     making the hot path wait.
//
// File format (all numbers little-endian):
//   header: "RCPTRACE" (8 bytes), version u16, kind u8 (1 = server, 2 = bridge),
//           transport u8 (0 = TCP, 1 = UDP, 2 = tcp2), record size u16,
//           encoding u8 (0 = escape, 1 = length; 0 in files from before it was recorded),
//           storage u8 (server files: 1 = memory, 2 = file, see shared_state.rs; 0 in bridge files,
//           since the bridge has no storage, and in files from before it was recorded, when the
//           server always kept its data in memory)                              = 16 bytes
//   Version 2 added the server's UNPACK_CALL and PACK_REPLY events and the bridge record's pack_ns
//   and unpack_ns. Version 3 added the bridge record's call_bytes, reply_bytes and j_count.
//   then blocks, one per write: record count u32, records dropped since the last block u32,
//           then that many records.
// scripts/trace_report.py reads these files.

use std::fs::File;
use std::io::{self, Write};
use std::mem;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"RCPTRACE";
const VERSION: u16 = 3;
// Buffers per process: one filling, one being written, two spare.
const BUFFERS: usize = 4;
const WRITE_INTERVAL: Duration = Duration::from_secs(1);

// Wall-clock nanoseconds since the Unix epoch. Comparable across machines whose clocks are synced.
pub fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

// A fixed-size record that writes itself as little-endian bytes.
pub trait Record: Copy + Send + 'static {
    const KIND: u8;
    const SIZE: usize;
    // Records per buffer.
    const CAPACITY: usize;
    fn encode(&self, out: &mut Vec<u8>);
}

// ---- Server: one record per event ----

// Which transport this build uses, recorded in the file header so trace_report.py knows what
// the event kinds below mean.
// 0 = TCP, 1 = UDP, 2 = tcp2.
const TRANSPORT: u8 = if cfg!(feature = "udp") {
    1
} else if cfg!(feature = "tcp2") {
    2
} else {
    0
};

// Event kinds (S1..S5 in testing.md, plus the ack). Where the transports differ, each is given.
// tcp2 is like UDP for S4 and S5, but with one frame instead of pieces (tcp2_design.md section 9).
pub const CALL_RECEIVED: u8 = 1; // S1: the whole call, data included, has been read
pub const HANDLER_START: u8 = 2; // S2: just before the handler runs
pub const HANDLER_DONE: u8 = 3; // S3: the handler returned (taken before the result is stored or sent)
// S4. TCP: the heartbeat that collects the result has been read.
//     UDP: the first piece of the reply is about to go out. tcp2: the result frame is.
pub const RESULT_START: u8 = 4;
// S5. TCP: the reply with the result has been written.
//     UDP: the last piece of the reply has gone out (the first time; resends don't count).
//     tcp2: the result frame has been written.
pub const RESULT_SENT: u8 = 5;
// TCP: the client's ack has been read. UDP: the reply's last piece has been acked. tcp2: no ack.
#[cfg_attr(feature = "tcp2", allow(dead_code))]
pub const ACK_RECEIVED: u8 = 6;
// UDP only: the main thread queued the request (its REQUEST_ID had arrived).
#[cfg_attr(not(feature = "udp"), allow(dead_code))]
pub const QUEUED: u8 = 7;
// UDP and tcp2: a worker took the request off the queue (UDP: and is about to send READY).
#[cfg_attr(not(any(feature = "udp", feature = "tcp2")), allow(dead_code))]
pub const ASSIGNED: u8 = 8;
// Durations, not times: for these two, t_ns is how long the step took, in ns. The same under every
// transport. (Since trace version 2.)
pub const UNPACK_CALL: u8 = 9; // the server unpacking the call (stubs.rs unpack)
pub const PACK_REPLY: u8 = 10; // the server building the reply: the status byte + pack(results)

#[derive(Clone, Copy)]
pub struct ServerEvent {
    pub req_id: i32,
    pub kind: u8,
    pub t_ns: u64,
}

impl Record for ServerEvent {
    const KIND: u8 = 1;
    const SIZE: usize = 16;
    const CAPACITY: usize = 64 * 1024; // 1 MiB per buffer
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.req_id.to_le_bytes());
        out.extend_from_slice(&[self.kind, 0, 0, 0]);
        out.extend_from_slice(&self.t_ns.to_le_bytes());
    }
}

// ---- Bridge: one record per NBD request ----

// b holds B0..B6:
//   B0 NBD request header read          B4 whole RPC response read
//   B1 request_id started (before connecting)   B5 ack written
//   B2 call frame starts going out (connected)  B6 NBD reply written to the kernel
//   B3 last heartbeat frame starts going out (connected)
#[derive(Clone, Copy, Default)]
pub struct BridgeRecord {
    pub cookie: u64,
    pub offset: u64,
    pub b: [u64; 7],
    pub req_id: i32, // -1 if the RPC never got a request ID
    pub length: u32,
    pub heartbeats: u16,
    pub error: u16, // the NBD error sent back, 0 = success
    pub op: u8,     // the NBD command: 0 read, 1 write, 3 flush
    pub pack_ns: u32,   // how long packing the call took
    pub unpack_ns: u32, // how long unpacking the reply's results took
    pub call_bytes: u32,  // the packed call's size, as sent (stubs.rs pack; the transport's framing not included)
    pub reply_bytes: u32, // the reply's size, as received: the status byte + the packed results
    // J bytes in the block: the data written, or the data a read returned. Only counted when the
    // bridge runs with --sizes (NOT_COUNTED otherwise), after B6, so outside every metric.
    pub j_count: u32,
}

pub const NOT_COUNTED: u32 = u32::MAX;

impl Record for BridgeRecord {
    const KIND: u8 = 2;
    const SIZE: usize = 108;
    const CAPACITY: usize = 32 * 1024; // about 3 MiB per buffer
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.cookie.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        for t in self.b {
            out.extend_from_slice(&t.to_le_bytes());
        }
        out.extend_from_slice(&self.req_id.to_le_bytes());
        out.extend_from_slice(&self.length.to_le_bytes());
        out.extend_from_slice(&self.heartbeats.to_le_bytes());
        out.extend_from_slice(&self.error.to_le_bytes());
        out.extend_from_slice(&[self.op, 0, 0, 0]);
        out.extend_from_slice(&self.pack_ns.to_le_bytes());
        out.extend_from_slice(&self.unpack_ns.to_le_bytes());
        out.extend_from_slice(&self.call_bytes.to_le_bytes());
        out.extend_from_slice(&self.reply_bytes.to_le_bytes());
        out.extend_from_slice(&self.j_count.to_le_bytes());
    }
}

// ---- The tracer: buffer pool, writer thread, file ----

struct Pool<R> {
    current: Vec<R>,
    full: Vec<Vec<R>>,
    free: Vec<Vec<R>>,
    dropped: u32,
}

pub struct Tracer<R: Record> {
    pool: Mutex<Pool<R>>,
    wake: Condvar,
    // Held while writing. Always taken before pool (never the other way), so they can't deadlock.
    file: Mutex<File>,
}

impl<R: Record> Tracer<R> {
    fn create(path: &str) -> io::Result<Tracer<R>> {
        let mut file = File::create(path)?;
        let mut header = Vec::with_capacity(16);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&VERSION.to_le_bytes());
        header.extend_from_slice(&[R::KIND, TRANSPORT]);
        header.extend_from_slice(&(R::SIZE as u16).to_le_bytes());
        // Only the server has storage; a bridge's build option for it means nothing, so 0.
        let storage = if R::KIND == 1 { crate::shared_state::STORAGE } else { 0 };
        header.extend_from_slice(&[crate::stubs::ENCODING, storage]);
        file.write_all(&header)?;

        let mut free: Vec<Vec<R>> = (0..BUFFERS).map(|_| Vec::with_capacity(R::CAPACITY)).collect();
        let current = free.pop().unwrap();
        Ok(Tracer {
            pool: Mutex::new(Pool { current, full: Vec::new(), free, dropped: 0 }),
            wake: Condvar::new(),
            file: Mutex::new(file),
        })
    }

    // The hot path.
    fn record(&self, record: R) {
        let mut pool = self.pool.lock().unwrap();
        if pool.current.len() >= R::CAPACITY {
            match pool.free.pop() {
                Some(empty) => {
                    let full = mem::replace(&mut pool.current, empty);
                    pool.full.push(full);
                    self.wake.notify_one();
                }
                None => {
                    pool.dropped += 1;
                    return;
                }
            }
        }
        pool.current.push(record);
    }

    // Writes everything recorded so far. Used by the writer thread and at shutdown.
    fn write_pending(&self) {
        let mut file = self.file.lock().unwrap();
        let (buffers, dropped) = {
            let mut pool = self.pool.lock().unwrap();
            if !pool.current.is_empty() {
                // Normally a spare buffer is free. If not (every buffer was full), make one, so
                // nothing recorded is left behind; the extra buffer is released when it comes back.
                let empty = pool.free.pop().unwrap_or_else(|| Vec::with_capacity(R::CAPACITY));
                let full = mem::replace(&mut pool.current, empty);
                pool.full.push(full);
            }
            (mem::take(&mut pool.full), mem::take(&mut pool.dropped))
        };
        if buffers.is_empty() && dropped == 0 {
            return;
        }

        let mut bytes = Vec::new();
        let mut dropped = dropped;
        for buffer in &buffers {
            bytes.extend_from_slice(&(buffer.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&mem::take(&mut dropped).to_le_bytes());
            for record in buffer {
                record.encode(&mut bytes);
            }
        }
        if buffers.is_empty() {
            // Nothing recorded, but some records were dropped: an empty block keeps the count.
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&dropped.to_le_bytes());
        }
        if let Err(e) = file.write_all(&bytes) {
            eprintln!("warning: could not write the trace: {e}");
        }

        // Hand the buffers back, emptied but still allocated.
        let mut pool = self.pool.lock().unwrap();
        for mut buffer in buffers {
            if pool.free.len() + 1 < BUFFERS {
                buffer.clear();
                pool.free.push(buffer);
            }
        }
    }

    fn writer_loop(&self) {
        loop {
            {
                let pool = self.pool.lock().unwrap();
                if pool.full.is_empty() {
                    let _ = self.wake.wait_timeout(pool, WRITE_INTERVAL).unwrap();
                }
            }
            self.write_pending();
        }
    }
}

static SERVER: OnceLock<Tracer<ServerEvent>> = OnceLock::new();
static BRIDGE: OnceLock<Tracer<BridgeRecord>> = OnceLock::new();

fn start<R: Record>(cell: &'static OnceLock<Tracer<R>>, path: &str) -> io::Result<()> {
    let tracer = Tracer::create(path)?;
    if cell.set(tracer).is_err() {
        return Err(io::Error::other("tracing already started"));
    }
    let tracer = cell.get().unwrap();
    thread::spawn(move || tracer.writer_loop());
    Ok(())
}

// ---- What the server uses ----

pub fn start_server(path: &str) -> io::Result<()> {
    start(&SERVER, path)
}

pub fn server_on() -> bool {
    SERVER.get().is_some()
}

pub fn server_event(req_id: i32, kind: u8, t_ns: u64) {
    if let Some(tracer) = SERVER.get() {
        tracer.record(ServerEvent { req_id, kind, t_ns });
    }
}

pub fn flush_server() {
    if let Some(tracer) = SERVER.get() {
        tracer.write_pending();
    }
}

// ---- What the bridge uses ----

pub fn start_bridge(path: &str) -> io::Result<()> {
    start(&BRIDGE, path)
}

pub fn bridge_on() -> bool {
    BRIDGE.get().is_some()
}

pub fn bridge_record(record: BridgeRecord) {
    if let Some(tracer) = BRIDGE.get() {
        tracer.record(record);
    }
}

pub fn flush_bridge() {
    if let Some(tracer) = BRIDGE.get() {
        tracer.write_pending();
    }
}

// Removes "--trace <path>" from args. Returns the remaining args and the path, if given.
pub fn take_trace_arg(args: &[String]) -> Result<(Vec<String>, Option<String>), String> {
    let mut rest = Vec::new();
    let mut path = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--trace" {
            match iter.next() {
                Some(p) => path = Some(p.clone()),
                None => return Err("--trace needs a file path".to_string()),
            }
        } else {
            rest.push(arg.clone());
        }
    }
    Ok((rest, path))
}
